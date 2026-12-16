// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Protocol level traffic control. Tallies are charged to the spam and error
//! policies inline, so a breaching client is blocked before
//! [`CheckedClient::tally`] returns.

mod block_log;
mod client_access;
pub mod metrics;
pub mod policies;
pub mod sim;
mod simulation_gas;

use std::{
    fmt::Debug,
    net::{IpAddr, SocketAddr},
    str,
    sync::Arc,
    time::Instant,
};

use iota_types::{
    error::IotaError,
    traffic_control::{
        AccessRuleAction, ClientIdSource, PolicyConfig, PolicyType, TrafficControlReconfigParams,
        Weight,
    },
};
use tracing::error;

use self::{
    block_log::BlockReason,
    client_access::{ClientAccessManager, client_prefix, parse_access_rule},
    metrics::TrafficControllerMetrics,
    simulation_gas::SimulationGasLimiter,
};
use crate::policies::{MAX_CLIENT_THRESHOLD, TrafficControlPolicy, TrafficTally};
pub use crate::simulation_gas::{SimulationGasRefusal, SimulationGasReservation};

fn invalid_access_rule(network: &str, error: String) -> IotaError {
    IotaError::InvalidAdminRequest(format!("{network:?}: {error}"))
}

/// The spam and error policies.
struct Policies {
    spam: TrafficControlPolicy,
    error: TrafficControlPolicy,
}

/// What the access rules, the blocklist and the default action decide for a
/// request, with dry run considered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientAccess {
    /// Serve the request, and charge nothing for it: do not tally it, so that
    /// no policy counts or blocks the client. An allow rule decides for the
    /// client, or dry run serves a request that the node would refuse.
    Allowed,
    /// Serve the request, and tally it.
    Limited,
    /// Refuse the request without handling it, and do not tally it.
    Refused,
}

impl ClientAccess {
    /// Whether to handle the request. It is false only for
    /// [`Self::Refused`]: the caller then sends the refusal and does not
    /// tally the request.
    pub(crate) fn is_served(self) -> bool {
        self != Self::Refused
    }
}

/// A client that [`TrafficController::check`] serves, with what the check
/// decided for it. Tally each request of the client with [`Self::tally`].
#[derive(Clone, Debug)]
pub struct CheckedClient {
    traffic_controller: TrafficController,
    ip: Option<IpAddr>,
    allowed: bool,
}

impl CheckedClient {
    /// Charges one request of the client against the spam policy with
    /// `spam_weight`, and against the error policy with the weight and the
    /// type of its error, if it failed. Does nothing when the check charges
    /// nothing for the client (an allow rule serves it, or dry run serves a
    /// request that the node would refuse), so that no policy counts or blocks
    /// the client.
    pub fn tally(&self, spam_weight: Weight, error_info: Option<(Weight, String)>) {
        if self.allowed {
            return;
        }
        self.traffic_controller.tally(TrafficTally {
            direct: self.ip,
            through_fullnode: None,
            error_info,
            spam_weight,
        });
    }

    /// Reserves gas for one simulation of the client. Returns `None` when
    /// there is nothing to reserve: simulations have no gas limit, an allow
    /// rule served the client at its check, dry run served a request that the
    /// node would refuse, or the node could not resolve the address of the
    /// client, as the policies charge nobody for such a request. In dry run a
    /// client over the limit is served, and counted.
    ///
    /// # Errors
    ///
    /// [`SimulationGasRefusal`] while the client's balance is below the
    /// reservation: the computation limit of one transaction, or the whole
    /// `burst-gas` until the node sets that limit.
    pub fn reserve_simulation_gas(
        &self,
    ) -> Result<Option<SimulationGasReservation>, SimulationGasRefusal> {
        let access = if self.allowed {
            ClientAccess::Allowed
        } else {
            ClientAccess::Limited
        };
        self.traffic_controller
            .reserve_simulation_gas(self.ip, access)
    }
}

/// [`TrafficController::check`] refuses the client: do not handle the
/// request, and do not tally it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientRefused;

impl std::fmt::Display for ClientRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("traffic control refuses the client")
    }
}

impl std::error::Error for ClientRefused {}

#[derive(Clone)]
pub struct TrafficController {
    client_access: Arc<ClientAccessManager>,
    policies: Arc<Policies>,
    simulation_gas: Arc<SimulationGasLimiter>,
    policy_config: Arc<PolicyConfig>,
    metrics: Arc<TrafficControllerMetrics>,
}

impl Debug for TrafficController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // NOTE: we do not want to print the contents of the blocklists to logs
        // given that (1) it contains all requests IPs, and (2) it could be quite
        // large. Instead, we print lengths of the blocklists. Further, we prefer
        // to get length from the metrics rather than from the blocklists themselves
        // to avoid unnecessarily acquiring the read lock.
        f.debug_struct("TrafficController")
            .field(
                "connection_ip_blocklist_len",
                &self.metrics.connection_ip_blocklist_len.get(),
            )
            .field(
                "proxy_ip_blocklist_len",
                &self.metrics.proxy_ip_blocklist_len.get(),
            )
            .finish()
    }
}

impl TrafficController {
    /// Must be called from within a tokio runtime, since it spawns the task
    /// that drops expired blocks.
    ///
    /// # Panics
    ///
    /// If an access rule is neither an IP address nor a CIDR network, if it
    /// has host bits set or an IPv4 part with a leading zero, if
    /// `access-rules.rules` holds the same network twice
    /// or a rule after a rule that holds all of its addresses, if a blocklist
    /// TTL exceeds the maximum, if `ipv6-prefix-len` is out of range, if a
    /// `freq-threshold` policy has a `burst-secs` of 0, or if a value of
    /// `simulation-gas-limit` is 0.
    pub fn init(policy_config: PolicyConfig, metrics: Arc<TrafficControllerMetrics>) -> Self {
        let client_access = Arc::new(ClientAccessManager::new(&policy_config, metrics.clone()));
        let policies = Policies {
            spam: TrafficControlPolicy::from_policy_type(
                &policy_config.spam_policy_type,
                policy_config.connection_blocklist_ttl_sec,
                metrics.rate_limiter_evictions.clone(),
            ),
            error: TrafficControlPolicy::from_policy_type(
                &policy_config.error_policy_type,
                policy_config.connection_blocklist_ttl_sec,
                metrics.rate_limiter_evictions.clone(),
            ),
        };
        set_policy_config_metrics(&policies, &policy_config, &metrics);
        let policies = Arc::new(policies);
        let simulation_gas = Arc::new(SimulationGasLimiter::new(
            policy_config.simulation_gas_limit.as_ref(),
            metrics.clone(),
        ));
        Self {
            client_access,
            policies,
            simulation_gas,
            policy_config: Arc::new(policy_config),
            metrics,
        }
    }

    pub fn init_for_test(policy_config: PolicyConfig) -> Self {
        Self::init(
            policy_config,
            Arc::new(TrafficControllerMetrics::new_for_tests()),
        )
    }

    /// The settings in force. A threshold is `None` for a policy that does
    /// not rate limit. The simulation `burst-gas` is the one in force: the
    /// computation limit of one transaction when the configured value is
    /// lower.
    pub fn get_current_state(&self) -> TrafficControlReconfigParams {
        let (connection_blocklist_ttl_sec, proxy_blocklist_ttl_sec) =
            self.client_access.blocklist_ttls_sec();
        let simulation_gas = self.simulation_gas.settings_in_force();
        TrafficControlReconfigParams {
            error_threshold: self.policies.error.client_threshold(),
            spam_threshold: self.policies.spam.client_threshold(),
            dry_run: Some(self.client_access.dry_run()),
            connection_blocklist_ttl_sec: Some(connection_blocklist_ttl_sec),
            proxy_blocklist_ttl_sec: Some(proxy_blocklist_ttl_sec),
            simulation_gas_per_sec: simulation_gas.as_ref().map(|limit| limit.gas_per_sec),
            simulation_burst_gas: simulation_gas.map(|limit| limit.burst_gas),
        }
    }

    /// Sets the computation limit of one transaction,
    /// `max_gas_computation_bucket` of the protocol in force, in gas units.
    /// The node calls it at start and at each epoch change. A simulation
    /// reserves this much of its client's gas balance, and is charged at most
    /// this much. A configured `burst-gas` below the limit is raised to it,
    /// and an error is logged once for this call. Until it is set, a
    /// simulation reserves the whole `burst-gas`.
    pub fn set_max_simulation_computation(&self, gas: u64) {
        self.simulation_gas.set_max_computation(gas);
    }

