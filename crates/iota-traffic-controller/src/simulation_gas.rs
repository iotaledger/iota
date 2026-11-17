// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The gas limit of simulations. Each client has a gas balance that refills by
//! `gas-per-sec` up to `burst-gas`. When a simulation starts, it reserves the
//! computation limit of one transaction. When it ends, it gives back what it
//! did not use. So simulations that a client runs at the same time cannot pass
//! the limit together. A `burst-gas` below the computation limit is raised to
//! it, and the node logs an error.

use std::{
    net::IpAddr,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use arc_swap::ArcSwapOption;
use iota_common::fatal;
use iota_types::traffic_control::SimulationGasLimitConfig;
use lru::LruCache;
use parking_lot::Mutex;
use tracing::error;

use crate::{metrics::TrafficControllerMetrics, policies::MAX_TRACKED_CLIENTS};

/// The reservation size until the computation limit of one transaction is
/// set: a reservation is then the whole `burst-gas`.
const COMPUTATION_LIMIT_NOT_SET: u64 = u64::MAX;

/// The gas balance of a client that has not got all of its `burst-gas`.
struct GasBalance {
    gas: u64,
    /// When `gas` was last refilled. The time a refill did not turn into
    /// whole gas units is kept, so that frequent refills do not lose it.
    refilled_at: Instant,
}

impl GasBalance {
    fn refill(&mut self, now: Instant, settings: &SimulationGasLimitConfig) {
        const NANOS_PER_SEC: u128 = 1_000_000_000;
        let elapsed = now.saturating_duration_since(self.refilled_at).as_nanos();
        let gas_per_sec = u128::from(settings.gas_per_sec);
        let added = elapsed.saturating_mul(gas_per_sec) / NANOS_PER_SEC;
        let full = settings.burst_gas;
        if added == 0 {
            self.gas = self.gas.min(full);
            return;
        }
        self.gas = u64::try_from(u128::from(self.gas).saturating_add(added))
            .unwrap_or(u64::MAX)
            .min(full);
        if self.gas == full {
            self.refilled_at = now;
        } else {
            // `used` is at most the elapsed time, so it fits.
            let used = added.saturating_mul(NANOS_PER_SEC) / gas_per_sec;
            self.refilled_at += Duration::from_nanos(u64::try_from(used).unwrap_or(u64::MAX));
        }
    }
}

/// Why a simulation was refused, and when the client may try again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimulationGasRefusal {
    retry_after: Duration,
}

impl SimulationGasRefusal {
    /// How long the client waits until its balance covers a reservation, in
    /// whole seconds, rounded up.
    pub fn retry_after(&self) -> Duration {
        self.retry_after
    }
}

impl std::fmt::Display for SimulationGasRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "too many simulations, retry in {}s, or earlier if your other simulations are still \
             running",
            self.retry_after.as_secs()
        )
    }
}

impl std::error::Error for SimulationGasRefusal {}

/// Gas that a simulation holds from the balance of its client until it is
/// settled. Dropping it unsettled gives all of it back.
pub struct SimulationGasReservation {
    limiter: Arc<SimulationGasLimiter>,
    client: IpAddr,
    reserved: u64,
    settled: bool,
}

impl SimulationGasReservation {
    /// Holds `reserved` gas, which [`SimulationGasLimiter::reserve`] took
    /// from the balance of `client`.
    pub(crate) fn new(limiter: Arc<SimulationGasLimiter>, client: IpAddr, reserved: u64) -> Self {
        Self {
            limiter,
            client,
            reserved,
            settled: false,
        }
    }

    /// Charges the client for a simulation that ran with `gas_price` and cost
    /// `computation_cost`, as `charged_gas` computes it, and gives back the
    /// rest of the reservation. Storage is not charged.
    pub fn settle(mut self, computation_cost: u64, gas_price: u64) {
        self.settled = true;
        let charged = charged_gas(computation_cost, gas_price, self.limiter.max_computation());
        self.limiter
            .settle(self.client, self.reserved, charged, Instant::now());
    }
}

impl Drop for SimulationGasReservation {
    fn drop(&mut self) {
        if !self.settled {
            self.limiter
                .settle(self.client, self.reserved, 0, Instant::now());
        }
    }
}

impl std::fmt::Debug for SimulationGasReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimulationGasReservation")
            .field("client", &self.client)
            .field("reserved", &self.reserved)
            .field("settled", &self.settled)
            .finish_non_exhaustive()
    }
}

/// The gas balances of the clients. Only a simulation adds an entry: its
/// reservation, or its settle when it charges more than it reserved. So a
/// client that never simulates takes none. A settle that brings the balance
/// back to `burst-gas` removes the entry.
pub(crate) struct SimulationGasLimiter {
    settings: ArcSwapOption<SimulationGasLimitConfig>,
    max_computation: AtomicU64,
    /// Keyed by the client as `client_prefix` gives it.
    balances: Mutex<LruCache<IpAddr, GasBalance>>,
    metrics: Arc<TrafficControllerMetrics>,
}

