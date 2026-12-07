// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Per-client rate limiting for the traffic controller: one GCRA cell
//! (`governor`) per client IP, held in a capacity-bounded LRU cache.

use std::{
    net::IpAddr,
    num::{NonZeroU32, NonZeroUsize},
    sync::Arc,
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use governor::{
    Quota, RateLimiter,
    clock::MonotonicClock,
    middleware::NoOpMiddleware,
    state::{InMemoryState, direct::NotKeyed},
};
use iota_common::fatal;
use iota_types::traffic_control::{BlockReason, FreqThresholdConfig, PolicyType, Weight};
use lru::LruCache;
use parking_lot::Mutex;
use prometheus_filtered::IntCounter;
use tracing::warn;

/// Reset period for the exact-count test policies when the blocklist TTL is
/// zero, long enough that no count recovers over the lifetime of a test.
const EXACT_COUNT_FALLBACK_RESET_PERIOD: Duration = Duration::from_secs(60 * 60);

/// Largest usable client threshold: a sustained rate above one tally per
/// nanosecond produces a zero replenish interval, which would silently disable
/// the limiter. Clamped to this at startup, and rejected by the admin API.
pub(super) const MAX_CLIENT_THRESHOLD: u64 = 1_000_000_000;

/// Upper bound on client IPs tracked per limiter.
pub(crate) const MAX_TRACKED_CLIENTS: usize = 100_000;

/// GCRA cell for a single client IP. Uses `std::time::Instant` rather than
/// `governor`'s default TSC-backed clock so that the deterministic simulator,
/// which virtualizes `clock_gettime`, also controls rate limiter time.
type ClientRateLimiter =
    RateLimiter<NotKeyed, InMemoryState, MonotonicClock, NoOpMiddleware<Instant>>;

/// Sustained `threshold` tallies per second, tolerating `threshold *
/// burst_secs` back to back.
fn sustained_quota(threshold: u64, burst_secs: u64) -> Quota {
    let burst = threshold.saturating_mul(burst_secs);
    if burst > u32::MAX as u64 {
        warn!(
            "freq-threshold burst {burst} exceeds {} cells, clamping",
            u32::MAX
        );
    }
    Quota::per_second(clamp_to_cells(threshold)).allow_burst(clamp_to_cells(burst))
}

/// The `threshold`-th tally in a row breaches and earlier ones pass, with the
/// full count recovering over `reset_period`.
fn exact_count_quota(threshold: u64, reset_period: Duration) -> Quota {
    let burst = clamp_to_cells(threshold.saturating_sub(1));
    Quota::with_period((reset_period / burst.get()).max(Duration::from_nanos(1)))
        .expect("replenish period is non-zero")
        .allow_burst(burst)
}

/// Counts recover over twice the blocklist TTL.
fn exact_count_reset_period(connection_blocklist_ttl_sec: u64) -> Duration {
    match connection_blocklist_ttl_sec.saturating_mul(2) {
        0 => EXACT_COUNT_FALLBACK_RESET_PERIOD,
        secs => Duration::from_secs(secs),
    }
}

fn clamp_threshold(threshold: u64, name: &str) -> u64 {
    if threshold > MAX_CLIENT_THRESHOLD {
        warn!("freq-threshold {name} {threshold} exceeds {MAX_CLIENT_THRESHOLD}, clamping");
        return MAX_CLIENT_THRESHOLD;
    }
    threshold
}

fn clamp_to_cells(value: u64) -> NonZeroU32 {
    NonZeroU32::new(value.clamp(1, u32::MAX as u64) as u32).expect("clamped value is non-zero")
}

#[derive(Debug)]
pub struct TrafficTally {
    pub direct: Option<IpAddr>,
    /// Whether a trusted forwarder named `direct` in the request. `direct`
    /// then does not connect to this node, so a block of it logs no block
    /// line.
    pub direct_named_by_forwarder: bool,
    pub through_fullnode: Option<IpAddr>,
    pub error_info: Option<(Weight, String)>,
    pub spam_weight: Weight,
    /// The items that the request returned, which the response-item limit of
    /// the spam policy charges to `direct`.
    pub response_items: u32,
    /// The fields that the node rendered for the request, which the
    /// rendered-field limit of the spam policy charges to `direct`.
    pub rendered_fields: u32,
    /// Whether the tally is one request for the request limits. A tally that
    /// only carries the counts of a response is not.
    pub is_request: bool,
}

impl TrafficTally {
    pub fn new(
        direct: Option<IpAddr>,
        through_fullnode: Option<IpAddr>,
        error_info: Option<(Weight, String)>,
        spam_weight: Weight,
    ) -> Self {
        Self {
            direct,
            direct_named_by_forwarder: false,
            through_fullnode,
            error_info,
            spam_weight,
            response_items: 0,
            rendered_fields: 0,
            is_request: true,
        }
    }
}

/// A limit of a `freq-threshold` spam policy on a count that each tally
/// carries, charged to the direct client of the tally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CountLimit {
    /// The limit on [`TrafficTally::response_items`].
    ResponseItems,
    /// The limit on [`TrafficTally::rendered_fields`].
    RenderedFields,
}