    /// Reserves gas for one simulation of `client`, which [`Self::check`]
    /// decided as `access`, as [`CheckedClient::reserve_simulation_gas`]
    /// describes.
    pub(crate) fn reserve_simulation_gas(
        &self,
        client: Option<IpAddr>,
        access: ClientAccess,
    ) -> Result<Option<SimulationGasReservation>, SimulationGasRefusal> {
        let Some(client) = client.filter(|_| access != ClientAccess::Allowed) else {
            return Ok(None);
        };
        let client = client_prefix(client, self.policy_config.ipv6_prefix_len);
        let Some(reserved) =
            self.simulation_gas
                .reserve(client, self.client_access.dry_run(), Instant::now())?
        else {
            return Ok(None);
        };
        Ok(Some(SimulationGasReservation::new(
            self.simulation_gas.clone(),
            client,
            reserved,
        )))
    }

    /// Adds the access rule `action` `network`, where `network` is an IP
    /// address or a CIDR network, and returns whether the rules did not hold
    /// it already. The next check applies it. The node puts the rule before the
    /// first rule that holds `network`, or at the end. The rule lasts until
    /// the node restarts.
    ///
    /// # Errors
    ///
    /// [`IotaError::InvalidAdminRequest`] if `network` is neither an IP
    /// address nor a CIDR network, if it has host bits set or an IPv4 part with
    /// a leading zero, or if the rules hold the same network with the other
    /// action. A rejected rule changes
    /// nothing.
    pub fn add_access_rule(
        &self,
        action: AccessRuleAction,
        network: &str,
    ) -> Result<bool, IotaError> {
        let parsed = parse_access_rule(network).map_err(|err| invalid_access_rule(network, err))?;
        self.client_access
            .add_rule(action, parsed)
            .map_err(IotaError::InvalidAdminRequest)
    }

    /// Removes the access rule `action` `network`, and returns whether the
    /// rules held it. The network is compared in its canonical form, so
    /// `::ffff:198.51.100.0/120` removes `198.51.100.0/24`.
    ///
    /// # Errors
    ///
    /// [`IotaError::InvalidAdminRequest`] if `network` is neither an IP
    /// address nor a CIDR network, or if it has host bits set or an IPv4 part
    /// with a leading zero.
    pub fn remove_access_rule(
        &self,
        action: AccessRuleAction,
        network: &str,
    ) -> Result<bool, IotaError> {
        let parsed = parse_access_rule(network).map_err(|err| invalid_access_rule(network, err))?;
        Ok(self.client_access.remove_rule(action, parsed))
    }

    /// Applies an operator initiated policy change. Changing a threshold
    /// discards the accumulated rate limiter state of every tracked client.
    pub fn admin_reconfigure(
        &self,
        params: TrafficControlReconfigParams,
    ) -> Result<TrafficControlReconfigParams, IotaError> {
        let TrafficControlReconfigParams {
            error_threshold,
            spam_threshold,
            dry_run,
            connection_blocklist_ttl_sec,
            proxy_blocklist_ttl_sec,
            simulation_gas_per_sec,
            simulation_burst_gas,
        } = params;
        let updates = [
            (
                error_threshold,
                &self.policies.error,
                &self.metrics.error_client_threshold,
            ),
            (
                spam_threshold,
                &self.policies.spam,
                &self.metrics.spam_client_threshold,
            ),
        ];
        // Validate the whole request first, so a rejected one applies nothing.
        for (threshold, policy, _) in updates {
            if let Some(threshold) = threshold {
                validate_threshold(policy, threshold)?;
            }
        }
        self.client_access
            .validate_reconfigure(connection_blocklist_ttl_sec, proxy_blocklist_ttl_sec)
            .map_err(IotaError::InvalidAdminRequest)?;
        self.simulation_gas
            .validate_reconfigure(simulation_gas_per_sec, simulation_burst_gas)
            .map_err(IotaError::InvalidAdminRequest)?;
        for (threshold, policy, gauge) in updates {
            if let Some(threshold) = threshold {
                policy.set_client_threshold(threshold);
                gauge.set(threshold as i64);
            }
        }
        self.client_access.reconfigure(
            dry_run,
            connection_blocklist_ttl_sec,
            proxy_blocklist_ttl_sec,
        );
        self.simulation_gas
            .reconfigure(simulation_gas_per_sec, simulation_burst_gas);

        Ok(self.get_current_state())
    }

    /// Charges the tally against the spam and error policies, and has the
    /// client access manager refuse each client that breaches one, before
    /// returning. An IPv6 client is charged for the first `ipv6-prefix-len`
    /// bits of its address. It charges a client that the check decided as
    /// allowed too (an allow rule, or dry run), so tally through
    /// [`CheckedClient::tally`], which skips such a client.
    pub(crate) fn tally(&self, mut tally: TrafficTally) {
        let policies = &self.policies;
        let ipv6_prefix_len = self.policy_config.ipv6_prefix_len;
        tally.direct = tally
            .direct
            .map(|client| client_prefix(client, ipv6_prefix_len));
        tally.through_fullnode = tally
            .through_fullnode
            .map(|client| client_prefix(client, ipv6_prefix_len));
        self.metrics.tallies.inc();
        if tally.spam_weight.is_sampled() && self.policy_config.spam_sample_rate.is_sampled() {
            let response = policies.spam.charge(&tally);
            self.metrics.tally_handled.inc();
            self.client_access.block(response, BlockReason::Spam);
        }
        if let Some((error_weight, error_type)) = &tally.error_info {
            if error_weight.is_sampled() {
                self.metrics
                    .tally_error_types
                    .with_label_values(&[error_type.as_str()])
                    .inc();
                let response = policies.error.charge(&tally);
                self.metrics.error_tally_handled.inc();
                self.client_access.block(response, BlockReason::Error);
            }
        }
    }

    /// Whether to serve a request from `client`, with dry run considered.
    /// Returns the client to tally the request through, or [`ClientRefused`].
    /// The access rules match the full address of `client`. A request whose
    /// client IP the node could not resolve matches no rule, so the default
    /// action decides it. Under dry run a client that the rules or the
    /// blocklist refuse is served, and counted.
    pub fn check(
        &self,
        client: &Option<IpAddr>,
        proxied_client: &Option<IpAddr>,
    ) -> Result<CheckedClient, ClientRefused> {
        let access = self.client_access.check(client, proxied_client);
        if !access.is_served() {
            return Err(ClientRefused);
        }
        Ok(CheckedClient {
            traffic_controller: self.clone(),
            ip: *client,
            allowed: access == ClientAccess::Allowed,
        })
    }
}

fn validate_threshold(policy: &TrafficControlPolicy, threshold: u64) -> Result<(), IotaError> {
    if threshold > MAX_CLIENT_THRESHOLD {
        return Err(IotaError::InvalidAdminRequest(format!(
            "Threshold {threshold} exceeds the maximum of {MAX_CLIENT_THRESHOLD}"
        )));
    }
    if policy.client_threshold().is_none() {
        return Err(IotaError::InvalidAdminRequest(
            "Unsupported prior policy type during traffic control reconfiguration".to_string(),
        ));
    }
    Ok(())
}

/// Reports the thresholds the policies enforce.
fn set_policy_config_metrics(
    policies: &Policies,
    policy_config: &PolicyConfig,
    metrics: &TrafficControllerMetrics,
) {
    if let Some(threshold) = policies.spam.client_threshold() {
        metrics.spam_client_threshold.set(threshold as i64);
    }
    if let Some(threshold) = policies.error.client_threshold() {
        metrics.error_client_threshold.set(threshold as i64);
    }
    if let PolicyType::FreqThreshold(config) = &policy_config.spam_policy_type {
        metrics
            .spam_proxied_client_threshold
            .set(config.proxied_client_threshold.min(MAX_CLIENT_THRESHOLD) as i64);
    }
    if let PolicyType::FreqThreshold(config) = &policy_config.error_policy_type {
        metrics
            .error_proxied_client_threshold
            .set(config.proxied_client_threshold.min(MAX_CLIENT_THRESHOLD) as i64);
    }
}

pub fn parse_ip(ip: &str) -> Option<IpAddr> {
    ip.parse::<IpAddr>().ok().or_else(|| {
        ip.parse::<SocketAddr>()
            .ok()
            .map(|socket_addr| socket_addr.ip())
            .or_else(|| {
                error!("Failed to parse value of {:?} to ip address or socket.", ip,);
                None
            })
    })
}