impl SimulationGasLimiter {
    /// # Panics
    ///
    /// If a value of `config` is 0.
    pub(crate) fn new(
        config: Option<&SimulationGasLimitConfig>,
        metrics: Arc<TrafficControllerMetrics>,
    ) -> Self {
        if let Some(config) = config {
            reject_zero_values(Some(config.gas_per_sec), Some(config.burst_gas))
                .unwrap_or_else(|err| fatal!("Invalid traffic control config: {err}"));
        }
        set_metrics(config, &metrics);
        Self {
            settings: ArcSwapOption::from_pointee(config.cloned()),
            max_computation: AtomicU64::new(COMPUTATION_LIMIT_NOT_SET),
            balances: Mutex::new(LruCache::new(
                NonZeroUsize::new(MAX_TRACKED_CLIENTS).expect("capacity is non-zero"),
            )),
            metrics,
        }
    }

    /// The configured settings.
    pub(crate) fn settings(&self) -> Option<SimulationGasLimitConfig> {
        self.settings.load().as_deref().cloned()
    }

    /// The settings that apply: the configured ones, with `burst-gas`
    /// raised to the computation limit of one transaction if it is lower.
    pub(crate) fn settings_in_force(&self) -> Option<SimulationGasLimitConfig> {
        let _balances = self.balances.lock();
        let configured = self.settings.load_full()?;
        Some(apply_computation_limit(&configured, self.max_computation()).0)
    }

    /// Sets the reservation size, the computation limit of one transaction.
    /// The node calls it at start and at each epoch change. Takes the lock of
    /// the balances, so each reservation uses either the old or the new size
    /// throughout. When the limit is above the configured `burst-gas`, the
    /// limit is the `burst-gas` in force, and an error is logged once for
    /// this call.
    pub(crate) fn set_max_computation(&self, gas: u64) {
        let _balances = self.balances.lock();
        self.max_computation.store(gas, Ordering::Relaxed);
        let configured = self.settings();
        if let Some(configured) = configured.as_ref().filter(|c| c.burst_gas < gas) {
            error!(
                "The simulation gas limit burst-gas ({}) is below the computation limit of one \
                 transaction ({gas}), max_gas_computation_bucket of the protocol. Simulations use \
                 {gas} as burst-gas. Set burst-gas in policy-config.simulation-gas-limit to at \
                 least {gas}.",
                configured.burst_gas
            );
        }
        let in_force = configured.map(|configured| apply_computation_limit(&configured, gas).0);
        set_metrics(in_force.as_ref(), &self.metrics);
    }

    /// Reserves gas for one simulation of `client`, and returns how much, or
    /// `None` when simulations have no gas limit. The reservation is the
    /// computation limit of one transaction, and the `burst-gas` in force is
    /// at least that limit, so a full balance always passes. Until the limit
    /// is set, the reservation is the whole `burst-gas`. Reads the settings
    /// and the size after it takes the lock of the balances, so it uses the
    /// values of one moment.
    pub(crate) fn reserve(
        &self,
        client: IpAddr,
        dry_run: bool,
        now: Instant,
    ) -> Result<Option<u64>, SimulationGasRefusal> {
        let mut balances = self.balances.lock();
        let Some(configured) = self.settings.load_full() else {
            return Ok(None);
        };
        let (settings, reservation) = apply_computation_limit(&configured, self.max_computation());
        self.count_eviction_of_insert(&balances, client);
        let balance = balances.get_or_insert_mut(client, || GasBalance {
            gas: settings.burst_gas,
            refilled_at: now,
        });
        balance.refill(now, &settings);
        if let Some(gas) = balance.gas.checked_sub(reservation) {
            balance.gas = gas;
            return Ok(Some(reservation));
        }
        if dry_run {
            self.metrics.num_dry_run_simulation_gas_refusals.inc();
            return Ok(Some(0));
        }
        self.metrics.simulation_gas_refusals.inc();
        let missing = reservation - balance.gas;
        let retry_after_secs = missing.div_ceil(settings.gas_per_sec);
        Err(SimulationGasRefusal {
            retry_after: Duration::from_secs(retry_after_secs),
        })
    }

    /// Charges `client` for a simulation that reserved `reserved` gas and
    /// used `charged`, and gives back the difference. Reads the settings
    /// after it takes the lock of the balances, so it uses the values of one
    /// moment.
    fn settle(&self, client: IpAddr, reserved: u64, charged: u64, now: Instant) {
        self.metrics.simulation_gas_charged.inc_by(charged);
        let mut balances = self.balances.lock();
        let Some(configured) = self.settings.load_full() else {
            return;
        };
        let (settings, _) = apply_computation_limit(&configured, self.max_computation());
        let Some(balance) = balances.get_mut(&client) else {
            // The client got a full balance back meanwhile, or was evicted and
            // starts again with a full balance. Charge what the reservation
            // did not cover, for example all of it for a client that dry run
            // served over the limit.
            if let Some(gas) = charged
                .checked_sub(reserved)
                .filter(|&excess| excess > 0)
                .map(|excess| settings.burst_gas.saturating_sub(excess))
            {
                self.count_eviction_of_insert(&balances, client);
                balances.put(
                    client,
                    GasBalance {
                        gas,
                        refilled_at: now,
                    },
                );
            }
            return;
        };
        balance.refill(now, &settings);
        balance.gas = balance
            .gas
            .saturating_add(reserved)
            .saturating_sub(charged)
            .min(settings.burst_gas);
        if balance.gas == settings.burst_gas {
            balances.pop(&client);
        }
    }