impl CountLimit {
    pub(super) const ALL: [Self; 2] = [Self::ResponseItems, Self::RenderedFields];

    fn count(self, tally: &TrafficTally) -> u32 {
        match self {
            Self::ResponseItems => tally.response_items,
            Self::RenderedFields => tally.rendered_fields,
        }
    }

    /// The name of the limit in an error message, such as `response-item`.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::ResponseItems => "response-item",
            Self::RenderedFields => "rendered-field",
        }
    }

    fn config_key(self) -> &'static str {
        match self {
            Self::ResponseItems => "response-items-threshold",
            Self::RenderedFields => "rendered-fields-threshold",
        }
    }

    /// The reason of a block after a breach of the limit.
    pub(super) fn block_reason(self) -> BlockReason {
        match self {
            Self::ResponseItems => BlockReason::ResponseItems,
            Self::RenderedFields => BlockReason::RenderedFields,
        }
    }
}

/// The settings of a count limit in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CountLimitSettings {
    /// `None` while the limit has no threshold.
    pub threshold: Option<u64>,
    /// Whether the limit charges the tallies. Never true without a threshold.
    pub enabled: bool,
}

#[derive(Debug, Default)]
pub(super) struct PolicyResponse {
    pub block_client: Option<IpAddr>,
    /// The reason of the block of `block_client`, when it is not the reason
    /// of the policy: the client breached a count limit, and not the request
    /// limit. Of the count limits, the first in [`CountLimit::ALL`] that the
    /// client breached gives it.
    pub block_client_reason: Option<BlockReason>,
    pub block_proxied_client: Option<IpAddr>,
}

/// How a threshold maps to a quota.
#[derive(Clone, Copy)]
enum QuotaKind {
    Sustained { burst_secs: u64 },
    ExactCount { reset_period: Duration },
}

impl QuotaKind {
    fn limiter(&self, threshold: u64, evictions: &IntCounter) -> Limiter {
        let quota = match self {
            Self::Sustained { burst_secs } if threshold >= 1 => {
                sustained_quota(threshold, *burst_secs)
            }
            Self::ExactCount { reset_period } if threshold >= 2 => {
                exact_count_quota(threshold, *reset_period)
            }
            // Too low for any burst quota: block on the first tally.
            _ => return Limiter::BlockAll,
        };
        Limiter::Cells(ClientCells::new(quota, evictions.clone()))
    }
}

/// Rate limiter for direct or proxied clients.
enum Limiter {
    /// Every tally blocks its client; the operator killswitch.
    BlockAll,
    Cells(ClientCells),
}

impl Limiter {
    fn breaches(&self, client: IpAddr) -> bool {
        self.breaches_n(client, NonZeroU32::MIN)
    }

    /// Whether charging `n` cells to `client` breaches the limit. A breach
    /// takes no cells. A charge above the whole burst always breaches, also
    /// for a client with a full burst.
    fn breaches_n(&self, client: IpAddr, n: NonZeroU32) -> bool {
        match self {
            Self::BlockAll => true,
            Self::Cells(cells) => cells.breaches_n(client, n),
        }
    }

    fn forget(&self, client: IpAddr) {
        if let Self::Cells(cells) = self {
            cells.forget(client);
        }
    }
}

/// Per-client GCRA cells in an LRU cache bounded at [`MAX_TRACKED_CLIENTS`].
struct ClientCells {
    quota: Quota,
    cells: Mutex<LruCache<IpAddr, ClientRateLimiter>>,
    evictions: IntCounter,
}

impl ClientCells {
    fn new(quota: Quota, evictions: IntCounter) -> Self {
        Self {
            quota,
            cells: Mutex::new(LruCache::new(
                NonZeroUsize::new(MAX_TRACKED_CLIENTS).expect("capacity is non-zero"),
            )),
            evictions,
        }
    }