/// Outcome of resolving the client IP for an incoming request.
#[derive(Debug)]
pub enum ClientIpStatus {
    Ok(IpAddr),
    /// `SocketAddr` source but the IO type did not expose a remote address
    /// (e.g. Unix sockets, custom transports). In tests this is usually a
    /// programming error; in production it usually means a misconfigured
    /// transport.
    SocketAddrMissing,
    /// `XForwardedFor` source but no `x-forwarded-for` header on the request.
    XForwardedForHeaderMissing,
    /// `XForwardedFor` source but the entry this node selects was not valid
    /// UTF-8. Bytes in the rest of the header do not reach this case.
    XForwardedForInvalidUtf8,
    /// `XForwardedFor` configured with `num_hops == 0` (operator misconfig).
    /// Carries the header entries, which the operator counts to get the hop
    /// count.
    XForwardedForZeroHops {
        entries: Vec<String>,
    },
    /// `XForwardedFor` configured with `expected` hops but the header
    /// only had `actual` entries.
    XForwardedForConfigMismatch {
        expected: usize,
        actual: usize,
    },
    /// `XForwardedFor` source but the entry this node selects did not parse as
    /// an IP address. Entries the node does not select do not reach this case.
    XForwardedForUnparsable,
}

impl ClientIpStatus {
    /// Whether the server refuses a request with this outcome.
    pub fn should_refuse_request(&self) -> bool {
        matches!(
            self,
            Self::SocketAddrMissing | Self::XForwardedForInvalidUtf8
        )
    }
}

/// Reports what the node read, in the words an operator needs to act on it.
/// The three servers share this text, and the hop-count procedure in the
/// operator guide reads the entries out of the zero-hop line.
impl std::fmt::Display for ClientIpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok(client) => write!(f, "The client IP is {client}."),
            Self::SocketAddrMissing => write!(
                f,
                "The request carries no peer address. Check the transport, or use the \
                `x-forwarded-for` client-id-source if a proxy serves this node."
            ),
            Self::XForwardedForHeaderMissing => write!(
                f,
                "The request carries no x-forwarded-for header, although this node reads the \
                client IP from that header. The request reached the node without its proxy."
            ),
            Self::XForwardedForInvalidUtf8 => write!(
                f,
                "The x-forwarded-for entry this node selects is not valid UTF-8."
            ),
            Self::XForwardedForZeroHops { entries } => write!(
                f,
                "x-forwarded-for: 0 specified. x-forwarded-for contents: {entries:?}. Please \
                assign a nonzero number of hops, or use the `socket-addr` client-id-source if \
                requests do not reach this node through a proxy. Until then the node reads no \
                client IP."
            ),
            Self::XForwardedForConfigMismatch { expected, actual } => write!(
                f,
                "The x-forwarded-for header holds {actual} entries, but {expected} hops are \
                configured. Please set the `x-forwarded-for` value under `client-id-source` to \
                the number of proxies in front of this node."
            ),
            Self::XForwardedForUnparsable => write!(
                f,
                "The x-forwarded-for entry this node selects is not an IP address."
            ),
        }
    }
}

/// The entries of the `x-forwarded-for` header, over every field of it and in
/// order. Empty when the request carries no such header.
fn forwarded_entries(headers: &http::HeaderMap) -> Vec<&[u8]> {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .flat_map(|field| field.as_bytes().split(|byte| *byte == b','))
        .map(|entry| entry.trim_ascii())
        .collect()
}

/// How many proxies the `x-forwarded-for` header of a request reports, or
/// `None` when it carries no such header. Reported whatever the client-id
/// source is, so that an operator can tell a misconfigured proxy from a
/// correct one.
pub fn forwarded_hop_depth(headers: &http::HeaderMap) -> Option<usize> {
    let entries = forwarded_entries(headers);
    (!entries.is_empty()).then(|| entries.len().saturating_sub(1))
}