    /// Counts the eviction that an insert of `client` makes in `balances`: a
    /// full cache that does not hold `client` drops its least recently used
    /// entry.
    fn count_eviction_of_insert(&self, balances: &LruCache<IpAddr, GasBalance>, client: IpAddr) {
        if balances.len() == balances.cap().get() && !balances.contains(&client) {
            self.metrics.rate_limiter_evictions.inc();
        }
    }

    /// Drops the balance of `client`, which starts again with a full one.
    pub(crate) fn forget(&self, client: IpAddr) {
        self.balances.lock().pop(&client);
    }

    /// The `top` lowest balances as of `now`, lowest first, and how many
    /// balances were left out. A full balance is not listed.
    pub(crate) fn lowest_balances(&self, top: usize, now: Instant) -> (Vec<(IpAddr, u64)>, usize) {
        let Some(configured) = self.settings.load_full() else {
            return (vec![], 0);
        };
        let (settings, _) = apply_computation_limit(&configured, self.max_computation());
        // Copied out first, so that simulations wait on the lock only for the
        // copy.
        let copied = self
            .balances
            .lock()
            .iter()
            .map(|(client, balance)| (*client, balance.gas, balance.refilled_at))
            .collect::<Vec<_>>();
        let mut balances = copied
            .into_iter()
            .map(|(client, gas, refilled_at)| {
                let mut balance = GasBalance { gas, refilled_at };
                balance.refill(now, &settings);
                (client, balance.gas)
            })
            .filter(|(_, gas)| *gas < settings.burst_gas)
            .collect::<Vec<_>>();
        balances.sort_unstable_by_key(|(client, gas)| (*gas, *client));
        let omitted = balances.len().saturating_sub(top);
        balances.truncate(top);
        (balances, omitted)
    }

    pub(crate) fn max_computation(&self) -> u64 {
        self.max_computation.load(Ordering::Relaxed)
    }

    /// Rejects the values that [`Self::reconfigure`] must not apply: a value
    /// of 0, a `burst-gas` below the computation limit of one transaction in
    /// force, and turning the limit on without both values.
    pub(crate) fn validate_reconfigure(
        &self,
        gas_per_sec: Option<u64>,
        burst_gas: Option<u64>,
    ) -> Result<(), String> {
        reject_zero_values(gas_per_sec, burst_gas)?;
        let max_computation = self.max_computation();
        if let Some(burst_gas) = burst_gas.filter(|&burst_gas| {
            max_computation != COMPUTATION_LIMIT_NOT_SET && burst_gas < max_computation
        }) {
            return Err(format!(
                "the simulation gas limit burst-gas ({burst_gas}) must be at least the \
                 computation limit of one transaction ({max_computation}), \
                 max_gas_computation_bucket of the protocol"
            ));
        }
        let turning_on = self.settings.load().is_none();
        if turning_on && gas_per_sec.is_some() != burst_gas.is_some() {
            return Err(
                "turning the simulation gas limit on takes both gas-per-sec and burst-gas"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Applies the values that are given. Balances are kept, and cut to a
    /// lower `burst-gas` at their next refill. Stores the new settings while
    /// it holds the lock of the balances, so each reservation and settle uses
    /// either the old or the new settings throughout. The values must pass
    /// [`Self::validate_reconfigure`].
    ///
    /// # Panics
    ///
    /// If the limit is off and only one of the values is given.
    pub(crate) fn reconfigure(&self, gas_per_sec: Option<u64>, burst_gas: Option<u64>) {
        if gas_per_sec.is_none() && burst_gas.is_none() {
            return;
        }
        // Also held so that two changes at once do not overwrite each other,
        // and the gauges show the last one.
        let _balances = self.balances.lock();
        let current = self.settings();
        let settings = SimulationGasLimitConfig {
            gas_per_sec: gas_per_sec
                .or(current.as_ref().map(|current| current.gas_per_sec))
                .expect("validated: the limit is on, or both values are given"),
            burst_gas: burst_gas
                .or(current.as_ref().map(|current| current.burst_gas))
                .expect("validated: the limit is on, or both values are given"),
        };
        let in_force = apply_computation_limit(&settings, self.max_computation()).0;
        set_metrics(Some(&in_force), &self.metrics);
        self.settings.store(Some(Arc::new(settings)));
    }
}

/// `configured` with `burst-gas` raised to `max_computation`, the computation
/// limit of one transaction, if it is lower, and the reservation size: that
/// limit, or the whole `burst-gas` until the limit is set.
fn apply_computation_limit(
    configured: &SimulationGasLimitConfig,
    max_computation: u64,
) -> (SimulationGasLimitConfig, u64) {
    if max_computation == COMPUTATION_LIMIT_NOT_SET {
        return (configured.clone(), configured.burst_gas);
    }
    let in_force = SimulationGasLimitConfig {
        gas_per_sec: configured.gas_per_sec,
        burst_gas: configured.burst_gas.max(max_computation),
    };
    (in_force, max_computation)
}

/// Rejects a value of 0.
fn reject_zero_values(gas_per_sec: Option<u64>, burst_gas: Option<u64>) -> Result<(), String> {
    for (value, name) in [(gas_per_sec, "gas-per-sec"), (burst_gas, "burst-gas")] {
        if value == Some(0) {
            return Err(format!("the simulation gas limit {name} must be above 0"));
        }
    }
    Ok(())
}

fn set_metrics(settings: Option<&SimulationGasLimitConfig>, metrics: &TrafficControllerMetrics) {
    let (gas_per_sec, burst_gas) = settings.map_or((0, 0), |settings| {
        (settings.gas_per_sec, settings.burst_gas)
    });
    metrics
        .simulation_gas_per_sec
        .set(i64::try_from(gas_per_sec).unwrap_or(i64::MAX));
    metrics
        .simulation_burst_gas
        .set(i64::try_from(burst_gas).unwrap_or(i64::MAX));
}

/// The gas units a simulation that ran with `gas_price` is charged for its
/// `computation_cost`: rounded up, and at most `max_computation`. Out of gas,
/// `computation_cost` is the whole budget, which can be well above the
/// computation the simulation did. A price of 0 charges `max_computation`.
fn charged_gas(computation_cost: u64, gas_price: u64, max_computation: u64) -> u64 {
    if gas_price == 0 {
        return max_computation;
    }
    computation_cost.div_ceil(gas_price).min(max_computation)
}

#[cfg(test)]
mod tests {
    use std::{
        net::Ipv4Addr,
        sync::{Barrier, atomic::AtomicUsize},
    };

    use super::*;

    const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    const MAX_COMPUTATION: u64 = 100;
    /// The values of the `dry_run` argument of `reserve`.
    const ENFORCED: bool = false;
    const DRY_RUN: bool = true;

    fn limiter(gas_per_sec: u64, burst_gas: u64) -> SimulationGasLimiter {
        let limiter = SimulationGasLimiter::new(
            Some(&SimulationGasLimitConfig {
                gas_per_sec,
                burst_gas,
            }),
            Arc::new(TrafficControllerMetrics::new_for_tests()),
        );
        limiter.set_max_computation(MAX_COMPUTATION);
        limiter
    }

    #[test]
    fn a_client_is_refused_once_its_burst_is_used() {
        let limiter = limiter(10, 250);
        let now = Instant::now();
        assert_eq!(limiter.reserve(CLIENT, ENFORCED, now), Ok(Some(100)));
        assert_eq!(limiter.reserve(CLIENT, ENFORCED, now), Ok(Some(100)));
        // 50 left, 50 missing at 10 per second.
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now),
            Err(SimulationGasRefusal {
                retry_after: Duration::from_secs(5)
            })
        );
        assert_eq!(limiter.metrics.simulation_gas_refusals.get(), 1);
        // Another client has a balance of its own.
        assert_eq!(
            limiter.reserve(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), ENFORCED, now),
            Ok(Some(100))
        );
    }