    fn breaches_n(&self, client: IpAddr, n: NonZeroU32) -> bool {
        // `check_n` fails with `InsufficientCapacity` for a charge above the
        // whole burst.
        let fits = |cell: &ClientRateLimiter| matches!(cell.check_n(n), Ok(Ok(())));
        let mut cells = self.cells.lock();
        if let Some(cell) = cells.get_mut(&client) {
            return !fits(cell);
        }
        let cell = RateLimiter::direct_with_clock(self.quota, &MonotonicClock);
        let breached = !fits(&cell);
        // `push` returns the entry it displaced; at capacity that is another
        // client's state, which counts as an eviction.
        if let Some((evicted, _)) = cells.push(client, cell) {
            debug_assert_ne!(evicted, client);
            self.evictions.inc();
        }
        breached
    }

    /// Drops the cell of `client`.
    fn forget(&self, client: IpAddr) {
        self.cells.lock().pop(&client);
    }
}

/// The direct-client threshold and its limiter, swapped as one unit on
/// reconfiguration.
struct DirectLimiter {
    threshold: u64,
    limiter: Limiter,
}

impl DirectLimiter {
    fn new(quota_kind: QuotaKind, threshold: u64, evictions: &IntCounter) -> Self {
        Self {
            threshold,
            limiter: quota_kind.limiter(threshold, evictions),
        }
    }
}

/// The threshold of a count limit, and its limiter while the limit is on,
/// swapped as one value on a change.
struct CountLimiter {
    threshold: Option<u64>,
    /// `Some` exactly while the limit is on.
    limiter: Option<Limiter>,
}

impl CountLimiter {
    fn new(quota_kind: QuotaKind, settings: CountLimitSettings, evictions: &IntCounter) -> Self {
        Self {
            threshold: settings.threshold,
            limiter: settings
                .threshold
                .filter(|_| settings.enabled)
                .map(|threshold| quota_kind.limiter(threshold, evictions)),
        }
    }

    fn settings(&self) -> CountLimitSettings {
        CountLimitSettings {
            threshold: self.threshold,
            enabled: self.limiter.is_some(),
        }
    }
}

/// The response-item and the rendered-field limits of a policy.
struct CountLimiters {
    response_items: ArcSwap<CountLimiter>,
    rendered_fields: ArcSwap<CountLimiter>,
}

impl CountLimiters {
    /// The limits with the configured thresholds, each on when it has one.
    fn new(
        quota_kind: QuotaKind,
        response_items_threshold: Option<u64>,
        rendered_fields_threshold: Option<u64>,
        evictions: &IntCounter,
    ) -> Self {
        let limiter = |limit: CountLimit, threshold: Option<u64>| {
            let threshold =
                threshold.map(|threshold| clamp_threshold(threshold, limit.config_key()));
            let settings = CountLimitSettings {
                threshold,
                enabled: threshold.is_some(),
            };
            ArcSwap::from_pointee(CountLimiter::new(quota_kind, settings, evictions))
        };
        Self {
            response_items: limiter(CountLimit::ResponseItems, response_items_threshold),
            rendered_fields: limiter(CountLimit::RenderedFields, rendered_fields_threshold),
        }
    }

    fn of(&self, limit: CountLimit) -> &ArcSwap<CountLimiter> {
        match limit {
            CountLimit::ResponseItems => &self.response_items,
            CountLimit::RenderedFields => &self.rendered_fields,
        }
    }
}

/// Rate limits direct clients, and proxied clients when the policy configures a
/// separate threshold for them.
struct RateLimitPolicy {
    quota_kind: QuotaKind,
    direct: ArcSwap<DirectLimiter>,
    proxied: Option<Limiter>,
    /// `None` for a policy that has no count limits.
    count_limiters: Option<CountLimiters>,
    evictions: IntCounter,
}

impl RateLimitPolicy {
    fn new(
        quota_kind: QuotaKind,
        direct_threshold: u64,
        proxied_threshold: Option<u64>,
        count_limiters: Option<CountLimiters>,
        evictions: IntCounter,
    ) -> Self {
        Self {
            direct: ArcSwap::from_pointee(DirectLimiter::new(
                quota_kind,
                direct_threshold,
                &evictions,
            )),
            proxied: proxied_threshold.map(|threshold| quota_kind.limiter(threshold, &evictions)),
            count_limiters,
            quota_kind,
            evictions,
        }
    }