/// Resolve the client IP for an incoming request.
pub fn get_client_ip(
    headers: &http::HeaderMap,
    remote_addr: Option<SocketAddr>,
    source: &ClientIdSource,
) -> ClientIpStatus {
    match source {
        ClientIdSource::SocketAddr => match remote_addr {
            Some(addr) => ClientIpStatus::Ok(addr.ip()),
            None => ClientIpStatus::SocketAddrMissing,
        },
        ClientIdSource::XForwardedFor(num_hops) => {
            // A proxy either appends to the value the client sent or adds a
            // field of its own, so a client could otherwise hide the entry its
            // proxy wrote.
            let raw_entries = forwarded_entries(headers);
            if raw_entries.is_empty() {
                return ClientIpStatus::XForwardedForHeaderMissing;
            }
            if *num_hops == 0 {
                return ClientIpStatus::XForwardedForZeroHops {
                    entries: raw_entries
                        .iter()
                        .map(|entry| String::from_utf8_lossy(entry).into_owned())
                        .collect(),
                };
            }
            if raw_entries.len() < *num_hops {
                return ClientIpStatus::XForwardedForConfigMismatch {
                    expected: *num_hops,
                    actual: raw_entries.len(),
                };
            }
            let Ok(entry) = str::from_utf8(raw_entries[raw_entries.len() - num_hops]) else {
                return ClientIpStatus::XForwardedForInvalidUtf8;
            };
            match parse_ip(entry) {
                Some(ip) => ClientIpStatus::Ok(ip),
                None => ClientIpStatus::XForwardedForUnparsable,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use iota_macros::sim_test;
    use iota_types::traffic_control::{
        AccessRule, AccessRuleAction, AccessRules, DefaultAction, FreqThresholdConfig,
        SimulationGasLimitConfig, Weight, default_blocklist_ttl_sec,
    };

    use super::*;
    use crate::{
        block_log::tests::{CapturedLog, capture_plain},
        client_access::MAX_BLOCKLIST_TTL_SEC,
    };

    const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

    /// The policy that the request breaches.
    #[derive(Clone, Copy)]
    enum PolicyKind {
        Spam,
        Error,
    }

    /// Blocks the direct client on every tally of the given policy.
    fn policy_config(dry_run: bool, kind: PolicyKind) -> PolicyConfig {
        let error = matches!(kind, PolicyKind::Error);
        let blocking_policy = PolicyType::TestNConnIP(1);
        PolicyConfig {
            spam_policy_type: if error {
                PolicyType::NoOp
            } else {
                blocking_policy.clone()
            },
            error_policy_type: if error {
                blocking_policy
            } else {
                PolicyType::NoOp
            },
            spam_sample_rate: Weight::one(),
            // A TTL of zero would block nothing.
            connection_blocklist_ttl_sec: 120,
            dry_run,
            ..Default::default()
        }
    }

    fn breach(kind: PolicyKind) -> TrafficTally {
        let error_info =
            matches!(kind, PolicyKind::Error).then(|| (Weight::one(), "error".to_string()));
        TrafficTally::new(Some(CLIENT), None, error_info, Weight::one())
    }

    #[tokio::test]
    async fn test_dry_run_reports_the_block_it_does_not_apply() {
        let controller = TrafficController::init_for_test(policy_config(true, PolicyKind::Spam));
        controller.tally(breach(PolicyKind::Spam));
        assert_eq!(controller.metrics.connection_ip_blocklist_len.get(), 1);

        // Dry run lets the request through, but it counts the client that the
        // node would block.
        assert!(controller.check(&Some(CLIENT), &None).is_ok());
        assert_eq!(controller.metrics.num_dry_run_blocked_requests.get(), 1);
    }

    #[tokio::test]
    async fn test_the_admin_api_turns_dry_run_off_at_once() {
        let controller = TrafficController::init_for_test(policy_config(true, PolicyKind::Spam));
        controller.tally(breach(PolicyKind::Spam));
        assert!(controller.check(&Some(CLIENT), &None).is_ok());

        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                error_threshold: None,
                spam_threshold: None,
                dry_run: Some(false),
                connection_blocklist_ttl_sec: None,
                proxy_blocklist_ttl_sec: None,
                ..Default::default()
            })
            .expect("the request changes only the dry-run flag");

        // The next check must read the new value, not the value at startup.
        assert!(!controller.check(&Some(CLIENT), &None).is_ok());
    }

    #[tokio::test]
    async fn test_dry_run_reports_an_error_block_it_does_not_apply() {
        let controller = TrafficController::init_for_test(policy_config(true, PolicyKind::Error));
        controller.tally(breach(PolicyKind::Error));
        assert_eq!(controller.metrics.connection_ip_blocklist_len.get(), 1);
        assert!(controller.check(&Some(CLIENT), &None).is_ok());
    }

    #[tokio::test]
    async fn a_block_logs_one_line_however_often_the_client_breaches() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let log = capture_plain(|| {
            for _ in 0..3 {
                controller.tally(breach(PolicyKind::Spam));
            }
        });
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=10.0.0.1 reason=spam ttl_secs=120"),
            "{line}"
        );
    }

    #[tokio::test]
    async fn an_error_block_logs_the_error_reason() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Error));
        let log = capture_plain(|| controller.tally(breach(PolicyKind::Error)));
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=10.0.0.1 reason=error ttl_secs=120"),
            "{line}"
        );
    }

    #[tokio::test]
    async fn a_breach_after_the_block_expired_logs_again() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let log = capture_plain(|| {
            controller.tally(breach(PolicyKind::Spam));
            controller.client_access.expire_client_blocks();
            controller.tally(breach(PolicyKind::Spam));
        });
        assert_eq!(log.block_lines().len(), 2);
    }

    #[tokio::test]
    async fn dry_run_logs_no_block() {
        let controller = TrafficController::init_for_test(policy_config(true, PolicyKind::Spam));
        let log = capture_plain(|| controller.tally(breach(PolicyKind::Spam)));
        assert_eq!(log.block_lines(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn turning_dry_run_off_logs_the_blocks_that_take_effect() {
        let controller = TrafficController::init_for_test(policy_config(true, PolicyKind::Spam));
        controller.tally(breach(PolicyKind::Spam));

        // The node refuses the client from now on, and does not tally the
        // requests it refuses, so the line has to come from the switch.
        let log = capture_plain(|| {
            controller
                .admin_reconfigure(TrafficControlReconfigParams {
                    error_threshold: None,
                    spam_threshold: None,
                    dry_run: Some(false),
                    connection_blocklist_ttl_sec: None,
                    proxy_blocklist_ttl_sec: None,
                    ..Default::default()
                })
                .expect("the request changes only the dry-run flag");
        });
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=10.0.0.1 reason=spam ttl_secs=120"),
            "{line}"
        );
    }

    /// Handles one request as each transport does: checks the client, and
    /// tallies the request of a client that the node serves.
    fn serve(controller: &TrafficController) -> Result<CheckedClient, ClientRefused> {
        let client = controller.check(&Some(CLIENT), &None)?;
        client.tally(Weight::one(), None);
        Ok(client)
    }

    /// Under dry run the node serves a request that it would refuse, counts it
    /// in the dry-run counter of its refusal step, and charges nothing for it:
    /// no tally, so no block, no block line when dry run goes off.
    #[tokio::test]
    async fn dry_run_charges_nothing_for_a_request_that_it_would_refuse() {
        #[derive(Clone, Copy, Debug)]
        enum Step {
            DenyRule,
            DefaultDeny,
            Blocklist,
        }
        const REQUESTS: u64 = 5;
        for step in [Step::DenyRule, Step::DefaultDeny, Step::Blocklist] {
            let mut config = policy_config(true, PolicyKind::Spam);
            match step {
                Step::DenyRule => {
                    config.access_rules.rules = vec![AccessRule {
                        action: AccessRuleAction::Deny,
                        network: CLIENT.to_string(),
                    }]
                }
                Step::DefaultDeny => config.access_rules.default = DefaultAction::Deny,
                Step::Blocklist => {}
            }
            let controller = TrafficController::init_for_test(config);
            let tallies_before = match step {
                Step::Blocklist => {
                    controller.tally(breach(PolicyKind::Spam));
                    1
                }
                _ => 0,
            };
            for _ in 0..REQUESTS {
                assert!(serve(&controller).is_ok(), "{step:?}");
            }
            let metrics = &controller.metrics;
            let dry_run_counts = [
                metrics.num_dry_run_deny_rule_requests.get(),
                metrics.num_dry_run_default_deny_requests.get(),
                metrics.num_dry_run_blocked_requests.get(),
            ];
            assert_eq!(
                dry_run_counts,
                match step {
                    Step::DenyRule => [REQUESTS, 0, 0],
                    Step::DefaultDeny => [0, REQUESTS, 0],
                    Step::Blocklist => [0, 0, REQUESTS],
                },
                "{step:?}"
            );
            assert_eq!(metrics.tallies.get(), tallies_before, "{step:?}");
            assert_eq!(
                metrics.connection_ip_blocklist_len.get(),
                tallies_before as i64,
                "{step:?}"
            );

            let mut turn_dry_run_off = controller.get_current_state();
            turn_dry_run_off.dry_run = Some(false);
            let log = capture_plain(|| {
                controller
                    .admin_reconfigure(turn_dry_run_off)
                    .expect("the request changes only the dry-run flag");
            });
            assert_eq!(
                log.block_lines().len(),
                tallies_before as usize,
                "{step:?} {:?}",
                log.block_lines()
            );
            assert_eq!(
                controller.check(&Some(CLIENT), &None).unwrap_err(),
                ClientRefused,
                "{step:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_addresses_of_one_ipv6_prefix_are_counted_and_blocked_together() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: PolicyType::TestNConnIP(2),
            ..policy_config(false, PolicyKind::Spam)
        });
        let address =
            |last| IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, last));
        let tally = |client| TrafficTally::new(Some(client), None, None, Weight::one());

        // Neither address reaches the threshold of two alone.
        let log = capture_plain(|| {
            controller.tally(tally(address(1)));
            controller.tally(tally(address(2)));
        });
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=2001:db8:1:2::/64 reason=spam ttl_secs=120"),
            "{line}"
        );
        assert!(!controller.check(&Some(address(3)), &None).is_ok());
    }

    #[tokio::test]
    async fn a_block_of_a_client_behind_a_fullnode_is_not_logged() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: freq_threshold(0),
            spam_sample_rate: Weight::one(),
            dry_run: false,
            ..Default::default()
        });
        let log = capture_plain(|| {
            controller.tally(TrafficTally::new(None, Some(CLIENT), None, Weight::one()))
        });
        assert!(!controller.check(&None, &Some(CLIENT)).is_ok());
        assert_eq!(log.block_lines(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn test_the_admin_api_changes_the_blocklist_ttl() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            connection_blocklist_ttl_sec: 60,
            ..policy_config(false, PolicyKind::Spam)
        });

        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                error_threshold: None,
                spam_threshold: None,
                dry_run: None,
                connection_blocklist_ttl_sec: Some(120),
                proxy_blocklist_ttl_sec: None,
                ..Default::default()
            })
            .expect("the request changes only the connection blocklist TTL");

        // The next block must take the new TTL, not the TTL at startup.
        let log = capture_plain(|| controller.tally(breach(PolicyKind::Spam)));
        let [line] = log.block_lines().try_into().unwrap();
        assert!(line.ends_with(" ttl_secs=120"), "{line}");
        assert!(!controller.check(&Some(CLIENT), &None).is_ok());
        assert_eq!(controller.metrics.connection_blocklist_ttl_sec.get(), 120);
    }

    #[tokio::test]
    async fn test_the_admin_api_rejects_a_blocklist_ttl_above_the_maximum() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        for (connection_blocklist_ttl_sec, proxy_blocklist_ttl_sec) in [
            (Some(MAX_BLOCKLIST_TTL_SEC + 1), Some(5)),
            (Some(5), Some(MAX_BLOCKLIST_TTL_SEC + 1)),
        ] {
            let result = controller.admin_reconfigure(TrafficControlReconfigParams {
                error_threshold: None,
                spam_threshold: None,
                dry_run: Some(true),
                connection_blocklist_ttl_sec,
                proxy_blocklist_ttl_sec,
                ..Default::default()
            });
            assert!(matches!(result, Err(IotaError::InvalidAdminRequest(_))));
        }

        // A rejected request applies nothing, not even its valid settings.
        let state = controller.get_current_state();
        assert_eq!(state.dry_run, Some(false));
        assert_eq!(state.connection_blocklist_ttl_sec, Some(120));
        assert_eq!(
            state.proxy_blocklist_ttl_sec,
            Some(default_blocklist_ttl_sec())
        );
    }

    #[tokio::test]
    async fn test_a_zero_ttl_from_the_admin_api_turns_blocking_off() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                error_threshold: None,
                spam_threshold: None,
                dry_run: None,
                connection_blocklist_ttl_sec: Some(0),
                proxy_blocklist_ttl_sec: Some(0),
                ..Default::default()
            })
            .expect("a zero blocklist TTL is valid");

        let log = capture_plain(|| controller.tally(breach(PolicyKind::Spam)));
        assert_eq!(log.block_lines(), Vec::<String>::new());
        assert!(controller.check(&Some(CLIENT), &None).is_ok());
    }

    /// The tallies the shipped default policy tolerates from one client before
    /// its error policy blocks that client.
    fn default_policy_error_budget() -> u64 {
        let PolicyType::FreqThreshold(config) =
            PolicyConfig::default_dos_protection_policy().error_policy_type
        else {
            panic!("the default policy rate limits errors");
        };
        config.client_threshold * config.burst_secs
    }

    #[tokio::test]
    async fn test_the_default_policy_blocks_a_breaching_client_without_dry_run() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            dry_run: false,
            ..PolicyConfig::default_dos_protection_policy()
        });
        let budget = default_policy_error_budget();

        // Within its budget the client is never blocked.
        for _ in 0..budget {
            controller.tally(breach(PolicyKind::Error));
        }
        assert!(controller.check(&Some(CLIENT), &None).is_ok());

        // Over the budget the shipped blocklist TTL keeps the block in place,
        // thus a later check rejects the client. The bound leaves room for the
        // cells the limiter replenishes while the test runs.
        for _ in 0..budget {
            controller.tally(breach(PolicyKind::Error));
            if !controller.check(&Some(CLIENT), &None).is_ok() {
                return;
            }
        }
        panic!(
            "the default policy blocked no client after {} error tallies",
            2 * budget
        );
    }

    fn freq_threshold(client_threshold: u64) -> PolicyType {
        PolicyType::FreqThreshold(FreqThresholdConfig {
            client_threshold,
            proxied_client_threshold: client_threshold,
            burst_secs: 5,
        })
    }

    #[sim_test]
    async fn test_rejected_reconfiguration_applies_nothing() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: freq_threshold(100),
            error_policy_type: freq_threshold(50),
            dry_run: false,
            ..Default::default()
        });
        // The spam threshold is too large. The error threshold, the dry-run
        // flag and the TTLs are valid, but the controller must apply none of
        // them.
        let result = controller.admin_reconfigure(TrafficControlReconfigParams {
            error_threshold: Some(10),
            spam_threshold: Some(MAX_CLIENT_THRESHOLD + 1),
            dry_run: Some(true),
            connection_blocklist_ttl_sec: Some(5),
            proxy_blocklist_ttl_sec: Some(5),
            ..Default::default()
        });

        assert!(matches!(result, Err(IotaError::InvalidAdminRequest(_))));
        let state = controller.get_current_state();
        assert_eq!(state.error_threshold, Some(50));
        assert_eq!(state.spam_threshold, Some(100));
        assert_eq!(state.dry_run, Some(false));
        assert_eq!(
            state.connection_blocklist_ttl_sec,
            Some(default_blocklist_ttl_sec())
        );
        assert_eq!(
            state.proxy_blocklist_ttl_sec,
            Some(default_blocklist_ttl_sec())
        );
    }

    /// The headers of a request carrying `value` as its `x-forwarded-for`
    /// header.
    fn forwarded(value: &[u8]) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            http::HeaderValue::from_bytes(value).expect("a valid header value"),
        );
        headers
    }

    fn one_hop() -> ClientIdSource {
        ClientIdSource::XForwardedFor(1)
    }

    #[test]
    fn a_byte_the_client_sent_does_not_hide_the_entry_the_proxy_wrote() {
        // The client sent a byte that is not readable as text, and the proxy
        // appended its own entry after it.
        let headers = forwarded(b"\x80, 10.0.0.1");
        assert!(matches!(
            get_client_ip(&headers, None, &one_hop()),
            ClientIpStatus::Ok(client) if client == CLIENT
        ));
    }

    #[test]
    fn the_hop_depth_survives_a_byte_the_client_sent() {
        assert_eq!(forwarded_hop_depth(&forwarded(b"\x80, 10.0.0.1")), Some(1));
        assert_eq!(forwarded_hop_depth(&forwarded(b"10.0.0.1")), Some(0));
        assert_eq!(forwarded_hop_depth(&http::HeaderMap::new()), None);
    }

    #[test]
    fn a_second_header_field_does_not_hide_the_entry_the_proxy_wrote() {
        // A proxy that adds a field of its own rather than appending to the
        // client's leaves the client's field first.
        let mut headers = forwarded(b"10.0.0.9");
        headers.append(
            "x-forwarded-for",
            http::HeaderValue::from_bytes(b"10.0.0.1").expect("a valid header value"),
        );
        assert!(matches!(
            get_client_ip(&headers, None, &one_hop()),
            ClientIpStatus::Ok(client) if client == CLIENT
        ));
    }

    #[test]
    fn a_client_cannot_move_the_selected_entry_by_adding_its_own() {
        let headers = forwarded(b"1.2.3.4, 5.6.7.8, 10.0.0.1");
        assert!(matches!(
            get_client_ip(&headers, None, &one_hop()),
            ClientIpStatus::Ok(client) if client == CLIENT
        ));
    }

    #[test]
    fn an_unreadable_selected_entry_resolves_no_client() {
        let headers = forwarded(b"10.0.0.1, \x80");
        let status = get_client_ip(&headers, None, &one_hop());
        assert!(matches!(status, ClientIpStatus::XForwardedForInvalidUtf8));
        assert!(status.should_refuse_request());
    }

    #[test]
    fn a_selected_entry_that_is_not_an_address_resolves_no_client() {
        let headers = forwarded(b"10.0.0.1, not-an-address");
        let status = get_client_ip(&headers, None, &one_hop());
        assert!(matches!(status, ClientIpStatus::XForwardedForUnparsable));
        assert!(!status.should_refuse_request());
    }

    #[test]
    fn a_request_without_a_peer_address_is_refused() {
        let status = get_client_ip(&http::HeaderMap::new(), None, &ClientIdSource::SocketAddr);
        assert!(matches!(status, ClientIpStatus::SocketAddrMissing));
        assert!(status.should_refuse_request());
    }

    #[test]
    fn the_first_entry_is_selected_when_the_hop_count_equals_the_entry_count() {
        let headers = forwarded(b"10.0.0.1, 5.6.7.8");
        assert!(matches!(
            get_client_ip(&headers, None, &ClientIdSource::XForwardedFor(2)),
            ClientIpStatus::Ok(client) if client == CLIENT
        ));
    }

    #[test]
    fn a_header_shorter_than_the_hop_count_reports_the_mismatch() {
        let headers = forwarded(b"1.2.3.4, 10.0.0.1");
        assert!(matches!(
            get_client_ip(&headers, None, &ClientIdSource::XForwardedFor(3)),
            ClientIpStatus::XForwardedForConfigMismatch {
                expected: 3,
                actual: 2
            }
        ));
    }

    #[test]
    fn zero_hops_reports_the_header_entries() {
        let headers = forwarded(b"1.2.3.4, 10.0.0.1");
        let ClientIpStatus::XForwardedForZeroHops { entries } =
            get_client_ip(&headers, None, &ClientIdSource::XForwardedFor(0))
        else {
            panic!("zero hops names no client");
        };
        // The operator counts the entries after their own address to get the
        // hop count, so every entry has to be reported, in order.
        assert_eq!(entries, vec!["1.2.3.4", "10.0.0.1"]);
    }

    #[test]
    fn the_zero_hop_message_is_the_one_the_operator_script_reads() {
        let headers = forwarded(b"1.2.3.4, 10.0.0.1");
        let status = get_client_ip(&headers, None, &ClientIdSource::XForwardedFor(0));
        // The same pattern `setups/validator/config-traffic-control.sh` greps
        // for. The script counts the entries after the operator's own address,
        // so it needs them in order and inside one pair of brackets.
        let message = status.to_string();
        let start = message
            .find("x-forwarded-for contents: [")
            .expect("the script looks for this prefix");
        let entries = message[start..]
            .split_once("].")
            .expect("the script looks for a closing bracket and a period")
            .0;
        assert!(entries.ends_with(r#"["1.2.3.4", "10.0.0.1""#), "{message}");
    }

    #[tokio::test]
    async fn rate_limiting_admits_a_request_with_an_unresolved_client_ip() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        // The policy blocks every client it is charged, and a request with no
        // resolved client IP is charged to none of them.
        controller.tally(breach(PolicyKind::Spam));
        assert!(!controller.check(&Some(CLIENT), &None).is_ok());
        assert!(controller.check(&None, &None).is_ok());
        // Only the request with no resolved client IP is counted.
        assert_eq!(controller.metrics.unresolved_client_requests.get(), 1);
    }

    /// A key that no version reads loads and changes nothing, so the node
    /// logs nothing about it. The keys that earlier versions read are such
    /// keys.
    #[tokio::test]
    async fn keys_that_the_node_does_not_read_log_no_warning() {
        let log = capture_plain(|| {
            let policy_config: PolicyConfig = serde_json::from_str(
                r#"{
                    "spam-policy-type": {"freq-threshold": {
                        "client-threshold": 1000,
                        "update-interval-secs": 1,
                        "sketch-capacity": 50000,
                        "sketch-probability": 0.999,
                        "sketch-tolerance": 0.2,
                        "unknown-key": 1
                    }},
                    "error-policy-type": {"freq-threshold": {"client-threshold": 50}},
                    "channel-capacity": 6000,
                    "unknown-key": 1
                }"#,
            )
            .unwrap();
            drop(TrafficController::init_for_test(policy_config));
        });
        let warnings = log
            .lines()
            .into_iter()
            .filter(|line| line.contains("WARN"))
            .collect::<Vec<_>>();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    fn gas_limited(dry_run: bool, allow: Vec<String>) -> TrafficController {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                rules: allow
                    .into_iter()
                    .map(|network| AccessRule {
                        action: AccessRuleAction::Allow,
                        network,
                    })
                    .collect(),
                ..Default::default()
            },
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 100,
            }),
            dry_run,
            ..Default::default()
        });
        controller.set_max_simulation_computation(100);
        controller
    }

    /// Under dry run the node serves a request that a deny rule, the default
    /// action deny or the blocklist would refuse, and reserves no simulation
    /// gas for it: nothing charges the client, as nothing charges it outside
    /// dry run, where the node refuses the request.
    #[tokio::test]
    async fn dry_run_reserves_no_simulation_gas_for_a_request_that_it_would_refuse() {
        #[derive(Clone, Copy, Debug)]
        enum Step {
            DenyRule,
            DefaultDeny,
            Blocklist,
        }
        for step in [Step::DenyRule, Step::DefaultDeny, Step::Blocklist] {
            let mut config = policy_config(true, PolicyKind::Spam);
            config.simulation_gas_limit = Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 100,
            });
            match step {
                Step::DenyRule => {
                    config.access_rules.rules = vec![AccessRule {
                        action: AccessRuleAction::Deny,
                        network: CLIENT.to_string(),
                    }]
                }
                Step::DefaultDeny => config.access_rules.default = DefaultAction::Deny,
                Step::Blocklist => {}
            }
            let controller = TrafficController::init_for_test(config);
            controller.set_max_simulation_computation(100);
            if matches!(step, Step::Blocklist) {
                controller.tally(breach(PolicyKind::Spam));
            }
            let served_instead_of_refused = controller
                .check(&Some(CLIENT), &None)
                .expect("dry run serves the client");
            for _ in 0..3 {
                assert!(
                    matches!(served_instead_of_refused.reserve_simulation_gas(), Ok(None)),
                    "{step:?}"
                );
            }
            assert_eq!(controller.metrics.simulation_gas_refusals.get(), 0);
            assert_eq!(
                controller.metrics.num_dry_run_simulation_gas_refusals.get(),
                0,
                "{step:?}"
            );
            assert_eq!(controller.metrics.simulation_gas_charged.get(), 0);

            // A client that no refusal step decides reserves gas, as a
            // positive control: the same limit holds its first reservation.
            if !matches!(step, Step::DefaultDeny) {
                let other = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
                let limited = controller.check(&Some(other), &None).unwrap();
                let held = limited.reserve_simulation_gas().unwrap();
                assert!(held.is_some(), "{step:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_simulation_is_refused_once_the_balance_is_used() {
        let controller = gas_limited(false, vec![]);
        let reservation = controller
            .reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited)
            .unwrap()
            .expect("the limit is on");
        reservation.settle(100_000, 1000);
        let refusal = controller
            .reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited)
            .expect_err("the balance is used");
        // 100 gas is missing. The balance refills by 1 gas per second, so a
        // stall between the two reservations shortens the wait by as many
        // seconds.
        let retry_after_secs = refusal.retry_after().as_secs();
        assert!((95..=100).contains(&retry_after_secs), "{retry_after_secs}");
        assert_eq!(
            refusal.to_string(),
            format!(
                "too many simulations, retry in {retry_after_secs}s, or earlier if your other \
                 simulations are still running"
            )
        );
    }

    #[tokio::test]
    async fn a_dropped_reservation_gives_all_of_it_back() {
        let controller = gas_limited(false, vec![]);
        drop(controller.reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited));
        assert!(
            controller
                .reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited)
                .is_ok()
        );
    }

    /// The policies charge nobody for a request whose client IP the node
    /// could not resolve, so the gas limit does not either, also while the
    /// balance of a resolved client is used up.
    #[tokio::test]
    async fn a_client_with_no_resolved_address_has_no_gas_limit() {
        for dry_run in [false, true] {
            let controller = gas_limited(dry_run, vec![]);
            let resolved = controller
                .check(&Some(CLIENT), &None)
                .expect("the traffic controller serves the client");
            let _held = resolved
                .reserve_simulation_gas()
                .unwrap()
                .expect("the limit is on");
            let unresolved = controller
                .check(&None, &None)
                .expect("the default action limit serves a client with no address");
            for _ in 0..3 {
                assert!(matches!(unresolved.reserve_simulation_gas(), Ok(None)));
            }
            // The resolved client is limited, as a positive control.
            assert!(matches!(resolved.reserve_simulation_gas(), Ok(Some(_))) == dry_run);
            let refusals = if dry_run {
                &controller.metrics.num_dry_run_simulation_gas_refusals
            } else {
                &controller.metrics.simulation_gas_refusals
            };
            assert_eq!(refusals.get(), 1);
        }
    }

    #[tokio::test]
    async fn an_allowed_client_has_no_gas_limit() {
        let controller = gas_limited(false, vec![CLIENT.to_string()]);
        let checked_client = controller
            .check(&Some(CLIENT), &None)
            .expect("an allow rule serves the client");
        assert!(checked_client.allowed);
        for _ in 0..3 {
            assert!(matches!(checked_client.reserve_simulation_gas(), Ok(None)));
        }
    }

    /// A client that no allow rule serves is limited through its checked
    /// client: it is refused while a reservation holds its whole balance.
    #[tokio::test]
    async fn a_checked_client_without_an_allow_rule_is_refused_over_its_balance() {
        let controller = gas_limited(false, vec![]);
        let checked_client = controller
            .check(&Some(CLIENT), &None)
            .expect("the traffic controller serves the client");
        assert!(!checked_client.allowed);
        let _held = checked_client
            .reserve_simulation_gas()
            .unwrap()
            .expect("the limit is on");
        assert!(
            checked_client.reserve_simulation_gas().is_err(),
            "the reservation holds the whole balance"
        );
    }

    /// The addresses of one IPv6 prefix of `ipv6-prefix-len` bits share one
    /// balance.
    #[tokio::test]
    async fn the_addresses_of_one_ipv6_prefix_share_a_balance() {
        let controller = gas_limited(false, vec![]);
        let address =
            |last: u16| IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, last));
        let _held = controller
            .reserve_simulation_gas(Some(address(1)), ClientAccess::Limited)
            .unwrap();
        assert!(
            controller
                .reserve_simulation_gas(Some(address(2)), ClientAccess::Limited)
                .is_err()
        );
        let other_prefix = IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 1, 3, 0, 0, 0, 1));
        assert!(
            controller
                .reserve_simulation_gas(Some(other_prefix), ClientAccess::Limited)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn dry_run_serves_a_simulation_over_the_gas_limit() {
        let controller = gas_limited(true, vec![]);
        let _held = controller.reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited);
        assert!(
            controller
                .reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited)
                .is_ok()
        );
        assert_eq!(
            controller.metrics.num_dry_run_simulation_gas_refusals.get(),
            1
        );
    }

    #[tokio::test]
    async fn a_request_with_a_rejected_simulation_gas_value_applies_nothing() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: freq_threshold(100),
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 100,
            }),
            dry_run: false,
            ..Default::default()
        });
        // `gas-per-sec` of 0 is rejected. The other values are valid, but the
        // controller must apply none of them.
        let result = controller.admin_reconfigure(TrafficControlReconfigParams {
            spam_threshold: Some(10),
            dry_run: Some(true),
            connection_blocklist_ttl_sec: Some(5),
            simulation_gas_per_sec: Some(0),
            simulation_burst_gas: Some(50),
            ..Default::default()
        });

        assert!(matches!(result, Err(IotaError::InvalidAdminRequest(_))));
        let state = controller.get_current_state();
        assert_eq!(state.spam_threshold, Some(100));
        assert_eq!(state.dry_run, Some(false));
        assert_eq!(
            state.connection_blocklist_ttl_sec,
            Some(default_blocklist_ttl_sec())
        );
        assert_eq!(state.simulation_gas_per_sec, Some(1));
        assert_eq!(state.simulation_burst_gas, Some(100));
    }

    #[tokio::test]
    async fn the_admin_api_changes_the_simulation_gas_limit() {
        let controller = TrafficController::init_for_test(PolicyConfig::default());
        assert!(matches!(
            controller.admin_reconfigure(TrafficControlReconfigParams {
                simulation_gas_per_sec: Some(10),
                ..Default::default()
            }),
            Err(IotaError::InvalidAdminRequest(_))
        ));
        let state = controller
            .admin_reconfigure(TrafficControlReconfigParams {
                simulation_gas_per_sec: Some(10),
                simulation_burst_gas: Some(20),
                ..Default::default()
            })
            .expect("both values turn the limit on");
        assert_eq!(state.simulation_gas_per_sec, Some(10));
        assert_eq!(state.simulation_burst_gas, Some(20));
    }

    /// A `burst-gas` below the computation limit of one transaction is
    /// refused, when the limit is turned on and when it is on; a refused
    /// request applies none of its values. A `burst-gas` equal to the limit
    /// is valid.
    #[tokio::test]
    async fn the_admin_api_refuses_a_burst_below_the_computation_limit() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: freq_threshold(100),
            dry_run: false,
            ..Default::default()
        });
        controller.set_max_simulation_computation(100);
        let burst_gas_of = |request| {
            let result = controller.admin_reconfigure(request);
            let state = controller.get_current_state();
            (result, state.spam_threshold, state.simulation_burst_gas)
        };

        let refused = burst_gas_of(TrafficControlReconfigParams {
            spam_threshold: Some(10),
            simulation_gas_per_sec: Some(1),
            simulation_burst_gas: Some(99),
            ..Default::default()
        });
        assert!(
            matches!(&refused.0, Err(IotaError::InvalidAdminRequest(message))
                if message.contains("at least the computation limit of one transaction")),
            "{:?}",
            refused.0
        );
        assert_eq!((refused.1, refused.2), (Some(100), None));

        let accepted = burst_gas_of(TrafficControlReconfigParams {
            simulation_gas_per_sec: Some(1),
            simulation_burst_gas: Some(100),
            ..Default::default()
        });
        assert!(accepted.0.is_ok(), "{:?}", accepted.0);
        assert_eq!(accepted.2, Some(100));

        let refused = burst_gas_of(TrafficControlReconfigParams {
            spam_threshold: Some(10),
            simulation_burst_gas: Some(99),
            ..Default::default()
        });
        assert!(
            matches!(refused.0, Err(IotaError::InvalidAdminRequest(_))),
            "{:?}",
            refused.0
        );
        assert_eq!((refused.1, refused.2), (Some(100), Some(100)));
    }

    /// A controller with a simulation gas limit of 1 gas per second and
    /// `burst_gas`, whose computation limit of one transaction is not set.
    fn gas_limited_with_burst_gas(burst_gas: u64) -> TrafficController {
        TrafficController::init_for_test(PolicyConfig {
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas,
            }),
            dry_run: false,
            ..Default::default()
        })
    }

    /// The error lines in `log` that name both values.
    fn burst_gas_errors(log: &CapturedLog, burst_gas: u64, computation_limit: u64) -> usize {
        log.lines()
            .iter()
            .filter(|line| line.contains("ERROR") && line.contains("burst-gas"))
            .inspect(|line| {
                assert!(line.contains(&format!("({burst_gas})")), "{line}");
                assert!(line.contains(&format!("({computation_limit})")), "{line}");
            })
            .count()
    }

    /// The node sets the computation limit of one transaction at start and
    /// at each epoch change. A limit above `burst-gas` becomes the
    /// `burst-gas` in force: the status and the gauge show it, a full
    /// balance passes, and a simulation that costs the whole limit is
    /// charged all of it. The error is logged once, not once per request.
    #[tokio::test]
    async fn a_computation_limit_above_burst_gas_becomes_the_burst_gas_in_force() {
        let controller = gas_limited_with_burst_gas(150);
        let log = capture_plain(|| {
            controller.set_max_simulation_computation(500);
            for _ in 0..3 {
                drop(controller.reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited));
            }
        });
        assert_eq!(burst_gas_errors(&log, 150, 500), 1, "{:?}", log.lines());
        assert_eq!(
            controller.get_current_state().simulation_burst_gas,
            Some(500)
        );
        assert_eq!(controller.metrics.simulation_burst_gas.get(), 500);

        let reservation = controller
            .reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited)
            .expect("a full balance passes")
            .expect("the limit is on");
        // The whole limit, 500 gas units at a price of 1000.
        reservation.settle(500_000, 1000);
        let refusal = controller
            .reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited)
            .expect_err("the simulation was charged all of the limit");
        // 500 gas is missing at 1 gas per second, less a stall of up to 5 s.
        let retry_after_secs = refusal.retry_after().as_secs();
        assert!(
            (495..=500).contains(&retry_after_secs),
            "{retry_after_secs}"
        );
    }

    #[tokio::test]
    async fn a_computation_limit_equal_to_burst_gas_logs_no_error() {
        let controller = gas_limited_with_burst_gas(150);
        let log = capture_plain(|| controller.set_max_simulation_computation(150));
        assert_eq!(burst_gas_errors(&log, 150, 150), 0, "{:?}", log.lines());
        assert_eq!(
            controller.get_current_state().simulation_burst_gas,
            Some(150)
        );
    }

    /// After an epoch change lowers the limit below `burst-gas` again, the
    /// configured `burst-gas` applies again, and no error is logged.
    #[tokio::test]
    async fn a_computation_limit_lowered_below_burst_gas_again_restores_the_burst_gas() {
        let controller = gas_limited_with_burst_gas(150);
        controller.set_max_simulation_computation(500);
        let log = capture_plain(|| controller.set_max_simulation_computation(100));
        assert_eq!(burst_gas_errors(&log, 150, 100), 0, "{:?}", log.lines());
        assert_eq!(
            controller.get_current_state().simulation_burst_gas,
            Some(150)
        );
        assert_eq!(controller.metrics.simulation_burst_gas.get(), 150);
    }

    fn denying_by_default() -> TrafficController {
        TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                rules: vec![AccessRule {
                    action: AccessRuleAction::Allow,
                    network: CLIENT.to_string(),
                }],
                default: DefaultAction::Deny,
            },
            dry_run: false,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn a_block_does_not_refuse_an_allowed_client() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        controller.tally(breach(PolicyKind::Spam));
        assert_eq!(
            controller.check(&Some(CLIENT), &None).unwrap_err(),
            ClientRefused
        );

        // A block the client got before its rule was added does not refuse it.
        controller
            .add_access_rule(AccessRuleAction::Allow, &CLIENT.to_string())
            .unwrap();
        assert!(controller.check(&Some(CLIENT), &None).unwrap().allowed);
    }

    #[tokio::test]
    async fn the_admin_api_turns_dry_run_on_for_the_default_deny() {
        let controller = denying_by_default();
        let stranger = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        assert!(!controller.check(&Some(stranger), &None).is_ok());

        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                error_threshold: None,
                spam_threshold: None,
                dry_run: Some(true),
                connection_blocklist_ttl_sec: None,
                proxy_blocklist_ttl_sec: None,
                ..Default::default()
            })
            .expect("the request changes only the dry-run flag");
        assert!(controller.check(&Some(stranger), &None).is_ok());
    }

    #[tokio::test]
    async fn an_access_rule_added_at_runtime_applies_to_the_next_check() {
        let controller = denying_by_default();
        let stranger = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        assert!(
            controller
                .add_access_rule(AccessRuleAction::Allow, "10.0.0.0/24")
                .unwrap()
        );
        assert!(controller.check(&Some(stranger), &None).unwrap().allowed);
        assert!(
            controller
                .remove_access_rule(AccessRuleAction::Allow, "::ffff:10.0.0.0/120")
                .unwrap()
        );
        assert_eq!(
            controller.check(&Some(stranger), &None).unwrap_err(),
            ClientRefused
        );
    }

    /// A rule with host bits set is rejected, to add and to remove, and the
    /// rejected request changes no rule.
    #[tokio::test]
    async fn the_admin_api_rejects_an_access_rule_with_host_bits() {
        let controller = denying_by_default();
        let stranger = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        let error = controller
            .add_access_rule(AccessRuleAction::Allow, "10.0.0.5/24")
            .unwrap_err();
        assert!(matches!(error, IotaError::InvalidAdminRequest(_)));
        assert_eq!(
            error.to_string(),
            "Invalid admin request: \"10.0.0.5/24\": 10.0.0.5/24 has host bits set: write \
             10.0.0.0/24 for the network, or 10.0.0.5 for the address"
        );
        assert_eq!(
            controller.check(&Some(stranger), &None).unwrap_err(),
            ClientRefused
        );

        controller
            .add_access_rule(AccessRuleAction::Allow, "10.0.0.0/24")
            .unwrap();
        let error = controller
            .remove_access_rule(AccessRuleAction::Allow, "10.0.0.7/24")
            .unwrap_err();
        assert!(matches!(error, IotaError::InvalidAdminRequest(_)));
        assert_eq!(
            error.to_string(),
            "Invalid admin request: \"10.0.0.7/24\": 10.0.0.7/24 has host bits set: write \
             10.0.0.0/24 for the network, or 10.0.0.7 for the address"
        );
        assert!(controller.check(&Some(stranger), &None).unwrap().allowed);
    }

    /// A rule with a leading zero in an IPv4 part is rejected, to add and to
    /// remove, and the rejected request changes no rule.
    #[tokio::test]
    async fn the_admin_api_rejects_an_access_rule_with_a_leading_zero() {
        let controller = denying_by_default();
        let stranger = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        controller
            .add_access_rule(AccessRuleAction::Allow, "10.0.0.0/8")
            .unwrap();
        for rule in ["010.0.0.0/8", "010.0.0.1"] {
            let expected = format!(
                "Invalid admin request: \"{rule}\": {rule} has a leading zero in an IPv4 \
                 part, which some tools read as octal: write the part with no leading zero"
            );
            for error in [
                controller
                    .add_access_rule(AccessRuleAction::Deny, rule)
                    .unwrap_err(),
                controller
                    .remove_access_rule(AccessRuleAction::Allow, rule)
                    .unwrap_err(),
            ] {
                assert!(matches!(error, IotaError::InvalidAdminRequest(_)));
                assert_eq!(error.to_string(), expected);
            }
        }
        assert!(controller.check(&Some(stranger), &None).unwrap().allowed);
    }

    #[tokio::test]
    async fn the_admin_api_rejects_an_invalid_access_rule() {
        let controller = denying_by_default();
        assert!(matches!(
            controller.add_access_rule(AccessRuleAction::Deny, "10.0.0.0/40"),
            Err(IotaError::InvalidAdminRequest(_))
        ));
    }

    /// The same network cannot be both allowed and denied, however the request
    /// writes it, and a rejected request changes no rule.
    #[tokio::test]
    async fn the_admin_api_rejects_the_same_network_with_the_other_action() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                rules: vec![
                    AccessRule {
                        action: AccessRuleAction::Allow,
                        network: "10.0.0.0/24".to_string(),
                    },
                    AccessRule {
                        action: AccessRuleAction::Deny,
                        network: "192.0.2.7".to_string(),
                    },
                ],
                ..Default::default()
            },
            dry_run: false,
            ..Default::default()
        });
        for (action, network, message) in [
            (
                AccessRuleAction::Deny,
                "10.0.0.0/24",
                "Cannot add deny 10.0.0.0/24: the rules hold allow 10.0.0.0/24. Remove it first.",
            ),
            (
                AccessRuleAction::Deny,
                "::ffff:10.0.0.0/120",
                "Cannot add deny 10.0.0.0/24: the rules hold allow 10.0.0.0/24. Remove it first.",
            ),
            (
                AccessRuleAction::Allow,
                "192.0.2.7/32",
                "Cannot add allow 192.0.2.7/32: the rules hold deny 192.0.2.7/32. Remove it \
                 first.",
            ),
            (
                AccessRuleAction::Allow,
                "::ffff:192.0.2.7",
                "Cannot add allow 192.0.2.7/32: the rules hold deny 192.0.2.7/32. Remove it \
                 first.",
            ),
        ] {
            assert_eq!(
                controller.add_access_rule(action, network),
                Err(IotaError::InvalidAdminRequest(message.to_string())),
                "{action} {network}"
            );
        }
        assert!(controller.check(&Some(CLIENT), &None).unwrap().allowed);
        assert_eq!(
            controller
                .check(&Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))), &None)
                .unwrap_err(),
            ClientRefused
        );

        // A network inside a network with the other action is not the same
        // network.
        assert!(
            controller
                .add_access_rule(AccessRuleAction::Deny, "10.0.0.7")
                .unwrap()
        );
    }

    /// The tally of one request with the spam and the error weight of a
    /// request that breaches the policy of `kind`.
    fn tally_breaching(checked_client: &CheckedClient, kind: PolicyKind) {
        let error_info =
            matches!(kind, PolicyKind::Error).then(|| (Weight::one(), "error".to_string()));
        checked_client.tally(Weight::one(), error_info);
    }

    #[tokio::test]
    async fn a_client_that_an_allow_rule_serves_is_not_tallied() {
        for kind in [PolicyKind::Spam, PolicyKind::Error] {
            let controller = TrafficController::init_for_test(PolicyConfig {
                access_rules: AccessRules {
                    rules: vec![AccessRule {
                        action: AccessRuleAction::Allow,
                        network: CLIENT.to_string(),
                    }],
                    ..Default::default()
                },
                ..policy_config(false, kind)
            });
            let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
            assert!(checked_client.allowed);

            // The decision of the check holds for its tallies, also after the
            // rule is gone.
            controller
                .remove_access_rule(AccessRuleAction::Allow, &CLIENT.to_string())
                .unwrap();
            for _ in 0..3 {
                tally_breaching(&checked_client, kind);
            }
            assert_eq!(controller.metrics.tallies.get(), 0);
            assert!(!controller.check(&Some(CLIENT), &None).unwrap().allowed);
        }
    }

    #[tokio::test]
    async fn a_client_that_no_allow_rule_serves_is_tallied() {
        for kind in [PolicyKind::Spam, PolicyKind::Error] {
            let controller = TrafficController::init_for_test(policy_config(false, kind));
            let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
            assert!(!checked_client.allowed);

            tally_breaching(&checked_client, kind);
            assert_eq!(controller.metrics.tallies.get(), 1);
            assert_eq!(
                controller.check(&Some(CLIENT), &None).unwrap_err(),
                ClientRefused
            );
            // The tally charged the client of the check and no other.
            assert!(
                controller
                    .check(&Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))), &None)
                    .is_ok()
            );
        }
    }

    #[tokio::test]
    async fn a_refused_client_gets_a_checked_client_only_under_dry_run() {
        for dry_run in [false, true] {
            let controller = TrafficController::init_for_test(PolicyConfig {
                access_rules: AccessRules {
                    rules: vec![AccessRule {
                        action: AccessRuleAction::Deny,
                        network: CLIENT.to_string(),
                    }],
                    ..Default::default()
                },
                ..policy_config(dry_run, PolicyKind::Spam)
            });
            let checked_client = controller.check(&Some(CLIENT), &None);
            if dry_run {
                let checked_client = checked_client.expect("dry run serves a denied client");
                assert!(checked_client.allowed);
                tally_breaching(&checked_client, PolicyKind::Spam);
                assert_eq!(controller.metrics.tallies.get(), 0);
                assert_eq!(controller.metrics.connection_ip_blocklist_len.get(), 0);
            } else {
                assert_eq!(checked_client.unwrap_err(), ClientRefused);
            }
        }
    }

    #[tokio::test]
    async fn a_checked_client_keeps_the_decision_of_its_check() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
        assert!(!checked_client.allowed);

        // A rule added after the check does not spare the tally.
        controller
            .add_access_rule(AccessRuleAction::Allow, &CLIENT.to_string())
            .unwrap();
        tally_breaching(&checked_client, PolicyKind::Spam);
        assert_eq!(controller.metrics.tallies.get(), 1);
        controller
            .remove_access_rule(AccessRuleAction::Allow, &CLIENT.to_string())
            .unwrap();
        assert_eq!(
            controller.check(&Some(CLIENT), &None).unwrap_err(),
            ClientRefused
        );
    }
}