    #[test]
    fn the_retry_time_is_rounded_up_to_a_whole_second() {
        let limiter = limiter(40, 150);
        let now = Instant::now();
        assert_eq!(limiter.reserve(CLIENT, ENFORCED, now), Ok(Some(100)));
        // 50 missing at 40 per second take 1.25 s.
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now),
            Err(SimulationGasRefusal {
                retry_after: Duration::from_secs(2)
            })
        );
    }

    #[test]
    fn the_balance_refills_over_time() {
        let limiter = limiter(10, 100);
        let now = Instant::now();
        assert_eq!(limiter.reserve(CLIENT, ENFORCED, now), Ok(Some(100)));
        assert!(
            limiter
                .reserve(CLIENT, ENFORCED, now + Duration::from_secs(9))
                .is_err()
        );
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now + Duration::from_secs(10)),
            Ok(Some(100))
        );
    }

    #[test]
    fn frequent_refills_lose_no_gas() {
        let limiter = limiter(1, 100);
        let now = Instant::now();
        assert_eq!(limiter.reserve(CLIENT, ENFORCED, now), Ok(Some(100)));
        // A check every 0.7 s leaves a part of a second after most refills.
        for step in 1..=142 {
            let _ = limiter.reserve(CLIENT, ENFORCED, now + Duration::from_millis(700 * step));
        }
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now + Duration::from_secs(100)),
            Ok(Some(100))
        );
    }

    #[test]
    fn a_cheap_simulation_gets_the_rest_back() {
        let limiter = limiter(1, 100);
        let now = Instant::now();
        let reserved = limiter.reserve(CLIENT, ENFORCED, now).unwrap().unwrap();
        limiter.settle(CLIENT, reserved, 10, now);
        assert_eq!(limiter.metrics.simulation_gas_charged.get(), 10);
        assert!(limiter.reserve(CLIENT, ENFORCED, now).is_err());
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now + Duration::from_secs(10)),
            Ok(Some(100))
        );
    }

    #[test]
    fn reservations_held_at_once_stop_at_the_balance() {
        let limiter = limiter(1, 300);
        let now = Instant::now();
        let passed = (0..10)
            .filter(|_| matches!(limiter.reserve(CLIENT, ENFORCED, now), Ok(Some(_))))
            .count();
        assert_eq!(passed, 3);
    }

    #[test]
    fn a_full_balance_has_no_entry() {
        let limiter = limiter(1, 300);
        let now = Instant::now();
        let reserved = limiter.reserve(CLIENT, ENFORCED, now).unwrap().unwrap();
        assert_eq!(limiter.balances.lock().len(), 1);
        limiter.settle(CLIENT, reserved, 0, now);
        assert_eq!(limiter.balances.lock().len(), 0);
    }

    #[test]
    fn dry_run_serves_a_client_over_the_limit_and_counts_it() {
        let limiter = limiter(1, 100);
        let now = Instant::now();
        assert_eq!(limiter.reserve(CLIENT, DRY_RUN, now), Ok(Some(100)));
        assert_eq!(limiter.reserve(CLIENT, DRY_RUN, now), Ok(Some(0)));
        assert_eq!(limiter.metrics.num_dry_run_simulation_gas_refusals.get(), 1);
        assert_eq!(limiter.metrics.simulation_gas_refusals.get(), 0);
    }

    /// In dry run a client over the limit reserves nothing, so its whole
    /// charge is taken when it settles, also after the balance was full again.
    #[test]
    fn a_charge_the_reservation_did_not_cover_is_taken() {
        let limiter = limiter(1, 100);
        let now = Instant::now();
        assert_eq!(limiter.reserve(CLIENT, DRY_RUN, now), Ok(Some(100)));
        assert_eq!(limiter.reserve(CLIENT, DRY_RUN, now), Ok(Some(0)));
        limiter.settle(CLIENT, 100, 0, now);
        assert_eq!(limiter.balances.lock().len(), 0);

        limiter.settle(CLIENT, 0, 60, now);
        assert_eq!(
            limiter.balances.lock().peek(&CLIENT).map(|b| b.gas),
            Some(40)
        );
    }

    #[test]
    fn a_burst_below_the_computation_limit_is_raised_to_it() {
        let limiter = limiter(1, 40);
        let now = Instant::now();
        assert_eq!(
            limiter.settings_in_force().map(|s| s.burst_gas),
            Some(MAX_COMPUTATION)
        );
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now),
            Ok(Some(MAX_COMPUTATION))
        );
        limiter.settle(CLIENT, MAX_COMPUTATION, MAX_COMPUTATION, now);
        assert_eq!(
            limiter.balances.lock().peek(&CLIENT).map(|b| b.gas),
            Some(0)
        );
    }

    /// Before the node sets the computation limit, a simulation reserves the
    /// whole `burst-gas`, so a second one waits for a refill.
    #[test]
    fn a_simulation_reserves_the_whole_burst_until_the_computation_limit_is_set() {
        let limiter = SimulationGasLimiter::new(
            Some(&SimulationGasLimitConfig {
                gas_per_sec: 10,
                burst_gas: 250,
            }),
            Arc::new(TrafficControllerMetrics::new_for_tests()),
        );
        let now = Instant::now();
        assert_eq!(limiter.reserve(CLIENT, ENFORCED, now), Ok(Some(250)));
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now),
            Err(SimulationGasRefusal {
                retry_after: Duration::from_secs(25)
            })
        );
    }

    #[test]
    fn no_limit_reserves_nothing() {
        let limiter =
            SimulationGasLimiter::new(None, Arc::new(TrafficControllerMetrics::new_for_tests()));
        assert_eq!(limiter.reserve(CLIENT, ENFORCED, Instant::now()), Ok(None));
    }

    #[test]
    fn a_lower_burst_cuts_the_balances() {
        let limiter = limiter(1, 1000);
        let now = Instant::now();
        assert_eq!(limiter.reserve(CLIENT, ENFORCED, now), Ok(Some(100)));
        limiter.reconfigure(None, Some(150));
        assert_eq!(limiter.reserve(CLIENT, ENFORCED, now), Ok(Some(100)));
        assert!(limiter.reserve(CLIENT, ENFORCED, now).is_err());
    }

    #[test]
    fn the_limit_turns_on_only_with_both_values() {
        let limiter =
            SimulationGasLimiter::new(None, Arc::new(TrafficControllerMetrics::new_for_tests()));
        assert!(limiter.validate_reconfigure(Some(10), None).is_err());
        assert!(limiter.validate_reconfigure(Some(10), Some(0)).is_err());
        assert!(limiter.validate_reconfigure(None, None).is_ok());
        limiter.validate_reconfigure(Some(10), Some(20)).unwrap();
        limiter.reconfigure(Some(10), Some(20));
        assert_eq!(
            limiter.settings(),
            Some(SimulationGasLimitConfig {
                gas_per_sec: 10,
                burst_gas: 20
            })
        );
        assert_eq!(limiter.metrics.simulation_burst_gas.get(), 20);
        // Once on, one value can change alone.
        assert!(limiter.validate_reconfigure(None, Some(30)).is_ok());
    }

    #[test]
    fn the_gauges_show_the_settings_in_force() {
        let gauges = |limiter: &SimulationGasLimiter| {
            (
                limiter.metrics.simulation_gas_per_sec.get(),
                limiter.metrics.simulation_burst_gas.get(),
            )
        };
        let off =
            SimulationGasLimiter::new(None, Arc::new(TrafficControllerMetrics::new_for_tests()));
        assert_eq!(gauges(&off), (0, 0));
        let limiter = limiter(10, 250);
        assert_eq!(gauges(&limiter), (10, 250));
        limiter.reconfigure(Some(20), None);
        assert_eq!(gauges(&limiter), (20, 250));
    }

    #[test]
    #[should_panic(expected = "gas-per-sec must be above 0")]
    fn a_zero_rate_stops_the_node() {
        limiter(0, 100);
    }

    #[test]
    fn an_out_of_gas_simulation_is_charged_at_most_the_computation_limit() {
        // Out of gas, the computation cost is the whole budget.
        assert_eq!(charged_gas(50_000_000_000, 1000, 5_000_000), 5_000_000);
        assert_eq!(charged_gas(1001, 1000, 5_000_000), 2);
        assert_eq!(charged_gas(0, 1000, 5_000_000), 0);
    }

    #[test]
    fn a_zero_price_charges_the_computation_limit() {
        assert_eq!(charged_gas(1000, 0, 5_000_000), 5_000_000);
    }

    /// The `n`-th client of `10.0.0.0/8`, for tests that need many clients.
    fn nth_client(n: u32) -> IpAddr {
        IpAddr::V4(Ipv4Addr::from(0x0A00_0000 + n))
    }

    /// Many threads reserve for one client at the same time. Its balance
    /// covers exactly `SLOTS` reservations, so exactly that many pass, in
    /// every round.
    #[test]
    fn reservations_that_many_threads_take_at_once_stop_at_the_balance() {
        const THREADS: usize = 16;
        const SLOTS: u64 = 5;
        const ROUNDS: u32 = 200;
        let limiter = limiter(1, SLOTS * MAX_COMPUTATION);
        let now = Instant::now();
        for round in 0..ROUNDS {
            let client = nth_client(round);
            let barrier = Barrier::new(THREADS);
            let passed = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    scope.spawn(|| {
                        barrier.wait();
                        if let Ok(reserved) = limiter.reserve(client, ENFORCED, now) {
                            assert_eq!(reserved, Some(MAX_COMPUTATION));
                            passed.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
            assert_eq!(
                passed.load(Ordering::Relaxed),
                SLOTS as usize,
                "round {round}"
            );
            assert_eq!(
                limiter.balances.lock().peek(&client).map(|b| b.gas),
                Some(0),
                "round {round}"
            );
        }
    }

    /// Threads reserve and settle for one client at the same time, with a
    /// charge of 0, a partial charge, or the whole reservation. The clock
    /// does not move, so the balance ends at `burst-gas` less the sum of the
    /// charges.
    #[test]
    fn concurrent_settles_lose_and_create_no_gas() {
        const THREADS: u64 = 8;
        const ITERATIONS: u64 = 3_000;
        const PARTIAL_CHARGE: u64 = 37;
        const BURST: u64 = 10_000_000;
        let limiter = limiter(1, BURST);
        let now = Instant::now();
        let charged_in_total = AtomicU64::new(0);
        let barrier = Barrier::new(THREADS as usize);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (limiter, charged_in_total, barrier) = (&limiter, &charged_in_total, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    for iteration in 0..ITERATIONS {
                        let reserved = limiter
                            .reserve(CLIENT, ENFORCED, now)
                            .expect("at most 8 reservations are held at once")
                            .expect("the limit is on");
                        let charged = match (thread + iteration) % 3 {
                            0 => 0,
                            1 => PARTIAL_CHARGE,
                            _ => reserved,
                        };
                        limiter.settle(CLIENT, reserved, charged, now);
                        charged_in_total.fetch_add(charged, Ordering::Relaxed);
                    }
                });
            }
        });
        let charged_in_total = charged_in_total.load(Ordering::Relaxed);
        assert!(charged_in_total > 0);
        assert_eq!(
            limiter.balances.lock().peek(&CLIENT).map(|b| b.gas),
            Some(BURST - charged_in_total)
        );
    }

    /// Threads take reservations for one client and settle them for nothing
    /// or drop them unsettled. The burst leaves no spare reservation, so a
    /// lost refund makes a later reservation fail. At the end the balance is
    /// full again, so it has no entry.
    #[test]
    fn reservations_settled_for_nothing_or_dropped_leave_a_full_balance() {
        const THREADS: u64 = 8;
        const ITERATIONS: u64 = 2_000;
        // One reservation for each thread, and one that the test holds.
        let limiter = Arc::new(limiter(1, (THREADS + 1) * MAX_COMPUTATION));
        let reserve = |limiter: &Arc<SimulationGasLimiter>| {
            let reserved = limiter
                .reserve(CLIENT, ENFORCED, Instant::now())
                .expect("every reservation came back")
                .expect("the limit is on");
            SimulationGasReservation::new(limiter.clone(), CLIENT, reserved)
        };
        let held = reserve(&limiter);
        assert!(limiter.balances.lock().peek(&CLIENT).is_some());
        let barrier = Barrier::new(THREADS as usize);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (limiter, barrier) = (&limiter, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    for iteration in 0..ITERATIONS {
                        let reservation = reserve(limiter);
                        if (thread + iteration) % 2 == 0 {
                            reservation.settle(0, 1);
                        } else {
                            drop(reservation);
                        }
                    }
                });
            }
        });
        drop(held);
        assert!(limiter.balances.lock().peek(&CLIENT).is_none());
    }

    /// Threads reserve and settle for four clients at the same time, each
    /// client with a charge of its own. The clock does not move, so each
    /// balance ends at `burst-gas` less its own charges only.
    #[test]
    fn concurrent_clients_do_not_change_each_others_balances() {
        const THREADS: usize = 8;
        const ITERATIONS: u64 = 1_000;
        const BURST: u64 = 1_000_000;
        let clients = [
            CLIENT,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
        ];
        let charge_of = |index: usize| index as u64 + 1;
        let limiter = limiter(1, BURST);
        let now = Instant::now();
        let barrier = Barrier::new(THREADS);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (limiter, barrier, clients) = (&limiter, &barrier, &clients);
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..ITERATIONS {
                        for offset in 0..clients.len() {
                            let index = (thread + offset) % clients.len();
                            let reserved = limiter
                                .reserve(clients[index], ENFORCED, now)
                                .expect("at most 8 reservations of a client are held at once")
                                .expect("the limit is on");
                            limiter.settle(clients[index], reserved, charge_of(index), now);
                        }
                    }
                });
            }
        });
        let settles_per_client = THREADS as u64 * ITERATIONS;
        let balances = limiter.balances.lock();
        for (index, client) in clients.iter().enumerate() {
            assert_eq!(
                balances.peek(client).map(|b| b.gas),
                Some(BURST - charge_of(index) * settles_per_client),
                "{client:?}"
            );
        }
    }

    /// Threads reserve and settle for four clients while another thread
    /// changes `burst-gas`, `gas-per-sec` and the reservation size many
    /// times. Nothing panics, and after a lower `burst-gas` the next refill
    /// cuts every balance to it.
    #[test]
    fn runtime_changes_while_threads_reserve_and_settle_leave_balances_within_the_burst() {
        const WORKERS: usize = 6;
        const ITERATIONS: u32 = 3_000;
        const FINAL_BURST: u64 = 150;
        let clients = [nth_client(0), nth_client(1), nth_client(2), nth_client(3)];
        let limiter = limiter(1, 1_000);
        let barrier = Barrier::new(WORKERS + 1);
        let working = AtomicUsize::new(WORKERS);
        let changes = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for worker in 0..WORKERS {
                let (limiter, barrier, clients, working) = (&limiter, &barrier, &clients, &working);
                scope.spawn(move || {
                    // Counts the worker out also when it panics, so that the
                    // changes stop.
                    struct CountedOut<'a>(&'a AtomicUsize);
                    impl Drop for CountedOut<'_> {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                    let _counted_out = CountedOut(working);
                    barrier.wait();
                    for iteration in 0..ITERATIONS {
                        let client = clients[(worker + iteration as usize) % clients.len()];
                        if let Ok(Some(reserved)) =
                            limiter.reserve(client, ENFORCED, Instant::now())
                        {
                            limiter.settle(client, reserved, reserved / 2, Instant::now());
                        }
                    }
                });
            }
            let (limiter, barrier, working, changes) = (&limiter, &barrier, &working, &changes);
            scope.spawn(move || {
                barrier.wait();
                // Changes until the workers end, so that all their work meets
                // changes.
                while working.load(Ordering::Relaxed) > 0 {
                    let change = changes.fetch_add(1, Ordering::Relaxed) % 3;
                    limiter
                        .reconfigure(Some([1, 1_000, 10][change]), Some([1_000, 50, 300][change]));
                    limiter.set_max_computation([100, 40, 1_000][change]);
                }
            });
        });
        assert!(changes.load(Ordering::Relaxed) > 0);

        // Each client gets a balance above the final burst: a refill much
        // later fills it, and a reservation that is held takes from it.
        limiter.reconfigure(Some(1), Some(1_000));
        limiter.set_max_computation(MAX_COMPUTATION);
        let later = Instant::now() + Duration::from_secs(10_000);
        for client in clients {
            assert_eq!(
                limiter.reserve(client, ENFORCED, later),
                Ok(Some(MAX_COMPUTATION))
            );
            let gas = limiter.balances.lock().peek(&client).map(|b| b.gas);
            assert_eq!(gas, Some(1_000 - MAX_COMPUTATION), "{client:?}");
        }
        limiter.reconfigure(None, Some(FINAL_BURST));
        for client in clients {
            let reserved = limiter.reserve(client, ENFORCED, later);
            let gas = limiter.balances.lock().peek(&client).map(|b| b.gas);
            assert_eq!(
                (reserved, gas),
                (
                    Ok(Some(MAX_COMPUTATION)),
                    Some(FINAL_BURST - MAX_COMPUTATION)
                ),
                "{client:?}"
            );
        }
    }

    /// Pins the current behaviour, which is an open question: a drained
    /// client that the cache of balances evicts starts again with a full
    /// balance, and the reservation it held settles without a charge.
    /// Other clients reserve from many threads at once to fill the cache.
    /// Each eviction counts in `rate_limiter_evictions`, as an eviction of
    /// the caches of the policies does.
    #[test]
    fn an_evicted_drained_client_starts_again_with_a_full_balance() {
        const THREADS: usize = 8;
        let limiter = limiter(1, MAX_COMPUTATION);
        let now = Instant::now();
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now),
            Ok(Some(MAX_COMPUTATION))
        );
        assert!(limiter.reserve(CLIENT, ENFORCED, now).is_err());

        let barrier = Barrier::new(THREADS);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (limiter, barrier) = (&limiter, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    for n in (thread..MAX_TRACKED_CLIENTS).step_by(THREADS) {
                        let other_client = nth_client(1_000_000 + n as u32);
                        assert_eq!(
                            limiter.reserve(other_client, ENFORCED, now),
                            Ok(Some(MAX_COMPUTATION))
                        );
                    }
                });
            }
        });
        assert_eq!(limiter.balances.lock().len(), MAX_TRACKED_CLIENTS);
        assert!(limiter.balances.lock().peek(&CLIENT).is_none());
        let evictions = &limiter.metrics.rate_limiter_evictions;
        assert_eq!(evictions.get(), 1);

        limiter.settle(CLIENT, MAX_COMPUTATION, 30, now);
        assert!(limiter.balances.lock().peek(&CLIENT).is_none());
        assert_eq!(evictions.get(), 1);
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now),
            Ok(Some(MAX_COMPUTATION))
        );
        assert_eq!(evictions.get(), 2);
        // A settle that charges more than the evicted reservation covered
        // adds an entry, which evicts another client.
        let evicted = (0..MAX_TRACKED_CLIENTS as u32)
            .map(|n| nth_client(1_000_000 + n))
            .find(|client| limiter.balances.lock().peek(client).is_none())
            .expect("adding the balance of the client evicted another one");
        limiter.settle(evicted, 0, 60, now);
        assert_eq!(
            limiter
                .balances
                .lock()
                .peek(&evicted)
                .map(|balance| balance.gas),
            Some(MAX_COMPUTATION - 60)
        );
        assert_eq!(evictions.get(), 3);
        // A client in the cache evicts nobody.
        assert_eq!(
            limiter.reserve(evicted, ENFORCED, now),
            Err(SimulationGasRefusal {
                retry_after: Duration::from_secs(60)
            })
        );
        assert_eq!(evictions.get(), 3);
    }

    /// Starts `operation` on a thread while the test holds the lock of the
    /// balances, so that the operation waits for it. Then makes `change`,
    /// as `reconfigure` does while it holds that lock, and lets the
    /// operation go on.
    fn run_while_the_settings_change<T: Send>(
        limiter: &SimulationGasLimiter,
        operation: impl FnOnce() -> T + Send,
        change: impl FnOnce(),
    ) -> T {
        let balances = limiter.balances.lock();
        std::thread::scope(|scope| {
            let operation = scope.spawn(operation);
            // Time for the operation to start and wait for the lock.
            std::thread::sleep(Duration::from_millis(200));
            change();
            drop(balances);
            operation.join().unwrap()
        })
    }

    #[test]
    fn a_reservation_that_waits_during_a_lower_burst_uses_the_lower_burst() {
        let limiter = limiter(1, 1_000);
        let now = Instant::now();
        let reserved = run_while_the_settings_change(
            &limiter,
            || limiter.reserve(CLIENT, ENFORCED, now),
            || {
                limiter
                    .settings
                    .store(Some(Arc::new(SimulationGasLimitConfig {
                        gas_per_sec: 1,
                        burst_gas: 150,
                    })))
            },
        );
        let gas = limiter.balances.lock().peek(&CLIENT).map(|b| b.gas);
        assert_eq!((reserved, gas), (Ok(Some(MAX_COMPUTATION)), Some(50)));
    }

    #[test]
    fn a_reservation_that_waits_during_a_smaller_size_uses_the_smaller_size() {
        let limiter = limiter(1, 1_000);
        let now = Instant::now();
        let reserved = run_while_the_settings_change(
            &limiter,
            || limiter.reserve(CLIENT, ENFORCED, now),
            // What `set_max_computation` does while it holds that lock.
            || limiter.max_computation.store(40, Ordering::Relaxed),
        );
        assert_eq!(reserved, Ok(Some(40)));
    }

    #[test]
    fn a_settle_that_waits_during_a_higher_burst_keeps_the_low_balance() {
        let limiter = limiter(1, MAX_COMPUTATION);
        let now = Instant::now();
        assert_eq!(
            limiter.reserve(CLIENT, ENFORCED, now),
            Ok(Some(MAX_COMPUTATION))
        );
        run_while_the_settings_change(
            &limiter,
            || limiter.settle(CLIENT, MAX_COMPUTATION, 0, now),
            || {
                limiter
                    .settings
                    .store(Some(Arc::new(SimulationGasLimitConfig {
                        gas_per_sec: 1,
                        burst_gas: 1_000,
                    })))
            },
        );
        assert_eq!(
            limiter.balances.lock().peek(&CLIENT).map(|b| b.gas),
            Some(MAX_COMPUTATION)
        );
    }
}