    fn charge(&self, tally: &TrafficTally) -> PolicyResponse {
        let direct = self.direct.load();
        let mut response = PolicyResponse {
            block_proxied_client: tally.through_fullnode.filter(|client| {
                tally.is_request
                    && self
                        .proxied
                        .as_ref()
                        .is_some_and(|limiter| limiter.breaches(*client))
            }),
            ..Default::default()
        };
        if let Some(client) = tally.direct {
            // Each limit is charged, also when another one breaches.
            let requests = tally.is_request && direct.limiter.breaches(client);
            let breached_count_limit = CountLimit::ALL
                .map(|limit| {
                    self.breaches_count_limit(limit, client, tally)
                        .then_some(limit)
                })
                .into_iter()
                .flatten()
                .next();
            response.block_client = (requests || breached_count_limit.is_some()).then_some(client);
            response.block_client_reason = breached_count_limit
                .filter(|_| !requests)
                .map(CountLimit::block_reason);
        }
        response
    }

    /// Whether charging the count of `limit` in `tally` to `client` breaches
    /// `limit`.
    fn breaches_count_limit(
        &self,
        limit: CountLimit,
        client: IpAddr,
        tally: &TrafficTally,
    ) -> bool {
        let Some(count_limiters) = self.count_limiters.as_ref() else {
            return false;
        };
        let count_limit = count_limiters.of(limit).load();
        let Some(limiter) = count_limit.limiter.as_ref() else {
            return false;
        };
        // A limiter with a threshold of 0 breaches on any call, so a count of 0
        // must not reach it.
        let Some(count) = NonZeroU32::new(limit.count(tally)) else {
            return false;
        };
        limiter.breaches_n(client, count)
    }

    fn set_direct_threshold(&self, threshold: u64) {
        // Re-asserting the current threshold keeps every client's state.
        if self.direct.load().threshold == threshold {
            return;
        }
        self.direct.store(Arc::new(DirectLimiter::new(
            self.quota_kind,
            threshold,
            &self.evictions,
        )));
    }
}

enum Policy {
    NoOp,
    Limit(RateLimitPolicy),
    PanicOnInvocation,
}

/// The spam or error policy a traffic controller charges its tallies against.
pub(super) struct TrafficControlPolicy(Policy);

impl TrafficControlPolicy {
    pub(super) fn from_policy_type(
        policy_type: &PolicyType,
        connection_blocklist_ttl_sec: u64,
        evictions: IntCounter,
    ) -> Self {
        Self(match policy_type {
            PolicyType::NoOp => Policy::NoOp,
            PolicyType::FreqThreshold(FreqThresholdConfig {
                client_threshold,
                proxied_client_threshold,
                burst_secs,
                response_items_threshold,
                rendered_fields_threshold,
                ..
            }) => {
                if *burst_secs == 0 {
                    fatal!("freq-threshold burst-secs must be more than zero");
                }
                let quota_kind = QuotaKind::Sustained {
                    burst_secs: *burst_secs,
                };
                Policy::Limit(RateLimitPolicy::new(
                    quota_kind,
                    clamp_threshold(*client_threshold, "client-threshold"),
                    Some(clamp_threshold(
                        *proxied_client_threshold,
                        "proxied-client-threshold",
                    )),
                    Some(CountLimiters::new(
                        quota_kind,
                        *response_items_threshold,
                        *rendered_fields_threshold,
                        &evictions,
                    )),
                    evictions,
                ))
            }
            // The exact-count test policy only ever blocks the direct client.
            PolicyType::TestNConnIP(threshold) => Policy::Limit(RateLimitPolicy::new(
                QuotaKind::ExactCount {
                    reset_period: exact_count_reset_period(connection_blocklist_ttl_sec),
                },
                *threshold,
                None,
                None,
                evictions,
            )),
            PolicyType::TestPanicOnInvocation => Policy::PanicOnInvocation,
        })
    }

    /// Charges the tally against the policy, returning which clients breached
    /// their quota.
    pub(super) fn charge(&self, tally: &TrafficTally) -> PolicyResponse {
        match &self.0 {
            Policy::NoOp => PolicyResponse::default(),
            Policy::Limit(policy) => policy.charge(tally),
            Policy::PanicOnInvocation => panic!("Tally for this policy should never be invoked"),
        }
    }

    /// Direct-client threshold, or `None` for policies that do not rate limit.
    pub(super) fn client_threshold(&self) -> Option<u64> {
        match &self.0 {
            Policy::Limit(policy) => Some(policy.direct.load().threshold),
            _ => None,
        }
    }

    /// The settings of `limit` in force, or `None` for a policy that has no
    /// count limits: any but `freq-threshold`.
    pub(super) fn count_limit_settings(&self, limit: CountLimit) -> Option<CountLimitSettings> {
        match &self.0 {
            Policy::Limit(policy) => policy
                .count_limiters
                .as_ref()
                .map(|count_limiters| count_limiters.of(limit).load().settings()),
            _ => None,
        }
    }

    /// Changes the threshold of `limit`, whether it is on, or both, in one
    /// step for the tallies. A threshold alone also turns the limit on. A
    /// limit with no threshold stays off. A change of the settings discards
    /// the counts of every client; the same settings keep them. No-op for a
    /// policy that has no count limits.
    pub(super) fn set_count_limit(
        &self,
        limit: CountLimit,
        threshold: Option<u64>,
        enabled: Option<bool>,
    ) {
        let Policy::Limit(policy) = &self.0 else {
            return;
        };
        let Some(count_limiters) = &policy.count_limiters else {
            return;
        };
        count_limiters.of(limit).rcu(|current| {
            let current_settings = current.settings();
            let new_threshold = threshold.or(current_settings.threshold);
            let settings = CountLimitSettings {
                threshold: new_threshold,
                enabled: new_threshold.is_some()
                    && enabled.unwrap_or(threshold.is_some() || current_settings.enabled),
            };
            if settings == current_settings {
                Arc::clone(current)
            } else {
                Arc::new(CountLimiter::new(
                    policy.quota_kind,
                    settings,
                    &policy.evictions,
                ))
            }
        });
    }

    /// Drops what the policy counted for `client`, so that the client starts
    /// again with its whole burst.
    pub(super) fn forget(&self, client: IpAddr) {
        if let Policy::Limit(policy) = &self.0 {
            policy.direct.load().limiter.forget(client);
            if let Some(proxied) = &policy.proxied {
                proxied.forget(client);
            }
            if let Some(count_limiters) = &policy.count_limiters {
                for limit in CountLimit::ALL {
                    if let Some(limiter) = &count_limiters.of(limit).load().limiter {
                        limiter.forget(client);
                    }
                }
            }
        }
    }

    /// Replaces the direct-client threshold, discarding every tracked client's
    /// limiter state; re-asserting the current threshold keeps it.
    pub(super) fn set_client_threshold(&self, threshold: u64) {
        if let Policy::Limit(policy) = &self.0 {
            policy.set_direct_threshold(threshold);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use iota_macros::sim_test;

    use super::*;

    fn direct_tally(client: IpAddr) -> TrafficTally {
        TrafficTally::new(Some(client), None, None, Weight::one())
    }

    fn evictions() -> IntCounter {
        IntCounter::new("rate_limiter_evictions", "Number of evicted client states")
            .expect("valid metric")
    }

    fn freq_threshold(
        client_threshold: u64,
        proxied_client_threshold: u64,
        burst_secs: u64,
    ) -> TrafficControlPolicy {
        TrafficControlPolicy::from_policy_type(
            &PolicyType::FreqThreshold(FreqThresholdConfig {
                client_threshold,
                proxied_client_threshold,
                burst_secs,
                ..Default::default()
            }),
            0,
            evictions(),
        )
    }

    fn exact_count(threshold: u64, connection_blocklist_ttl_sec: u64) -> TrafficControlPolicy {
        TrafficControlPolicy::from_policy_type(
            &PolicyType::TestNConnIP(threshold),
            connection_blocklist_ttl_sec,
            evictions(),
        )
    }

    #[test]
    fn test_exact_count_reset_period() {
        // A zero blocklist TTL leaves counts in place for the lifetime of the
        // policy.
        assert_eq!(
            exact_count_reset_period(0),
            EXACT_COUNT_FALLBACK_RESET_PERIOD
        );
    }

    #[sim_test]
    async fn test_exact_counts_recover_after_the_reset_period() {
        // A one second blocklist TTL resets counts over two seconds.
        let policy = exact_count(2, 1);
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        assert_eq!(policy.charge(&direct_tally(client)).block_client, None);
        assert_eq!(
            policy.charge(&direct_tally(client)).block_client,
            Some(client)
        );

        // Halfway through the reset period the count has not recovered yet.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            policy.charge(&direct_tally(client)).block_client,
            Some(client)
        );

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(policy.charge(&direct_tally(client)).block_client, None);
    }

    // The breach must be observable with no waiting.
    #[test]
    fn test_exact_count_blocks_on_nth_tally() {
        let threshold = 5;
        let policy = exact_count(threshold, 60);
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        for i in 1..threshold {
            assert_eq!(
                policy.charge(&direct_tally(client)).block_client,
                None,
                "blocked early after {i} tallies"
            );
        }
        assert_eq!(
            policy.charge(&direct_tally(client)).block_client,
            Some(client),
            "tally {threshold} did not block"
        );
    }

    #[test]
    fn test_freq_threshold_blocks_once_burst_is_exhausted() {
        // Sustained 2/s tolerating a 5 second burst, so the 11th back to back
        // tally is the first to breach, for both the direct and the proxied client.
        let policy = freq_threshold(2, 2, 5);
        let direct = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let proxied = IpAddr::V4(Ipv4Addr::new(192, 168, 0, 1));
        let tally = TrafficTally::new(Some(direct), Some(proxied), None, Weight::one());
        for i in 1..=10 {
            let response = policy.charge(&tally);
            assert_eq!(response.block_client, None, "blocked early after {i}");
            assert_eq!(response.block_proxied_client, None);
        }
        let response = policy.charge(&tally);
        assert_eq!(response.block_client, Some(direct));
        assert_eq!(response.block_proxied_client, Some(proxied));
    }

    #[test]
    fn test_direct_and_proxied_thresholds_are_independent() {
        // The direct quota is 2 per second with a 5 second burst. The proxied
        // quota is 1000 per second. Only the direct client breaches at tally 11.
        let policy = freq_threshold(2, 1000, 5);
        let direct = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let proxied = IpAddr::V4(Ipv4Addr::new(192, 168, 0, 1));
        let tally = TrafficTally::new(Some(direct), Some(proxied), None, Weight::one());
        for _ in 0..10 {
            policy.charge(&tally);
        }
        let response = policy.charge(&tally);
        assert_eq!(response.block_client, Some(direct));
        assert_eq!(response.block_proxied_client, None);
    }

    #[sim_test]
    async fn test_client_recovers_as_the_quota_replenishes() {
        // Sustained 2/s with a 5 second burst: 10 tallies exhaust the burst,
        // and one cell replenishes every 500ms, so timing is tolerant to well
        // under half a second of sleep overshoot on real tokio.
        let policy = freq_threshold(2, 2, 5);
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        for _ in 0..10 {
            policy.charge(&direct_tally(client));
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
        // Two cells have replenished, so two more tallies pass.
        for i in 0..2 {
            assert_eq!(
                policy.charge(&direct_tally(client)).block_client,
                None,
                "blocked after {i} replenished tallies"
            );
        }
        assert_eq!(
            policy.charge(&direct_tally(client)).block_client,
            Some(client)
        );
    }

    #[test]
    fn test_clients_are_limited_independently() {
        let policy = freq_threshold(1, 1, 1);
        let noisy = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let quiet = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
        for _ in 0..5 {
            policy.charge(&direct_tally(noisy));
        }
        assert_eq!(
            policy.charge(&direct_tally(noisy)).block_client,
            Some(noisy)
        );
        assert_eq!(policy.charge(&direct_tally(quiet)).block_client, None);
    }

    /// A limiter of 10 cells per second with a burst of 100. It refills one
    /// cell each 100 ms, so a test has seconds of slack before a refill
    /// changes what it sees.
    fn limiter_with_a_burst_of_100() -> Limiter {
        QuotaKind::Sustained { burst_secs: 10 }.limiter(10, &evictions())
    }

    fn cells(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).expect("a test charges at least one cell")
    }

    #[test]
    fn a_charge_of_many_cells_takes_them_all() {
        let limiter = limiter_with_a_burst_of_100();
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        assert!(!limiter.breaches_n(client, cells(60)));
        // 40 cells are left. The refill gives 60 cells only after 2 seconds.
        assert!(limiter.breaches_n(client, cells(60)));
        // The breach took no cells.
        assert!(!limiter.breaches_n(client, cells(40)));
        assert!(limiter.breaches_n(client, cells(30)));
    }

    #[test]
    fn a_charge_above_the_whole_burst_breaches_also_with_a_full_burst() {
        let limiter = limiter_with_a_burst_of_100();
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        assert!(limiter.breaches_n(client, cells(101)));
        assert!(!limiter.breaches_n(client, cells(100)));
        assert!(limiter.breaches_n(client, cells(30)));
    }

    #[test]
    fn test_reconfigured_threshold_takes_effect() {
        let policy = freq_threshold(1_000, 1_000, 5);
        assert_eq!(policy.client_threshold(), Some(1_000));

        // Accumulate state under the old threshold.
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        for _ in 0..10 {
            assert_eq!(policy.charge(&direct_tally(client)).block_client, None);
        }

        policy.set_client_threshold(2);
        assert_eq!(policy.client_threshold(), Some(2));

        // The new quota tolerates a fresh burst of 2 * 5, so the old state is
        // gone along with the old limiter.
        for i in 1..=10 {
            assert_eq!(
                policy.charge(&direct_tally(client)).block_client,
                None,
                "blocked early after {i} tallies"
            );
        }
        assert_eq!(
            policy.charge(&direct_tally(client)).block_client,
            Some(client)
        );

        // Re-asserting the same threshold keeps the exhausted state.
        policy.set_client_threshold(2);
        assert_eq!(
            policy.charge(&direct_tally(client)).block_client,
            Some(client)
        );

        // Zero blocks every client, and a permissive threshold restores
        // service.
        policy.set_client_threshold(0);
        assert_eq!(
            policy.charge(&direct_tally(client)).block_client,
            Some(client)
        );
        policy.set_client_threshold(1_000);
        assert_eq!(policy.charge(&direct_tally(client)).block_client, None);

        // An exact-count policy below a threshold of two blocks on the first
        // tally, whether configured at startup or afterwards.
        for threshold in [0, 1] {
            assert_eq!(
                exact_count(threshold, 60)
                    .charge(&direct_tally(client))
                    .block_client,
                Some(client),
                "threshold {threshold} did not block on the first tally"
            );
            let policy = exact_count(5, 60);
            policy.set_client_threshold(threshold);
            assert_eq!(
                policy.charge(&direct_tally(client)).block_client,
                Some(client),
                "threshold {threshold} did not block on the first tally after reconfiguration"
            );
        }
    }

    #[test]
    fn test_overlarge_thresholds_are_clamped() {
        let policy = freq_threshold(2_000_000_000, 2_000_000_000, 5);
        assert_eq!(policy.client_threshold(), Some(MAX_CLIENT_THRESHOLD));
    }

    /// A `freq-threshold` policy whose request limit no test reaches, with a
    /// burst of 10 seconds for the count limits.
    fn count_limited(
        response_items_threshold: Option<u64>,
        rendered_fields_threshold: Option<u64>,
    ) -> TrafficControlPolicy {
        TrafficControlPolicy::from_policy_type(
            &PolicyType::FreqThreshold(FreqThresholdConfig {
                client_threshold: 1_000_000,
                proxied_client_threshold: 1_000_000,
                burst_secs: 10,
                response_items_threshold,
                rendered_fields_threshold,
                ..Default::default()
            }),
            0,
            evictions(),
        )
    }

    fn counting(client: IpAddr, response_items: u32, rendered_fields: u32) -> TrafficTally {
        let mut tally = direct_tally(client);
        tally.response_items = response_items;
        tally.rendered_fields = rendered_fields;
        tally
    }

    /// A tally of one request of `client` that carries `count` for `limit`.
    fn counting_for(limit: CountLimit, client: IpAddr, count: u32) -> TrafficTally {
        match limit {
            CountLimit::ResponseItems => counting(client, count, 0),
            CountLimit::RenderedFields => counting(client, 0, count),
        }
    }

    #[test]
    fn each_count_limit_blocks_a_client_far_below_its_request_limit() {
        // A burst of 100 for each limit.
        let policy = count_limited(Some(10), Some(10));
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        for limit in CountLimit::ALL {
            let charge = |count| policy.charge(&counting_for(limit, client, count));
            assert_eq!(charge(60).block_client, None, "{limit:?}");
            let response = charge(60);
            assert_eq!(response.block_client, Some(client), "{limit:?}");
            assert_eq!(response.block_proxied_client, None, "{limit:?}");
            // The breach took no cells.
            assert_eq!(charge(40).block_client, None, "{limit:?}");
        }
    }

    #[test]
    fn each_count_limit_takes_the_cells_of_its_own_count() {
        let policy = count_limited(Some(10), Some(10));
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        assert_eq!(policy.charge(&counting(client, 60, 0)).block_client, None);
        assert_eq!(policy.charge(&counting(client, 0, 60)).block_client, None);
        assert_eq!(policy.charge(&counting(client, 40, 40)).block_client, None);
        assert_eq!(
            policy.charge(&counting(client, 30, 0)).block_client,
            Some(client)
        );
        assert_eq!(
            policy.charge(&counting(client, 0, 30)).block_client,
            Some(client)
        );
    }

    #[test]
    fn each_limit_is_charged_also_when_another_one_breaches() {
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        // The request limit and the response-item limit block on every
        // charge; the rendered-field limit has a burst of 100.
        let policy = TrafficControlPolicy::from_policy_type(
            &PolicyType::FreqThreshold(FreqThresholdConfig {
                client_threshold: 0,
                proxied_client_threshold: 1_000_000,
                burst_secs: 10,
                response_items_threshold: Some(0),
                rendered_fields_threshold: Some(10),
                ..Default::default()
            }),
            0,
            evictions(),
        );
        assert_eq!(
            policy.charge(&counting(client, 1, 60)).block_client,
            Some(client)
        );
        policy.set_client_threshold(1_000_000);
        // 40 cells of the rendered-field burst are left.
        assert_eq!(
            policy.charge(&counting(client, 0, 60)).block_client,
            Some(client)
        );
        assert_eq!(policy.charge(&counting(client, 0, 40)).block_client, None);
    }

    #[test]
    fn a_count_of_zero_charges_nothing_also_at_a_threshold_of_zero() {
        let policy = count_limited(Some(0), Some(0));
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        for _ in 0..3 {
            assert_eq!(policy.charge(&counting(client, 0, 0)).block_client, None);
        }
        for limit in CountLimit::ALL {
            assert_eq!(
                policy.charge(&counting_for(limit, client, 1)).block_client,
                Some(client),
                "{limit:?}"
            );
        }
    }

    #[test]
    fn only_a_freq_threshold_policy_has_count_limits() {
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let exact_count_policy = exact_count(1000, 60);
        for limit in CountLimit::ALL {
            let no_op = TrafficControlPolicy::from_policy_type(&PolicyType::NoOp, 0, evictions());
            assert_eq!(no_op.count_limit_settings(limit), None);
            assert_eq!(exact_count_policy.count_limit_settings(limit), None);
            assert_eq!(
                exact_count_policy
                    .charge(&counting_for(limit, client, u32::MAX))
                    .block_client,
                None
            );
        }

        let policy = count_limited(Some(5), None);
        assert_eq!(
            policy.count_limit_settings(CountLimit::ResponseItems),
            Some(CountLimitSettings {
                threshold: Some(5),
                enabled: true
            })
        );
        assert_eq!(
            policy.count_limit_settings(CountLimit::RenderedFields),
            Some(CountLimitSettings {
                threshold: None,
                enabled: false
            })
        );
        assert_eq!(
            policy.charge(&counting(client, 0, u32::MAX)).block_client,
            None
        );
    }

    #[test]
    fn overlarge_count_limit_thresholds_are_clamped() {
        let policy = count_limited(Some(2_000_000_000), Some(2_000_000_000));
        for limit in CountLimit::ALL {
            assert_eq!(
                policy.count_limit_settings(limit),
                Some(CountLimitSettings {
                    threshold: Some(MAX_CLIENT_THRESHOLD),
                    enabled: true
                })
            );
        }
    }

    #[test]
    fn test_non_limiting_policies_ignore_threshold_updates() {
        let policy = TrafficControlPolicy::from_policy_type(&PolicyType::NoOp, 0, evictions());
        assert_eq!(policy.client_threshold(), None);
        policy.set_client_threshold(10);
        assert_eq!(policy.client_threshold(), None);
    }

    #[test]
    fn test_cell_cache_is_bounded() {
        let evictions = evictions();
        let policy = TrafficControlPolicy::from_policy_type(
            &PolicyType::TestNConnIP(2),
            60,
            evictions.clone(),
        );
        let evicted = IpAddr::V4(Ipv4Addr::from(0x0A00_0000));
        assert_eq!(policy.charge(&direct_tally(evicted)).block_client, None);

        // Flood enough distinct clients to fill the cache exactly.
        for i in 1..MAX_TRACKED_CLIENTS as u32 {
            policy.charge(&direct_tally(IpAddr::V4(Ipv4Addr::from(0x0A00_0000 + i))));
        }
        assert_eq!(evictions.get(), 0);

        // One client past capacity pushes the first one out.
        let cached = IpAddr::V4(Ipv4Addr::from(0x0A00_0000 + MAX_TRACKED_CLIENTS as u32));
        policy.charge(&direct_tally(cached));
        assert_eq!(evictions.get(), 1);

        // The evicted client's count was reset along with its cell, so its
        // next tally counts as its first again; a still-cached client keeps
        // its count and blocks on its second.
        assert_eq!(policy.charge(&direct_tally(evicted)).block_client, None);
        assert_eq!(
            policy.charge(&direct_tally(cached)).block_client,
            Some(cached)
        );
        // Re-admitting the evicted client displaced another; the cached one
        // displaced nothing.
        assert_eq!(evictions.get(), 2);

        // The counter outlives the limiter that a threshold change rebuilds.
        policy.set_client_threshold(3);
        assert_eq!(evictions.get(), 2);
    }
}
