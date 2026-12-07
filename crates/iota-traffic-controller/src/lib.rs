// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Protocol level traffic control. Tallies are charged to the spam and error
//! policies inline, so a breaching client is blocked before
//! [`CheckedClient::tally`] returns.

mod block_log;
mod client_access;
#[cfg(any(test, feature = "test-utils"))]
pub mod log_capture;
pub mod metrics;
pub mod policies;
pub mod sim;
mod simulation_gas;

use std::{
    fmt::Debug,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    str,
    sync::Arc,
    time::Instant,
};

use iota_common::fatal;
use iota_types::{
    error::IotaError,
    traffic_control::{
        AccessRule, AccessRuleAction, AccessRuleAdded, AccessRules, BlockReason, BlockedClients,
        ClientGasBalance, DEFAULT_DENY_WARNING, DefaultAction, PolicyConfig, PolicyType,
        SimulationGasBalances, SimulationGasLimitStatus, TrafficControlChange,
        TrafficControlReconfigParams, TrafficControlStatus, Weight,
    },
};
use ipnet::IpNet;
use prometheus_filtered::IntGauge;
use tracing::{error, warn};

use self::{
    block_log::client_name,
    client_access::{
        ClientAccessManager, ForwarderEntry, client_prefix, ipv6_prefix_len_of, parse_access_rule,
        parse_forwarders,
    },
    metrics::TrafficControllerMetrics,
    simulation_gas::SimulationGasLimiter,
};
use crate::policies::{
    CountLimit, CountLimitSettings, MAX_CLIENT_THRESHOLD, TrafficControlPolicy, TrafficTally,
};
pub use crate::{
    client_access::ClientResolution,
    simulation_gas::{SimulationGasRefusal, SimulationGasReservation},
};

fn count_rules(rules: &AccessRules, action: AccessRuleAction) -> usize {
    rules
        .rules
        .iter()
        .filter(|rule| rule.action == action)
        .count()
}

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
    /// Whether an allow rule served the client at its check.
    allowed: bool,
}

impl CheckedClient {
    /// The IP address that the check matched and that the tallies charge, or
    /// `None` when the node could not resolve one.
    pub fn ip(&self) -> Option<IpAddr> {
        self.ip
    }

    /// Charges one request of the client against the spam policy with
    /// `spam_weight`, and against the error policy with the weight and the
    /// type of its error, if it failed. Does nothing when the check charges
    /// nothing for the client (an allow rule serves it, or dry run serves a
    /// request that the node would refuse), so that no policy counts or blocks
    /// the client.
    pub fn tally(&self, spam_weight: Weight, error_info: Option<(Weight, String)>) {
        self.tally_with_response_counts(spam_weight, error_info, 0, 0);
    }

    /// As [`Self::tally`], and charges `response_items` and
    /// `rendered_fields` against the count limits of the spam policy. A
    /// response that carries many items or renders many fields reports them
    /// here.
    pub fn tally_with_response_counts(
        &self,
        spam_weight: Weight,
        error_info: Option<(Weight, String)>,
        response_items: u32,
        rendered_fields: u32,
    ) {
        self.tally_counts(
            spam_weight,
            error_info,
            response_items,
            rendered_fields,
            true,
        );
    }

    /// Charges `response_items` and `rendered_fields` against the count
    /// limits of the spam policy only. It charges no request limit, so a caller
    /// that tallied the request already does not charge it twice. Like any
    /// tally, `spam-sample-rate` samples it. Call it once for each item, so
    /// that the sampling is per item.
    pub fn tally_response_counts_only(&self, response_items: u32, rendered_fields: u32) {
        self.tally_counts(Weight::one(), None, response_items, rendered_fields, false);
    }

    fn tally_counts(
        &self,
        spam_weight: Weight,
        error_info: Option<(Weight, String)>,
        response_items: u32,
        rendered_fields: u32,
        is_request: bool,
    ) {
        if self.allowed {
            return;
        }
        self.traffic_controller.tally(TrafficTally {
            direct: self.ip,
            through_fullnode: None,
            error_info,
            spam_weight,
            response_items,
            rendered_fields,
            is_request,
        });
    }

    /// Reserves gas for one simulation of the client. Returns `None` when there is
    /// nothing to reserve: simulations have no gas limit, an allow rule served the
    /// client at its check, dry run served a request that the node would refuse,
    /// or the node could not resolve the address of the client, as the policies
    /// charge nobody for such a request. In dry run a client over the limit is
    /// served, and counted.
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
    /// or a rule after a rule that holds all of its addresses, if a forwarder is
    /// a network of prefix length 0 or has host bits set, if two forwarders
    /// share an address, if the header name of a forwarder is not a valid HTTP
    /// header name, ends in `-bin`, or is `forwarded`, if `access-rules.max-hops`
    /// is 0, if a blocklist TTL exceeds the maximum, if `ipv6-prefix-len` is
    /// out of range, if a `freq-threshold` policy has a `burst-secs` of 0, if
    /// the error policy sets `response-items-threshold` or
    /// `rendered-fields-threshold`, or if a value of `simulation-gas-limit` is 0.
    pub fn init(policy_config: PolicyConfig, metrics: Arc<TrafficControllerMetrics>) -> Self {
        if let PolicyType::FreqThreshold(error) = &policy_config.error_policy_type {
            if error.response_items_threshold.is_some() || error.rendered_fields_threshold.is_some()
            {
                fatal!(
                    "error-policy-type takes no response-items-threshold or \
                     rendered-fields-threshold; only spam-policy-type limits them"
                );
            }
        }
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
        let [
            (response_items_threshold, response_items_enabled),
            (rendered_fields_threshold, rendered_fields_enabled),
        ] = self.count_limits();
        TrafficControlReconfigParams {
            error_threshold: self.policies.error.client_threshold(),
            spam_threshold: self.policies.spam.client_threshold(),
            dry_run: Some(self.client_access.dry_run()),
            connection_blocklist_ttl_sec: Some(connection_blocklist_ttl_sec),
            proxy_blocklist_ttl_sec: Some(proxy_blocklist_ttl_sec),
            simulation_gas_per_sec: simulation_gas.as_ref().map(|limit| limit.gas_per_sec),
            simulation_burst_gas: simulation_gas.map(|limit| limit.burst_gas),
            default_action: Some(self.client_access.access_rules().default),
            response_items_threshold,
            response_items_enabled,
            rendered_fields_threshold,
            rendered_fields_enabled,
        }
    }

    /// The threshold of each count limit of the spam policy, and whether the
    /// limit is on, in the order of [`CountLimit::ALL`]. Whether it is on is
    /// `None` for a spam policy that has no count limits.
    fn count_limits(&self) -> [(Option<u64>, Option<bool>); 2] {
        CountLimit::ALL.map(|limit| {
            let settings = self.policies.spam.count_limit_settings(limit);
            (
                settings.and_then(|settings| settings.threshold),
                settings.map(|settings| settings.enabled),
            )
        })
    }

    /// The settings in force, with the number of rules and of blocked
    /// clients. The simulation `burst-gas` is the one in force: the
    /// computation limit of one transaction when the configured value is
    /// lower.
    pub fn status(&self) -> TrafficControlStatus {
        let (connection_blocklist_ttl_sec, proxy_blocklist_ttl_sec) =
            self.client_access.blocklist_ttls_sec();
        let rules = self.client_access.access_rules();
        let [
            (response_items_threshold, response_items_enabled),
            (rendered_fields_threshold, rendered_fields_enabled),
        ] = self.count_limits();
        TrafficControlStatus {
            error_threshold: self.policies.error.client_threshold(),
            spam_threshold: self.policies.spam.client_threshold(),
            dry_run: self.client_access.dry_run(),
            connection_blocklist_ttl_sec,
            proxy_blocklist_ttl_sec,
            default_action: rules.default,
            allow_rules: count_rules(&rules, AccessRuleAction::Allow),
            deny_rules: count_rules(&rules, AccessRuleAction::Deny),
            blocked_clients: self.client_access.blocked_len(),
            simulation_gas_limit: self.simulation_gas.settings_in_force().map(|limit| {
                SimulationGasLimitStatus {
                    gas_per_sec: limit.gas_per_sec,
                    burst_gas: limit.burst_gas,
                }
            }),
            response_items_threshold,
            response_items_enabled,
            rendered_fields_threshold,
            rendered_fields_enabled,
        }
    }

    /// The settings in force in the shape of `policy-config`: the config the
    /// node started with, with every change the admin API made since. The
    /// simulation `burst-gas` is the configured one, also when the node raises
    /// it to the computation limit of one transaction. A count limit that is
    /// off has no threshold, also when the node started with one.
    pub fn runtime_policy_config(&self) -> PolicyConfig {
        let mut config = PolicyConfig::clone(&self.policy_config);
        let (connection_blocklist_ttl_sec, proxy_blocklist_ttl_sec) =
            self.client_access.blocklist_ttls_sec();
        config.dry_run = self.client_access.dry_run();
        config.connection_blocklist_ttl_sec = connection_blocklist_ttl_sec;
        config.proxy_blocklist_ttl_sec = proxy_blocklist_ttl_sec;
        for (policy_type, policy) in [
            (&mut config.spam_policy_type, &self.policies.spam),
            (&mut config.error_policy_type, &self.policies.error),
        ] {
            match (policy_type, policy.client_threshold()) {
                (PolicyType::FreqThreshold(freq), Some(threshold)) => {
                    freq.client_threshold = threshold;
                    freq.response_items_threshold =
                        threshold_in_force(policy.count_limit_settings(CountLimit::ResponseItems));
                    freq.rendered_fields_threshold =
                        threshold_in_force(policy.count_limit_settings(CountLimit::RenderedFields));
                }
                (PolicyType::TestNConnIP(count), Some(threshold)) => *count = threshold,
                _ => {}
            }
        }
        config.access_rules = self.client_access.access_rules();
        config.simulation_gas_limit = self.simulation_gas.settings();
        config
    }

    /// The client of a request that arrived from `peer` with `headers`. When
    /// a listed forwarder sent the request, the node follows the header of each
    /// listed forwarder of the chain, and the client is the first address that
    /// is no listed forwarder, as [`ClientResolution::status`] reports. When the walk cannot go
    /// further, the client is the listed forwarder that it reached, so a forwarder that
    /// sends no usable header is the client of its own requests. Otherwise
    /// the client is `peer`, and the node ignores every header. Counts and logs
    /// a forwarder request with no usable header. Do not handle a request that
    /// [`ClientIpStatus::should_refuse_request`] refuses, and do not check it.
    /// Check any other request with [`Self::check_resolved_client`].
    pub fn resolve_client(
        &self,
        peer: Option<IpAddr>,
        headers: &http::HeaderMap,
    ) -> ClientResolution {
        self.client_access.resolve_client(peer, headers)
    }

    /// Whether to serve a request whose client [`Self::resolve_client`]
    /// resolved, with dry run considered. Returns the client to tally the
    /// request through, or [`ClientRefused`]. A deny rule that decides for a
    /// forwarder of the chain refuses all its requests. An allow rule that
    /// decides for a forwarder, and a block that a policy gave its key, do not.
    /// Otherwise the rules, the blocklist and the default action decide for the
    /// client of the request, as [`Self::check`] decides for a client, also
    /// when the client is a listed forwarder. A request that
    /// [`ClientIpStatus::should_refuse_request`] refuses is refused here too.
    pub fn check_resolved_client(
        &self,
        resolution: &ClientResolution,
    ) -> Result<CheckedClient, ClientRefused> {
        if resolution.status().should_refuse_request() {
            return Err(ClientRefused);
        }
        let access = self.client_access.check_resolved(&resolution.client);
        self.checked_client(resolution.ip(), access)
    }

    /// The access rules in force, each in its canonical form.
    pub fn access_rules(&self) -> AccessRules {
        self.client_access.access_rules()
    }

    /// The clients the node refuses until their blocks expire, at most `limit`
    /// of them.
    pub fn blocklist(&self, limit: usize) -> BlockedClients {
        self.client_access.blocklist(limit)
    }

    /// Drops the blocks of `client`, as a direct client and as one that
    /// reached this node through a fullnode, and returns whether it had one in
    /// force, with a note when a deny rule still refuses the client, or the
    /// address or the prefix as written. `client`
    /// is an IP address, or an IPv6 prefix as the blocklist names it. Also drops what the spam and
    /// error policies counted for the client, and its simulation gas balance, also when it had
    /// no block, so that its next request does not block it again at once. Logs the
    /// unblock line, also when the node holds no block for the client.
    ///
    /// # Errors
    ///
    /// `InvalidAdminRequest` when `client` is neither an IP address nor an
    /// IPv6 prefix as the blocklist names it.
    pub fn unblock_client(&self, client: &str) -> Result<TrafficControlChange<bool>, IotaError> {
        let target = self.parse_client_network(client)?;
        let client = client_prefix(target.addr(), self.policy_config.ipv6_prefix_len);
        self.policies.spam.forget(client);
        self.policies.error.forget(client);
        self.simulation_gas.forget(client);
        Ok(self.client_access.unblock(target))
    }

    /// The name of the access rule `rule` as the node holds it: its canonical
    /// form, such as `198.51.100.0/24` for `::ffff:198.51.100.0/120`.
    ///
    /// # Errors
    ///
    /// [`IotaError::InvalidAdminRequest`] if `rule` is neither an IP address
    /// nor a CIDR network, or if it has host bits set.
    pub fn access_rule_name(&self, rule: &str) -> Result<String, IotaError> {
        parse_access_rule(rule)
            .map(|network| network.to_string())
            .map_err(|err| IotaError::InvalidAdminRequest(format!("{rule:?}: {err}")))
    }

    /// The name that the blocklist gives `client`, an IP address or an IPv6
    /// prefix as the blocklist names it. An IPv6 address is named by its
    /// `ipv6-prefix-len` prefix, such as `2001:db8:1:2::/64`, and an
    /// IPv4-mapped address by its IPv4 address.
    ///
    /// # Errors
    ///
    /// `InvalidAdminRequest` when `client` is neither an IP address nor an
    /// IPv6 prefix as the blocklist names it.
    pub fn blocklist_name_of_client(&self, client: &str) -> Result<String, IotaError> {
        let client = self.parse_client(client)?;
        Ok(client_name(client, self.policy_config.ipv6_prefix_len))
    }

    /// The `top` clients with the lowest simulation gas balances, lowest
    /// first. A client with a full balance is not listed.
    pub fn simulation_gas_balances(&self, top: usize) -> SimulationGasBalances {
        let (balances, omitted) = self.simulation_gas.lowest_balances(top, Instant::now());
        let ipv6_prefix_len = self.policy_config.ipv6_prefix_len;
        SimulationGasBalances {
            balances: balances
                .into_iter()
                .map(|(client, gas)| ClientGasBalance {
                    client: client_name(client, ipv6_prefix_len),
                    gas,
                })
                .collect(),
            omitted,
        }
    }

    /// The blocklist key of `client`: an IP address, or an IPv6 prefix with
    /// its length as the blocklist names it, such as `2001:db8:1:2::/64`. An
    /// IPv4-mapped address is its IPv4 address.
    fn parse_client(&self, client: &str) -> Result<IpAddr, IotaError> {
        let network = self.parse_client_network(client)?;
        Ok(client_prefix(
            network.addr(),
            self.policy_config.ipv6_prefix_len,
        ))
    }

    /// What `client` names, as [`Self::parse_client`] takes it: an IP address
    /// as a network of one address, or an IPv6 prefix. An IPv4-mapped address
    /// is its IPv4 address.
    fn parse_client_network(&self, client: &str) -> Result<IpNet, IotaError> {
        let ipv6_prefix_len = self.policy_config.ipv6_prefix_len;
        let invalid = || {
            if client.parse::<IpNet>().is_ok() {
                return IotaError::InvalidAdminRequest(format!(
                    "{client:?} is a network. An unblock takes one IP address, or one IPv6 \
                     prefix of {ipv6_prefix_len} bits as the blocklist names it. To refuse a \
                     network, add a deny rule, or block the network in the host firewall"
                ));
            }
            IotaError::InvalidAdminRequest(format!(
                "{client:?} is not an IP address, nor an IPv6 prefix as the blocklist names it"
            ))
        };
        let (address, prefix_len) = match client.split_once('/') {
            None => (client.parse::<IpAddr>().map_err(|_| invalid())?, None),
            Some((address, prefix_len)) => {
                let address = address.parse::<Ipv6Addr>().map_err(|_| invalid())?;
                let prefix_len = prefix_len.parse::<u8>().map_err(|_| invalid())?;
                if prefix_len != ipv6_prefix_len_of(address, ipv6_prefix_len) {
                    return Err(invalid());
                }
                (
                    IpAddr::V6(address),
                    Some(prefix_len).filter(|len| *len < 128),
                )
            }
        };
        let network = match prefix_len {
            Some(prefix_len) => IpNet::new(address, prefix_len)
                .expect("the prefix length is below 128")
                .trunc(),
            None => IpNet::from(address.to_canonical()),
        };
        Ok(network)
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
    /// address or a CIDR network, and returns where the node put it, with
    /// notes for the operator: on allow rules that a new deny rule holds, on
    /// listed forwarders that it stops, and on an IPv6 allow rule longer than
    /// the prefix that the policies count, with no allow rule for the whole
    /// prefix.
    /// The next check applies it. The node puts the rule before the first rule
    /// that holds `network`, or at the end. The rule lasts until
    /// the node restarts. Drops the direct block of each client that an allow
    /// rule then decides for as a whole. Logs the unblock line only for a
    /// block in force whose block line was logged.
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
    ) -> Result<TrafficControlChange<AccessRuleAdded>, IotaError> {
        let parsed = parse_access_rule(network).map_err(|err| invalid_access_rule(network, err))?;
        self.client_access
            .add_rule(action, parsed)
            .map_err(IotaError::InvalidAdminRequest)
    }

    /// Removes the access rule `action` `network`, and returns whether the
    /// rules held it, with notes when no allow rule is left under the default
    /// action `deny`, and when a deny rule then stops a listed forwarder. The
    /// network is compared in its canonical form, so
    /// `::ffff:198.51.100.0/120` removes `198.51.100.0/24`. Drops the direct
    /// block of each client that an allow rule then decides for as a whole.
    /// Logs the unblock line only for a block in force whose block line was
    /// logged.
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
    ) -> Result<TrafficControlChange<bool>, IotaError> {
        let parsed = parse_access_rule(network).map_err(|err| invalid_access_rule(network, err))?;
        Ok(self.client_access.remove_rule(action, parsed))
    }

    /// Applies an operator initiated policy change. Changing a threshold, or
    /// turning a count limit on, discards the accumulated rate limiter state of
    /// every tracked client.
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
            default_action,
            response_items_threshold,
            response_items_enabled,
            rendered_fields_threshold,
            rendered_fields_enabled,
        } = params;
        let count_limit_changes = [
            (
                CountLimit::ResponseItems,
                response_items_threshold,
                response_items_enabled,
            ),
            (
                CountLimit::RenderedFields,
                rendered_fields_threshold,
                rendered_fields_enabled,
            ),
        ];
        let updates = [
            (
                error_threshold,
                &self.policies.error,
                &self.metrics.error_client_threshold,
                "error",
            ),
            (
                spam_threshold,
                &self.policies.spam,
                &self.metrics.spam_client_threshold,
                "spam",
            ),
        ];
        // Validate the whole request first, so a rejected one applies nothing.
        for (threshold, policy, _, name) in updates {
            if let Some(threshold) = threshold {
                validate_threshold(name, policy, threshold)?;
            }
        }
        self.client_access
            .validate_reconfigure(connection_blocklist_ttl_sec, proxy_blocklist_ttl_sec)
            .map_err(IotaError::InvalidAdminRequest)?;
        self.simulation_gas
            .validate_reconfigure(simulation_gas_per_sec, simulation_burst_gas)
            .map_err(IotaError::InvalidAdminRequest)?;
        for (limit, threshold, enabled) in count_limit_changes {
            validate_count_limit_change(&self.policies.spam, limit, threshold, enabled)?;
        }
        // Dry run goes on before the other changes and off after them, so that a
        // request checked meanwhile never meets a mix of the old and the new
        // settings that refuses more than both.
        let turns_dry_run_on = dry_run.filter(|dry_run| *dry_run);
        let turns_dry_run_off = dry_run.filter(|dry_run| !*dry_run);
        self.client_access.reconfigure(turns_dry_run_on, None, None);
        for (threshold, policy, gauge, _) in updates {
            if let Some(threshold) = threshold {
                policy.set_client_threshold(threshold);
                gauge.set(threshold as i64);
            }
        }
        self.simulation_gas
            .reconfigure(simulation_gas_per_sec, simulation_burst_gas);
        for (limit, threshold, enabled) in count_limit_changes {
            if threshold.is_some() || enabled.is_some() {
                self.policies
                    .spam
                    .set_count_limit(limit, threshold, enabled);
                set_count_limit_gauge(&self.metrics, &self.policies.spam, limit);
            }
        }
        if let Some(default_action) = default_action {
            let changed = self.client_access.set_default_action(default_action);
            if changed && default_action == DefaultAction::Deny {
                warn!("The admin API set the default action deny. {DEFAULT_DENY_WARNING}");
            }
        }
        self.client_access.reconfigure(
            turns_dry_run_off,
            connection_blocklist_ttl_sec,
            proxy_blocklist_ttl_sec,
        );

        Ok(self.get_current_state())
    }

    /// Charges the tally against the spam and error policies, and has the
    /// client access manager refuse each client that breaches one, before
    /// returning. An IPv6 client is charged for the first `ipv6-prefix-len`
    /// bits of its address. It counts a client that the check decided as
    /// allowed (an allow rule, or dry run) too, but no client is refused whose
    /// own address, or whose whole key, an allow rule decides for. Tally
    /// through [`CheckedClient::tally`], which skips such a client.
    pub(crate) fn tally(&self, mut tally: TrafficTally) {
        let policies = &self.policies;
        let ipv6_prefix_len = self.policy_config.ipv6_prefix_len;
        let direct_client_address = tally.direct;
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
            self.client_access
                .block(response, BlockReason::Spam, direct_client_address);
        }
        if let Some((error_weight, error_type)) = &tally.error_info {
            if error_weight.is_sampled() {
                self.metrics
                    .tally_error_types
                    .with_label_values(&[error_type.as_str()])
                    .inc();
                let response = policies.error.charge(&tally);
                self.metrics.error_tally_handled.inc();
                self.client_access
                    .block(response, BlockReason::Error, direct_client_address);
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
        self.checked_client(*client, access)
    }

    /// `client` with the decision `access`, or [`ClientRefused`].
    fn checked_client(
        &self,
        client: Option<IpAddr>,
        access: ClientAccess,
    ) -> Result<CheckedClient, ClientRefused> {
        if !access.is_served() {
            return Err(ClientRefused);
        }
        Ok(CheckedClient {
            traffic_controller: self.clone(),
            ip: client,
            allowed: access == ClientAccess::Allowed,
        })
    }
}

/// Rejects a change of the threshold of the `name` policy, `spam` or `error`,
/// to `threshold`.
fn validate_threshold(
    name: &str,
    policy: &TrafficControlPolicy,
    threshold: u64,
) -> Result<(), IotaError> {
    if threshold > MAX_CLIENT_THRESHOLD {
        return Err(IotaError::InvalidAdminRequest(format!(
            "Threshold {threshold} exceeds the maximum of {MAX_CLIENT_THRESHOLD}"
        )));
    }
    if policy.client_threshold().is_none() {
        return Err(IotaError::InvalidAdminRequest(format!(
            "The {name} policy is off (NoOp), so it has no threshold. To use a threshold, set \
             `{name}-policy-type: {{freq-threshold: {{client-threshold: {threshold}}}}}` in the \
             node config and restart the node"
        )));
    }
    Ok(())
}

/// Rejects a change of `limit` of the spam policy that
/// [`TrafficControlPolicy::set_count_limit`] must not apply.
fn validate_count_limit_change(
    spam: &TrafficControlPolicy,
    limit: CountLimit,
    threshold: Option<u64>,
    enabled: Option<bool>,
) -> Result<(), IotaError> {
    if threshold.is_none() && enabled.is_none() {
        return Ok(());
    }
    let invalid = |message| Err(IotaError::InvalidAdminRequest(message));
    let name = limit.name();
    let Some(settings) = spam.count_limit_settings(limit) else {
        return invalid(format!(
            "The spam policy has no {name} limit; only a freq-threshold spam policy has one"
        ));
    };
    if let Some(threshold) = threshold {
        if threshold > MAX_CLIENT_THRESHOLD {
            return invalid(format!(
                "Threshold {threshold} exceeds the maximum of {MAX_CLIENT_THRESHOLD}"
            ));
        }
    }
    if enabled == Some(true) && threshold.is_none() && settings.threshold.is_none() {
        return invalid(format!(
            "The {name} limit has no threshold to turn on; give its threshold too"
        ));
    }
    Ok(())
}

/// The gauge of the threshold of `limit` of the spam policy.
fn count_limit_gauge(metrics: &TrafficControllerMetrics, limit: CountLimit) -> &IntGauge {
    match limit {
        CountLimit::ResponseItems => &metrics.spam_response_items_threshold,
        CountLimit::RenderedFields => &metrics.spam_rendered_fields_threshold,
    }
}

/// Sets the gauge of `limit` of the spam policy `spam` to the threshold in
/// force, or to -1 while the limit is off, since 0 is a threshold that blocks
/// every client.
fn set_count_limit_gauge(
    metrics: &TrafficControllerMetrics,
    spam: &TrafficControlPolicy,
    limit: CountLimit,
) {
    count_limit_gauge(metrics, limit).set(
        threshold_in_force(spam.count_limit_settings(limit))
            .map_or(-1, |threshold| threshold as i64),
    );
}

/// The threshold of a count limit while the limit is on.
fn threshold_in_force(settings: Option<CountLimitSettings>) -> Option<u64> {
    settings
        .filter(|settings| settings.enabled)
        .and_then(|settings| settings.threshold)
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
    for limit in CountLimit::ALL {
        set_count_limit_gauge(metrics, &policies.spam, limit);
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

/// `policy_config` with each threshold that the node clamps at start clamped
/// as the node clamps it: the `client-threshold`, the
/// `proxied-client-threshold`, the `response-items-threshold` and the
/// `rendered-fields-threshold` of a `freq-threshold` policy, to 10^9.
pub fn with_thresholds_clamped(policy_config: &PolicyConfig) -> PolicyConfig {
    let mut policy_config = policy_config.clone();
    for policy_type in [
        &mut policy_config.spam_policy_type,
        &mut policy_config.error_policy_type,
    ] {
        if let PolicyType::FreqThreshold(config) = policy_type {
            for threshold in [
                Some(&mut config.client_threshold),
                Some(&mut config.proxied_client_threshold),
                config.response_items_threshold.as_mut(),
                config.rendered_fields_threshold.as_mut(),
            ]
            .into_iter()
            .flatten()
            {
                *threshold = (*threshold).min(MAX_CLIENT_THRESHOLD);
            }
        }
    }
    policy_config
}

/// `rules` with each rule in the form that the admin API reports it in, such
/// as `203.0.113.7/32` for `203.0.113.7`.
///
/// # Errors
///
/// For a rule or a forwarder that is neither an IP address nor a CIDR network,
/// or that has host bits set, the rule and why it does not parse. For a
/// forwarder that the node does not start with, for any other reason, the
/// reason.
pub fn canonical_access_rules(rules: &AccessRules) -> Result<AccessRules, String> {
    let canonical = rules
        .rules
        .iter()
        .map(|rule| {
            parse_access_rule(&rule.network)
                .map(|network| AccessRule {
                    action: rule.action,
                    network: network.to_string(),
                })
                .map_err(|err| format!("access rule {:?}: {err}", rule.network))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if rules.max_hops == 0 {
        return Err(
            "access-rules.max-hops must be at least 1: it counts the forwarder that connects"
                .to_string(),
        );
    }
    Ok(AccessRules {
        rules: canonical,
        default: rules.default,
        forwarders: parse_forwarders(&rules.forwarders)?
            .iter()
            .map(ForwarderEntry::to_config)
            .collect(),
        max_hops: rules.max_hops,
    })
}

pub fn parse_ip(ip: &str) -> Option<IpAddr> {
    parse_ip_or_socket_addr(ip).or_else(|| {
        error!("Failed to parse value of {:?} to ip address or socket.", ip,);
        None
    })
}

/// The IP address that `ip` holds, written as an address or as an address with
/// a port.
fn parse_ip_or_socket_addr(ip: &str) -> Option<IpAddr> {
    ip.parse::<IpAddr>().ok().or_else(|| {
        ip.parse::<SocketAddr>()
            .ok()
            .map(|socket_addr| socket_addr.ip())
    })
}

/// Why the node could not read a user from the header of a listed forwarder,
/// and takes a forwarder as the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoUserReason {
    /// The request carries no header of the forwarder.
    NoHeader,
    /// The header of the forwarder has no entry left: the forwarders before it
    /// used all of them.
    TooFewEntries,
    /// The selected entry is not an IP address.
    NotAnAddress,
    /// The selected entry is an unspecified address, or a loopback address
    /// while the forwarder does not connect over loopback.
    NotAUser,
    /// The request passes through more forwarders than `max-hops` lets the
    /// node follow.
    TooManyForwarders,
}

impl NoUserReason {
    /// The value of the `reason` label of
    /// `traffic_control_forwarder_requests_naming_no_user`.
    pub fn label(self) -> &'static str {
        match self {
            Self::NoHeader => "no_header",
            Self::TooFewEntries => "too_few_entries",
            Self::NotAnAddress => "not_an_address",
            Self::NotAUser => "not_a_user",
            Self::TooManyForwarders => "too_many_forwarders",
        }
    }
}

/// What the node found out while it resolved the client of a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientIpStatus {
    /// The client is this address: the connection, or the user that a
    /// listed forwarder named.
    Ok(IpAddr),
    /// The IO type did not expose a remote address (e.g. Unix sockets, custom
    /// transports). In tests this is usually a programming error; in
    /// production it usually means a misconfigured transport.
    SocketAddrMissing,
    /// The entry that the forwarder's header selects is not valid UTF-8. Bytes
    /// in the rest of the header do not reach this case.
    ForwarderEntryNotUtf8 { forwarder: IpAddr, header: String },
    /// The header of the forwarder names no usable user, so the client is
    /// this forwarder.
    ForwarderTakenAsClient {
        forwarder: IpAddr,
        reason: NoUserReason,
    },
}

impl ClientIpStatus {
    /// Whether the server refuses a request with this outcome.
    pub fn should_refuse_request(&self) -> bool {
        matches!(
            self,
            Self::SocketAddrMissing | Self::ForwarderEntryNotUtf8 { .. }
        )
    }

    /// Whether the node logs this outcome itself, at most once a minute for
    /// each listed forwarder and reason, while it resolves the client. A
    /// server must not log the same outcome again for each request.
    pub fn is_logged_at_a_limited_rate(&self) -> bool {
        matches!(self, Self::ForwarderEntryNotUtf8 { .. })
    }
}

/// Reports what the node resolved, in the words an operator needs to act on
/// it. The three servers answer a refusal with this text.
impl std::fmt::Display for ClientIpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok(client) => write!(f, "The client IP is {client}."),
            Self::SocketAddrMissing => write!(
                f,
                "The request carries no peer address. Check the transport."
            ),
            Self::ForwarderEntryNotUtf8 { header, .. } => {
                write!(
                    f,
                    "The {header} entry this node selects is not valid UTF-8."
                )
            }
            Self::ForwarderTakenAsClient { forwarder, reason } => write!(
                f,
                "The client IP is the forwarder {forwarder}: {}.",
                reason.label()
            ),
        }
    }
}

/// The entries of the header `name`, over every field of it and in order.
/// Empty when the request carries no such header.
fn forwarded_entries<'a>(headers: &'a http::HeaderMap, name: &http::HeaderName) -> Vec<&'a [u8]> {
    headers
        .get_all(name)
        .iter()
        .flat_map(|field| field.as_bytes().split(|byte| *byte == b','))
        .map(|entry| entry.trim_ascii())
        .collect()
}

/// How many proxies the `x-forwarded-for` header of a request reports, or
/// `None` when it carries no such header. Reported for every request, so that
/// an operator can tell a misconfigured proxy from a correct one.
pub fn forwarded_hop_depth(headers: &http::HeaderMap) -> Option<usize> {
    let entries = forwarded_entries(headers, &http::HeaderName::from_static("x-forwarded-for"));
    (!entries.is_empty()).then(|| entries.len().saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, net::Ipv4Addr};

    use iota_macros::sim_test;
    use iota_types::traffic_control::{
        AccessRule, AccessRuleAction, AccessRuleAdded, AccessRules, DefaultAction, Forwarder,
        ForwarderHeader, FreqThresholdConfig, SimulationGasLimitConfig, Weight,
        default_blocklist_ttl_sec,
    };
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::{
        client_access::{MAX_BLOCKLIST_TTL_SEC, tests::rules_in_a_valid_order},
        log_capture::{CapturedLog, capture_plain, capture_plain_into},
    };

    const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

    /// The policy, or the count limit of the spam policy, that the request
    /// breaches.
    #[derive(Clone, Copy, Debug)]
    enum PolicyKind {
        Spam,
        Error,
        Count(CountLimit),
    }

    const COUNT_KINDS: [PolicyKind; 2] = [
        PolicyKind::Count(CountLimit::ResponseItems),
        PolicyKind::Count(CountLimit::RenderedFields),
    ];

    const ALL_KINDS: [PolicyKind; 4] = [
        PolicyKind::Spam,
        PolicyKind::Error,
        COUNT_KINDS[0],
        COUNT_KINDS[1],
    ];

    /// Blocks the direct client on every tally of the given policy, or on
    /// every tally that charges the given count limit.
    fn policy_config(dry_run: bool, kind: PolicyKind) -> PolicyConfig {
        let blocking_policy = PolicyType::TestNConnIP(1);
        let (spam_policy_type, error_policy_type) = match kind {
            PolicyKind::Spam => (blocking_policy, PolicyType::NoOp),
            PolicyKind::Error => (PolicyType::NoOp, blocking_policy),
            PolicyKind::Count(limit) => (count_limited(limit, 0), PolicyType::NoOp),
        };
        PolicyConfig {
            spam_policy_type,
            error_policy_type,
            spam_sample_rate: Weight::one(),
            // A TTL of zero would block nothing.
            connection_blocklist_ttl_sec: 120,
            dry_run,
            ..Default::default()
        }
    }

    /// Blocks `client` as a breach of the policy of `policy_config` does, with
    /// no check before it.
    fn block_by_breach(controller: &TrafficController, client: IpAddr) {
        controller.tally(TrafficTally::new(Some(client), None, None, Weight::one()));
    }

    fn breach(kind: PolicyKind) -> TrafficTally {
        let error_info =
            matches!(kind, PolicyKind::Error).then(|| (Weight::one(), "error".to_string()));
        let mut tally = TrafficTally::new(Some(CLIENT), None, error_info, Weight::one());
        if let PolicyKind::Count(limit) = kind {
            (tally.response_items, tally.rendered_fields) = counts_for(limit, 1);
        }
        tally
    }

    /// The response items and the rendered fields of a tally that carries
    /// `count` for `limit` alone.
    fn counts_for(limit: CountLimit, count: u32) -> (u32, u32) {
        match limit {
            CountLimit::ResponseItems => (count, 0),
            CountLimit::RenderedFields => (0, count),
        }
    }

    /// A spam policy whose request limit no test reaches, with `limit` at
    /// `threshold` per second and a burst of 10 seconds of it.
    fn count_limited(limit: CountLimit, threshold: u64) -> PolicyType {
        let mut config = FreqThresholdConfig {
            client_threshold: 1_000_000,
            proxied_client_threshold: 1_000_000,
            burst_secs: 10,
            ..Default::default()
        };
        match limit {
            CountLimit::ResponseItems => config.response_items_threshold = Some(threshold),
            CountLimit::RenderedFields => config.rendered_fields_threshold = Some(threshold),
        }
        PolicyType::FreqThreshold(config)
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

    const FORWARDER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));

    /// The user that a forwarder names in the tests below.
    const USER: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));

    fn turn_dry_run_off(controller: &TrafficController) {
        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                dry_run: Some(false),
                ..Default::default()
            })
            .expect("the request changes only the dry-run flag");
    }

    /// The headers of a request that carries each of `fields`.
    fn headers_of(fields: &[(&'static str, &[u8])]) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        for (name, value) in fields {
            headers.append(
                http::HeaderName::from_static(name),
                http::HeaderValue::from_bytes(value).expect("a valid header value"),
            );
        }
        headers
    }

    /// Resolves and checks a request from `peer` with the `x-forwarded-for`
    /// value `value`, as a server does.
    fn check_request(
        controller: &TrafficController,
        peer: IpAddr,
        fields: &[(&'static str, &[u8])],
    ) -> Result<CheckedClient, ClientRefused> {
        let resolution = controller.resolve_client(Some(peer), &headers_of(fields));
        controller.check_resolved_client(&resolution)
    }

    /// Checks a request in which [`FORWARDER`] names [`CLIENT`].
    fn check_request_forwarded_for_client(
        controller: &TrafficController,
    ) -> Result<CheckedClient, ClientRefused> {
        check_request(controller, FORWARDER, &[("x-forwarded-for", b"10.0.0.1")])
    }

    /// [`policy_config`] for the spam policy, with [`FORWARDER`] as a
    /// forwarder.
    fn policy_config_with_a_forwarder(dry_run: bool) -> PolicyConfig {
        let mut policy_config = policy_config(dry_run, PolicyKind::Spam);
        policy_config.access_rules.forwarders = vec![Forwarder::new(FORWARDER.to_string())];
        policy_config
    }

    /// A user that a forwarder names gets the block line, as any client: a
    /// host firewall can act on it, since a request that names the user is
    /// refused whoever sends it.
    #[tokio::test]
    async fn a_block_of_a_client_that_a_forwarder_names_logs_the_block_line() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        let client = check_request_forwarded_for_client(&controller).unwrap();
        let log = capture_plain(|| client.tally(Weight::one(), None));
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=10.0.0.1 reason=spam ttl_secs=120"),
            "{line}"
        );
        assert!(check_request_forwarded_for_client(&controller).is_err());
        assert!(controller.check(&Some(CLIENT), &None).is_err());
    }

    #[tokio::test]
    async fn turning_dry_run_off_logs_the_block_of_a_client_that_a_forwarder_names() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(true));
        let log = capture_plain(|| {
            check_request_forwarded_for_client(&controller)
                .unwrap()
                .tally(Weight::one(), None)
        });
        assert_eq!(log.block_lines(), Vec::<String>::new());
        let log = capture_plain(|| turn_dry_run_off(&controller));
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=10.0.0.1 reason=spam ttl_secs=120"),
            "{line}"
        );
        assert!(check_request_forwarded_for_client(&controller).is_err());
    }

    /// The own requests of [`FORWARDER`]: with no header, and with a header that
    /// names the forwarder itself or no usable user.
    const OWN_REQUESTS_OF_THE_FORWARDER: [&[(&str, &[u8])]; 4] = [
        &[],
        &[(XFF, b"10.0.0.5")],
        &[(XFF, b"not-an-address")],
        &[(XFF, b"0.0.0.0")],
    ];

    /// The warning lines of `log`, without their prefix.
    fn block_warnings(log: &CapturedLog) -> Vec<String> {
        log.lines()
            .into_iter()
            .filter(|line| line.contains(" WARN "))
            .map(|line| {
                line.split_once(" WARN iota_traffic_controller::block_log: ")
                    .unwrap_or_else(|| panic!("{line}"))
                    .1
                    .to_string()
            })
            .collect()
    }

    /// The requests of [`FORWARDER`] that the node refuses after a breach of
    /// the forwarder, and those that it serves.
    fn assert_the_forwarder_is_refused_for_its_own_requests_only(controller: &TrafficController) {
        for fields in OWN_REQUESTS_OF_THE_FORWARDER {
            assert!(
                check_request(controller, FORWARDER, fields).is_err(),
                "{fields:?}"
            );
        }
        assert_eq!(controller.metrics.blocklist_requests.get(), 4);
        let served = check_request(controller, FORWARDER, &[(XFF, b"198.51.100.7")]).unwrap();
        assert_eq!(served.ip(), Some(USER));
        assert_eq!(controller.metrics.blocklist_requests.get(), 4);
    }

    /// Each kind of own request of a forwarder is charged as the request of
    /// any client: its breach blocks the forwarder, and the node logs the
    /// warning, whole, and no block line, since a firewall would ban the
    /// forwarder. The block refuses the own requests of the forwarder, and no
    /// request in which it names a user. The block of a user that it names
    /// refuses no own request of the forwarder.
    #[tokio::test]
    async fn the_own_requests_of_a_forwarder_are_charged_and_a_breach_blocks_them_only() {
        for fields in OWN_REQUESTS_OF_THE_FORWARDER {
            let controller =
                TrafficController::init_for_test(policy_config_with_a_forwarder(false));
            let own_request = check_request(&controller, FORWARDER, fields).unwrap();
            assert_eq!(own_request.ip(), Some(FORWARDER), "{fields:?}");
            assert!(!own_request.allowed, "{fields:?}");
            let log = capture_plain(|| own_request.tally(Weight::one(), None));
            assert_eq!(controller.metrics.tallies.get(), 1, "{fields:?}");
            assert_eq!(log.block_lines(), Vec::<String>::new(), "{fields:?}");
            assert_eq!(block_warnings(&log), [BLOCKED_F], "{fields:?}");
            assert!(
                !log.lines()
                    .iter()
                    .any(|line| line.contains("client_blocked")),
                "{:?}",
                log.lines()
            );
            let blocked = controller.blocklist(10).clients;
            assert_eq!(blocked.len(), 1, "{fields:?}");
            assert_eq!(blocked[0].client, FORWARDER.to_string());
            assert_the_forwarder_is_refused_for_its_own_requests_only(&controller);
            // A second breach while the block lasts logs nothing.
            let log = capture_plain(|| {
                controller.tally(TrafficTally::new(
                    Some(FORWARDER),
                    None,
                    None,
                    Weight::one(),
                ))
            });
            assert_eq!(log.lines(), Vec::<String>::new(), "{fields:?}");
        }
        // The users that the forwarder names are other clients: the node
        // blocks them by their own key, and that block refuses no own request
        // of the forwarder.
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        let user = check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.7")]).unwrap();
        assert_eq!(user.ip(), Some(USER));
        let log = capture_plain(|| user.tally(Weight::one(), None));
        assert_eq!(log.block_lines().len(), 1);
        assert_eq!(block_warnings(&log), Vec::<String>::new());
        assert!(check_request(&controller, FORWARDER, &[]).is_ok());
        assert!(check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.7")]).is_err());
        assert_eq!(controller.metrics.tallies.get(), 1);
    }

    /// Under dry run the node serves the forwarder and logs nothing for the
    /// block. When dry run goes off, the warning comes once, and the block
    /// refuses the requests that take the forwarder as the client.
    #[tokio::test]
    async fn under_dry_run_the_block_of_a_forwarder_logs_its_warning_when_dry_run_goes_off() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(true));
        let own_request = check_request(&controller, FORWARDER, &[]).unwrap();
        let log = capture_plain(|| own_request.tally(Weight::one(), None));
        assert_eq!(log.lines(), Vec::<String>::new());
        assert_eq!(
            check_request(&controller, FORWARDER, &[]).unwrap().ip(),
            Some(FORWARDER)
        );
        assert_eq!(controller.metrics.num_dry_run_blocked_requests.get(), 1);
        let log = capture_plain(|| turn_dry_run_off(&controller));
        assert_eq!(log.block_lines(), Vec::<String>::new());
        assert_eq!(block_warnings(&log), [BLOCKED_F]);
        assert_the_forwarder_is_refused_for_its_own_requests_only(&controller);
    }

    /// The gas limit still applies to a forwarder, as the rules and the
    /// default action do: its simulations are refused once its balance is
    /// used.
    #[tokio::test]
    async fn the_simulation_gas_limit_still_refuses_a_forwarder() {
        let mut policy_config = policy_config_with_a_forwarder(false);
        policy_config.simulation_gas_limit = Some(SimulationGasLimitConfig {
            gas_per_sec: 1,
            burst_gas: 100,
        });
        let controller = TrafficController::init_for_test(policy_config);
        controller.set_max_simulation_computation(100);
        let own_request = check_request(&controller, FORWARDER, &[]).unwrap();
        let held = own_request
            .reserve_simulation_gas()
            .unwrap()
            .expect("the limit is on");
        assert!(own_request.reserve_simulation_gas().is_err());
        assert_eq!(controller.metrics.simulation_gas_refusals.get(), 1);
        // The forwarder itself is limited, not the user that it names.
        let user = check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.7")]).unwrap();
        assert!(matches!(user.reserve_simulation_gas(), Ok(Some(_))));
        drop(held);
    }

    /// An allow rule for a blocked key drops the block, and logs no unblock
    /// line for a key that holds a forwarder: the node logged no block line for
    /// it, so no firewall bans the forwarder. A client that is no forwarder
    /// gets its unblock line.
    #[tokio::test]
    async fn an_allow_rule_for_a_blocked_key_of_a_forwarder_logs_no_unblock_line() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        // Blocks the key of the forwarder as a breach of the policy does, with
        // no check before it.
        block_by_breach(&controller, FORWARDER);
        controller
            .check(&Some(USER), &None)
            .unwrap()
            .tally(Weight::one(), None);
        assert_eq!(controller.blocklist(10).clients.len(), 2);
        let log = capture_plain(|| {
            controller
                .add_access_rule(AccessRuleAction::Allow, &FORWARDER.to_string())
                .unwrap();
            controller
                .add_access_rule(AccessRuleAction::Allow, &USER.to_string())
                .unwrap();
        });
        assert_eq!(controller.blocklist(10).clients.len(), 0);
        let unblock_lines = log
            .lines()
            .into_iter()
            .filter(|line| line.contains("client_unblocked"))
            .collect::<Vec<_>>();
        let [line] = unblock_lines.try_into().unwrap();
        assert!(
            line.ends_with("client_unblocked client=198.51.100.7"),
            "{line}"
        );
    }

    /// A controller whose spam policy blocks on every tally, with
    /// `forwarders` as the forwarders in force and `ipv6_prefix_len` as the
    /// length of the key of an IPv6 client.
    fn controller_with_forwarders(forwarders: &[&str], ipv6_prefix_len: u8) -> TrafficController {
        let mut policy_config = policy_config(false, PolicyKind::Spam);
        policy_config.ipv6_prefix_len = ipv6_prefix_len;
        policy_config.access_rules.forwarders = forwarders
            .iter()
            .map(|forwarder| Forwarder::new(*forwarder))
            .collect();
        TrafficController::init_for_test(policy_config)
    }

    /// An own request of `forwarder` (no header), checked and tallied once: the
    /// breach that blocks its key. Returns the log of the tally.
    fn breach_by_own_request(controller: &TrafficController, forwarder: IpAddr) -> CapturedLog {
        let own_request = check_request(controller, forwarder, &[]).unwrap();
        assert_eq!(own_request.ip(), Some(forwarder));
        capture_plain(|| own_request.tally(Weight::one(), None))
    }

    /// A member of a listed network that breaches with its own requests blocks
    /// its key: the node logs the warning that says the key lies inside the
    /// listed network, and no block line. The other members are served, and
    /// the member itself is served in the requests that name a user. Also for
    /// an IPv6 key inside a wider listed network.
    #[tokio::test]
    async fn a_member_of_a_listed_network_is_blocked_with_the_warning_and_the_other_members_are_served()
     {
        for (network, member, other_member, text) in [
            ("10.0.0.0/24", "10.0.0.6", "10.0.0.7", BLOCKED_NETWORK_ENTRY),
            (
                "2001:db8:1::/48",
                "2001:db8:1:2::9",
                "2001:db8:1:3::9",
                BLOCKED_MEMBER_OF_THE_V6_NETWORK,
            ),
        ] {
            let controller = controller_with_forwarders(&[network], 64);
            let member: IpAddr = member.parse().unwrap();
            let other_member: IpAddr = other_member.parse().unwrap();
            let log = breach_by_own_request(&controller, member);
            assert_eq!(log.block_lines(), Vec::<String>::new(), "{network}");
            assert_eq!(block_warnings(&log), [text], "{network}");
            assert!(
                check_request(&controller, member, &[]).is_err(),
                "{network}: the blocked member"
            );
            let other = check_request(&controller, other_member, &[]).unwrap();
            assert_eq!(other.ip(), Some(other_member), "{network}");
            let named = check_request(&controller, member, &[(XFF, b"198.51.100.7")]).unwrap();
            assert_eq!(named.ip(), Some(USER), "{network}");
        }
    }

    /// With `ipv6-prefix-len` 56, a breach next to a forwarder that lies in the
    /// same `/56` and outside its first `/64` blocks the `/56`, which holds the
    /// forwarder: the node logs the warning and no block line. A `/56` with no
    /// forwarder in it gets its block line.
    #[tokio::test]
    async fn with_a_56_bit_key_a_breach_next_to_a_forwarder_outside_the_first_64_bits_logs_the_warning()
     {
        let controller = controller_with_forwarders(&["2001:db8:1:7f::5"], 56);
        let neighbour: IpAddr = "2001:db8:1:5::1".parse().unwrap();
        let checked = check_request(&controller, neighbour, &[]).unwrap();
        let log = capture_plain(|| checked.tally(Weight::one(), None));
        assert_eq!(log.block_lines(), Vec::<String>::new());
        assert_eq!(block_warnings(&log), [BLOCKED_PREFIX_56]);
        let forwarder: IpAddr = "2001:db8:1:7f::5".parse().unwrap();
        assert!(check_request(&controller, forwarder, &[]).is_err());
        assert!(check_request(&controller, forwarder, &[(XFF, b"198.51.100.7")]).is_ok());

        let other: IpAddr = "2001:db8:2:5::1".parse().unwrap();
        let checked = check_request(&controller, other, &[]).unwrap();
        let log = capture_plain(|| checked.tally(Weight::one(), None));
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=2001:db8:2::/56 reason=spam ttl_secs=120"),
            "{line}"
        );
    }

    /// An inner forwarder that a policy blocked alone loses its own requests
    /// only: a request through the proxy and the service to a user is served,
    /// and so are the own requests of the proxy and its requests that name a
    /// user. A request that names the blocked forwarder as its last value is
    /// the request of that forwarder.
    #[tokio::test]
    async fn an_inner_forwarder_blocked_alone_loses_its_own_requests_only() {
        let controller = controller_with_forwarders(&["10.0.0.5", "10.0.0.6"], 64);
        let service: IpAddr = S.parse().unwrap();
        let log = breach_by_own_request(&controller, service);
        assert_eq!(log.block_lines(), Vec::<String>::new());
        assert_eq!(block_warnings(&log), [BLOCKED_S]);
        assert_eq!(controller.blocklist(10).clients.len(), 1);

        let through = check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.7, 10.0.0.6")]);
        assert_eq!(through.unwrap().ip(), Some(USER));
        assert!(check_request(&controller, service, &[]).is_err());
        assert!(check_request(&controller, service, &[(XFF, b"10.0.0.6")]).is_err());
        assert!(check_request(&controller, FORWARDER, &[(XFF, b"10.0.0.6")]).is_err());
        assert_eq!(
            check_request(&controller, FORWARDER, &[]).unwrap().ip(),
            Some(FORWARDER)
        );
        let named = check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.7")]);
        assert_eq!(named.unwrap().ip(), Some(USER));
        let service_names = check_request(&controller, service, &[(XFF, b"198.51.100.7")]);
        assert_eq!(service_names.unwrap().ip(), Some(USER));
    }

    /// Two forwarders in one key: one block refuses the own requests of both,
    /// and the one warning names both.
    #[tokio::test]
    async fn one_block_of_a_key_that_holds_two_forwarders_refuses_both_and_the_warning_names_both()
    {
        let controller = controller_with_forwarders(&["2001:db8:1:2::5", "2001:db8:1:2::6"], 64);
        let first: IpAddr = "2001:db8:1:2::5".parse().unwrap();
        let second: IpAddr = "2001:db8:1:2::6".parse().unwrap();
        let log = breach_by_own_request(&controller, first);
        assert_eq!(log.block_lines(), Vec::<String>::new());
        assert_eq!(block_warnings(&log), [BLOCKED_BOTH_OF_ONE_PREFIX]);
        assert_eq!(controller.blocklist(10).clients.len(), 1);
        for forwarder in [first, second] {
            assert!(
                check_request(&controller, forwarder, &[]).is_err(),
                "{forwarder}"
            );
            let named = check_request(&controller, forwarder, &[(XFF, b"198.51.100.7")]);
            assert_eq!(named.unwrap().ip(), Some(USER), "{forwarder}");
        }
    }

    /// The block key of an IPv6 forwarder is its prefix. A user that the
    /// forwarder names inside the same prefix is the same client for the
    /// blocklist, so the block refuses it too. A user in another prefix is
    /// served.
    #[tokio::test]
    async fn a_user_that_a_forwarder_names_in_its_own_prefix_is_refused_while_its_key_is_blocked() {
        let controller = controller_with_forwarders(&["2001:db8:1::5"], 64);
        let forwarder: IpAddr = "2001:db8:1::5".parse().unwrap();
        let log = breach_by_own_request(&controller, forwarder);
        assert_eq!(block_warnings(&log), [BLOCKED_PREFIX_1]);
        assert!(check_request(&controller, forwarder, &[(XFF, b"2001:db8:1::77")]).is_err());
        let other_prefix = check_request(&controller, forwarder, &[(XFF, b"2001:db8:2::77")]);
        assert_eq!(
            other_prefix.unwrap().ip(),
            Some("2001:db8:2::77".parse().unwrap())
        );
    }

    /// An allow rule added at runtime for a blocked forwarder lifts the block
    /// and logs no unblock line, since the node logged no block line for the
    /// key. The forwarder is then served and never charged. Removing the rule
    /// restores the charge: the next breach blocks the forwarder again.
    #[tokio::test]
    async fn an_allow_rule_for_a_blocked_forwarder_lifts_the_block_and_removing_it_restores_the_charge()
     {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        let log = breach_by_own_request(&controller, FORWARDER);
        assert_eq!(block_warnings(&log), [BLOCKED_F]);
        assert!(check_request(&controller, FORWARDER, &[]).is_err());
        assert_eq!(controller.metrics.tallies.get(), 1);

        let log = capture_plain(|| {
            controller
                .add_access_rule(AccessRuleAction::Allow, &FORWARDER.to_string())
                .unwrap();
        });
        assert_eq!(log.lines(), Vec::<String>::new());
        assert_eq!(controller.blocklist(10).clients.len(), 0);
        for _ in 0..3 {
            let own_request = check_request(&controller, FORWARDER, &[]).unwrap();
            assert!(own_request.allowed);
            let log = capture_plain(|| own_request.tally(Weight::one(), None));
            assert_eq!(log.lines(), Vec::<String>::new());
        }
        assert_eq!(controller.metrics.tallies.get(), 1);
        assert_eq!(controller.blocklist(10).clients.len(), 0);

        controller
            .remove_access_rule(AccessRuleAction::Allow, &FORWARDER.to_string())
            .unwrap();
        let log = breach_by_own_request(&controller, FORWARDER);
        assert_eq!(block_warnings(&log), [BLOCKED_F]);
        assert_eq!(controller.metrics.tallies.get(), 2);
        assert!(check_request(&controller, FORWARDER, &[]).is_err());
    }

    /// The error policy charges the own requests of a forwarder as it charges
    /// any client: an own request that fails blocks the forwarder, for the
    /// reason error, with the warning and no block line. A user that the
    /// forwarder names is charged by its own key.
    #[tokio::test]
    async fn the_error_policy_charges_the_own_requests_of_a_forwarder() {
        let mut policy_config = policy_config(false, PolicyKind::Error);
        policy_config.access_rules.forwarders = vec![Forwarder::new(FORWARDER.to_string())];
        let controller = TrafficController::init_for_test(policy_config);
        let fails = |checked: CheckedClient| {
            capture_plain(|| {
                checked.tally(Weight::zero(), Some((Weight::one(), "error".to_string())))
            })
        };
        let log = fails(check_request(&controller, FORWARDER, &[]).unwrap());
        assert_eq!(log.block_lines(), Vec::<String>::new());
        assert_eq!(block_warnings(&log), [BLOCKED_F.replace("spam", "error")]);
        assert!(check_request(&controller, FORWARDER, &[]).is_err());

        let log = fails(check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.7")]).unwrap());
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=198.51.100.7 reason=error ttl_secs=120"),
            "{line}"
        );
        assert_eq!(block_warnings(&log), Vec::<String>::new());
    }

    /// One effect of a request, as the client and the operator see it.
    #[derive(Clone, Copy, Debug)]
    enum Decision {
        /// Traffic control refuses the request with "Too many requests".
        Refused,
        /// The node refuses the request before traffic control, with this
        /// whole text.
        RefusedWithText(&'static str),
        /// The node serves the request and limits it as this client.
        LimitedAs(&'static str),
        /// An allow rule serves this client, so nothing limits it.
        AllowedAs(&'static str),
    }

    impl Decision {
        fn describe(self) -> String {
            match self {
                Self::Refused => "refused by traffic control".to_string(),
                Self::RefusedWithText(text) => format!("refused with the text {text:?}"),
                Self::LimitedAs(client) => format!("served, limited as {client}"),
                Self::AllowedAs(client) => format!("served, allowed as {client}"),
            }
        }
    }

    /// How much each counter grew for a request, besides the counters that
    /// stay zero.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Counters {
        tallies: u64,
        unresolved_client: u64,
        forwarded: u64,
        no_header: u64,
        too_few_entries: u64,
        not_an_address: u64,
        not_a_user: u64,
        too_many_forwarders: u64,
        allow_rule: u64,
        deny_rule: u64,
        blocklist: u64,
        default_deny: u64,
        dry_run_deny_rule: u64,
        dry_run_blocklist: u64,
        dry_run_default_deny: u64,
        blocked_at_protocol: u64,
    }

    impl Counters {
        fn of(metrics: &TrafficControllerMetrics) -> Self {
            let naming_no_user =
                |reason: NoUserReason| metrics.naming_no_user_total(reason.label());
            Self {
                tallies: metrics.tallies.get(),
                unresolved_client: metrics.unresolved_client_requests.get(),
                forwarded: metrics.forwarded_requests_total(),
                no_header: naming_no_user(NoUserReason::NoHeader),
                too_few_entries: naming_no_user(NoUserReason::TooFewEntries),
                not_an_address: naming_no_user(NoUserReason::NotAnAddress),
                not_a_user: naming_no_user(NoUserReason::NotAUser),
                too_many_forwarders: naming_no_user(NoUserReason::TooManyForwarders),
                allow_rule: metrics.allow_rule_requests.get(),
                deny_rule: metrics.deny_rule_requests.get(),
                blocklist: metrics.blocklist_requests.get(),
                default_deny: metrics.default_deny_requests.get(),
                dry_run_deny_rule: metrics.num_dry_run_deny_rule_requests.get(),
                dry_run_blocklist: metrics.num_dry_run_blocked_requests.get(),
                dry_run_default_deny: metrics.num_dry_run_default_deny_requests.get(),
                blocked_at_protocol: metrics.requests_blocked_at_protocol.get(),
            }
        }
    }

    /// A forwarder of a row: its network, and its header name.
    type ForwarderSpec = (&'static str, Option<&'static str>);

    /// One request of the goal table, with what the client and the operator
    /// see for it.
    struct Row {
        name: &'static str,
        default: DefaultAction,
        dry_run: bool,
        allow: &'static [&'static str],
        deny: &'static [&'static str],
        /// The forwarders in force: the network of each, and its header name.
        /// `None` leaves out the `header` of the entry.
        forwarders: &'static [ForwarderSpec],
        /// The `forwarder` label that the forwarder counters take: the entry of
        /// the forwarder that named the client, or whose entry broke.
        counted_for: &'static str,
        /// `access-rules.max-hops`.
        max_hops: usize,
        /// `ipv6-prefix-len`: the length of the key of an IPv6 client.
        ipv6_prefix_len: u8,
        peer: Option<&'static str>,
        fields: &'static [(&'static str, &'static [u8])],
        decision: Decision,
        counters: Counters,
        /// The text of each warning that the node logs, whole.
        warnings: &'static [&'static str],
        /// The whole block line that one breach of the charged key logs.
        block_line: Option<&'static str>,
        /// The whole warning that one breach of the charged key logs when the
        /// key holds a listed forwarder, and no block line.
        block_warning: Option<&'static str>,
    }

    const F: &str = "10.0.0.5";
    const S: &str = "10.0.0.6";
    const T: &str = "10.0.0.7";
    const W: &str = "10.0.0.8";
    const FIFTH: &str = "10.0.0.9";
    const SIXTH: &str = "10.0.0.10";
    const REAL_IP_HEADER: &str = "x-real-ip";
    const CLIENT_IP_HEADER: &str = "cf-connecting-ip";
    const SERVICE_HEADER: &str = "x-service-client-ip";
    const U: &str = "198.51.100.7";
    const D: &str = "203.0.113.9";
    const BLOCK_LINE_OF_U: &str = "client_blocked client=198.51.100.7 reason=spam ttl_secs=120";
    const BLOCK_LINE_OF_D: &str = "client_blocked client=203.0.113.9 reason=spam ttl_secs=120";
    const XFF: &str = "x-forwarded-for";
    const NO_PEER_TEXT: &str = "The request carries no peer address. Check the transport.";
    const NOT_UTF8_TEXT: &str = "The x-forwarded-for entry this node selects is not valid UTF-8.";

    /// The warning that a block of a key that holds a listed forwarder logs
    /// instead of the block line, for a block of 120 seconds for spam.
    macro_rules! blocked_text {
        ($key:expr) => {
            concat!(
                "A policy blocked ",
                $key,
                " for 120 seconds because of spam. The node refuses every request that takes it as \
                 the client until the block ends. It still serves the users that a forwarder \
                 names outside the blocked key. It logs no block line, so that a firewall does \
                 not ban the forwarder."
            )
        };
    }
    const BLOCKED_F: &str = blocked_text!("the forwarder 10.0.0.5");
    const BLOCKED_S: &str = blocked_text!("the forwarder 10.0.0.6");
    const BLOCKED_T: &str = blocked_text!("the forwarder 10.0.0.7");
    const BLOCKED_FIFTH: &str = blocked_text!("the forwarder 10.0.0.9");
    const BLOCKED_SIXTH: &str = blocked_text!("the forwarder 10.0.0.10");
    const BLOCKED_NETWORK_ENTRY: &str =
        blocked_text!("10.0.0.6 (it lies inside the forwarder 10.0.0.0/24)");
    const BLOCKED_PREFIX_1: &str =
        blocked_text!("2001:db8:1::/64 (it holds the forwarder 2001:db8:1::5)");
    const BLOCKED_PREFIX_2: &str =
        blocked_text!("2001:db8:2::/64 (it holds the forwarder 2001:db8:2::5)");
    const BLOCKED_PREFIX_OF_THE_FORWARDER_INSIDE: &str =
        blocked_text!("2001:db8:1:2::/64 (it holds the forwarder 2001:db8:1:2::5)");
    const BLOCKED_PREFIX_56: &str =
        blocked_text!("2001:db8:1::/56 (it holds the forwarder 2001:db8:1:7f::5)");
    const BLOCKED_MEMBER_7: &str =
        blocked_text!("10.0.0.7 (it lies inside the forwarder 10.0.0.0/24)");
    const BLOCKED_MEMBER_OF_THE_V6_NETWORK: &str =
        blocked_text!("2001:db8:1:2::/64 (it lies inside the forwarder 2001:db8:1::/48)");
    const BLOCKED_BOTH_OF_ONE_PREFIX: &str = blocked_text!(
        "2001:db8:1:2::/64 (it holds the forwarders 2001:db8:1:2::5, 2001:db8:1:2::6)"
    );

    const ROW: Row = Row {
        name: "",
        default: DefaultAction::Limit,
        dry_run: false,
        allow: &[],
        deny: &[],
        forwarders: &[(F, None)],
        counted_for: F,
        max_hops: 5,
        ipv6_prefix_len: 64,
        peer: Some(F),
        fields: &[],
        decision: Decision::Refused,
        counters: Counters {
            tallies: 0,
            unresolved_client: 0,
            forwarded: 0,
            no_header: 0,
            too_few_entries: 0,
            not_an_address: 0,
            not_a_user: 0,
            too_many_forwarders: 0,
            allow_rule: 0,
            deny_rule: 0,
            blocklist: 0,
            default_deny: 0,
            dry_run_deny_rule: 0,
            dry_run_blocklist: 0,
            dry_run_default_deny: 0,
            blocked_at_protocol: 0,
        },
        warnings: &[],
        block_line: None,
        block_warning: None,
    };

    /// The goal table: every case of a request, from the point of view of the
    /// client and the operator. F is the forwarder `10.0.0.5`, U is the user
    /// `198.51.100.7` that it names, and D is the direct client
    /// `203.0.113.9`.
    fn goal_rows() -> Vec<Row> {
        const NOT_AN_ADDRESS: &str = "The forwarder 10.0.0.5 named \"not-an-address\" in \
            x-forwarded-for, which is not an IP address. The node takes the forwarder 10.0.0.5 as \
            the client";
        const NAMES_UNSPECIFIED: &str = "The forwarder 10.0.0.5 named 0.0.0.0, an unspecified \
            address, as its client. The node takes the forwarder 10.0.0.5 as the client";
        const NAMES_LOOPBACK: &str = "The forwarder 10.0.0.5 named 127.0.0.1, a loopback \
            address, as its client, but it does not connect over loopback itself. The node \
            takes the forwarder 10.0.0.5 as the client";
        const NOT_UTF8_LOG: &str = "The forwarder 10.0.0.5 sent an entry in x-forwarded-for that \
            is not valid UTF-8. The node refuses the request";
        const NOT_UTF8_LOG_OF_THE_SERVICE: &str = "The forwarder 10.0.0.6 sent an entry in \
            x-forwarded-for that is not valid UTF-8. The node refuses the request";
        const NO_HEADER: &str = "The forwarder 10.0.0.5 sent no x-forwarded-for header. The \
            node takes the forwarder 10.0.0.5 as the client";
        const NO_HEADER_CUSTOM: &str = "The forwarder 10.0.0.5 sent no x-iota-client-ip header. \
            The node takes the forwarder 10.0.0.5 as the client";
        const ONE_FORWARDER_ALLOWED: &str = "The request passes through more than 1 forwarders: \
            10.0.0.5, 10.0.0.6. The node takes the forwarder 10.0.0.6 as the client";
        const TWO_FORWARDERS_ALLOWED: &str = "The request passes through more than 2 forwarders: \
            10.0.0.5, 10.0.0.6, 10.0.0.7. The node takes the forwarder 10.0.0.7 as the client";
        const CHAIN: &[ForwarderSpec] = &[(F, None), (S, None)];
        const CHAIN3_TWO_HEADERS: &[ForwarderSpec] =
            &[(F, None), (S, Some(REAL_IP_HEADER)), (T, None)];
        const CHAIN3: &[ForwarderSpec] = &[(F, None), (S, None), (T, None)];
        const CHAIN3_THREE_HEADERS: &[ForwarderSpec] = &[
            (F, Some(CLIENT_IP_HEADER)),
            (S, Some(REAL_IP_HEADER)),
            (T, None),
        ];
        const CHAIN3_CONNECTING_APART: &[ForwarderSpec] =
            &[(F, Some(REAL_IP_HEADER)), (S, None), (T, None)];
        const CHAIN3_NEAREST_USER_APART: &[ForwarderSpec] =
            &[(F, None), (S, None), (T, Some(REAL_IP_HEADER))];
        const CHAIN4: &[ForwarderSpec] = &[(F, None), (S, None), (T, None), (W, None)];
        const CHAIN5: &[ForwarderSpec] =
            &[(F, None), (S, None), (T, None), (W, None), (FIFTH, None)];
        const CHAIN6: &[ForwarderSpec] = &[
            (F, None),
            (S, None),
            (T, None),
            (W, None),
            (FIFTH, None),
            (SIXTH, None),
        ];
        const CHAIN_V6: &[ForwarderSpec] = &[("2001:db8:1::5", None), ("2001:db8:2::5", None)];
        const NOT_AN_ADDRESS_OF_THE_SERVICE: &str = "The forwarder 10.0.0.6 named \"not-an-address\" \
            in x-forwarded-for, which is not an IP address. The node takes the forwarder 10.0.0.6 \
            as the client";
        const NAMES_UNSPECIFIED_AT_STEP_2: &str = "The forwarder 10.0.0.6 named ::, an unspecified \
            address, as its client. The node takes the forwarder 10.0.0.6 as the client";
        const NAMES_LOOPBACK_AT_STEP_2: &str = "The forwarder 10.0.0.6 named 127.0.0.1, a loopback \
            address, as its client, but it does not connect over loopback itself. The node \
            takes the forwarder 10.0.0.6 as the client";
        const NO_ENTRY_LEFT_FOR_THE_SERVICE: &str = "The forwarder 10.0.0.6 found no entry left in \
            x-forwarded-for: the forwarders before it used all of them. The node takes the \
            forwarder 10.0.0.6 as the client";
        const NO_ENTRY_LEFT_FOR_THE_PROXY: &str = "The forwarder 10.0.0.5 found no entry left in \
            x-forwarded-for: the forwarders before it used all of them. The node takes the \
            forwarder 10.0.0.5 as the client";
        const SERVICE_SENT_NO_SERVICE_HEADER: &str = "The forwarder 10.0.0.6 sent no \
            x-service-client-ip header. The node takes the forwarder 10.0.0.6 as the client";
        const LOOP_ENDS_AT_THE_STEP_LIMIT: &str = "The request passes through more than 4 \
            forwarders: 10.0.0.5, 10.0.0.6, 10.0.0.5, 10.0.0.6, 10.0.0.5. The node takes the \
            forwarder 10.0.0.5 as the client";
        const LOOP_ENDS_AT_TWO_STEPS: &str = "The request passes through more than 2 forwarders: \
            10.0.0.5, 10.0.0.6, 10.0.0.5. The node takes the forwarder 10.0.0.5 as the client";
        const FIVE_FORWARDERS: &str = "The request passes through more than 4 forwarders: \
            10.0.0.5, 10.0.0.6, 10.0.0.7, 10.0.0.8, 10.0.0.9. The node takes the forwarder \
            10.0.0.9 as the client";
        const SIX_FORWARDERS: &str = "The request passes through more than 5 forwarders: \
            10.0.0.5, 10.0.0.6, 10.0.0.7, 10.0.0.8, 10.0.0.9, 10.0.0.10. The node takes the \
            forwarder 10.0.0.10 as the client";
        let deny = DefaultAction::Deny;
        let refused = Counters {
            default_deny: 1,
            blocked_at_protocol: 1,
            ..Counters::default()
        };
        let forwarder_denied = Counters {
            deny_rule: 1,
            blocked_at_protocol: 1,
            ..Counters::default()
        };
        let stopped = |reason: fn(&mut Counters)| {
            let mut counters = Counters::default();
            reason(&mut counters);
            counters
        };
        let named = Counters {
            tallies: 1,
            forwarded: 1,
            ..Counters::default()
        };
        let named_forwarder = Counters {
            forwarded: 1,
            ..Counters::default()
        };
        let charged = |counters: Counters| Counters {
            tallies: 1,
            ..counters
        };
        let no_header = |counters: &mut Counters| counters.no_header = 1;
        let not_an_address = |counters: &mut Counters| counters.not_an_address = 1;
        let not_a_user = |counters: &mut Counters| counters.not_a_user = 1;
        vec![
            // Under the default action limit.
            Row {
                name: "L1 direct client, no header",
                peer: Some(D),
                decision: Decision::LimitedAs(D),
                counters: Counters {
                    tallies: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_D),
                ..ROW
            },
            Row {
                name: "L2 forwarder names a user",
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::LimitedAs(U),
                counters: Counters {
                    tallies: 1,
                    forwarded: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_U),
                ..ROW
            },
            Row {
                name: "L2 the last of several entries and of several fields",
                fields: &[(XFF, b"203.0.113.9, 192.0.2.1"), (XFF, b"198.51.100.7")],
                decision: Decision::LimitedAs(U),
                counters: Counters {
                    tallies: 1,
                    forwarded: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_U),
                ..ROW
            },
            Row {
                name: "L2 a user with a port",
                fields: &[(XFF, b"198.51.100.7:8080")],
                decision: Decision::LimitedAs(U),
                counters: Counters {
                    tallies: 1,
                    forwarded: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_U),
                ..ROW
            },
            Row {
                name: "L3 forwarder, no header",
                decision: Decision::LimitedAs(F),
                counters: charged(stopped(no_header)),
                warnings: &[NO_HEADER],
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "L4 forwarder, not an address",
                fields: &[(XFF, b"not-an-address")],
                decision: Decision::LimitedAs(F),
                counters: charged(stopped(not_an_address)),
                warnings: &[NOT_AN_ADDRESS],
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "L4 forwarder names itself",
                fields: &[(XFF, b"10.0.0.5")],
                decision: Decision::LimitedAs(F),
                counters: charged(named_forwarder),
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "L4 forwarder names the unspecified address",
                fields: &[(XFF, b"0.0.0.0")],
                decision: Decision::LimitedAs(F),
                counters: charged(stopped(not_a_user)),
                warnings: &[NAMES_UNSPECIFIED],
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "L4 a remote forwarder names loopback",
                fields: &[(XFF, b"127.0.0.1")],
                decision: Decision::LimitedAs(F),
                counters: charged(stopped(not_a_user)),
                warnings: &[NAMES_LOOPBACK],
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "L5 selected entry not UTF-8",
                fields: &[(XFF, b"198.51.100.7, \x80")],
                decision: Decision::RefusedWithText(NOT_UTF8_TEXT),
                warnings: &[NOT_UTF8_LOG],
                ..ROW
            },
            Row {
                name: "L5 selected entry not UTF-8, dry run",
                dry_run: true,
                fields: &[(XFF, b"\x80")],
                decision: Decision::RefusedWithText(NOT_UTF8_TEXT),
                warnings: &[NOT_UTF8_LOG],
                ..ROW
            },
            Row {
                name: "L5 bytes that are not UTF-8 outside the selected entry",
                fields: &[(XFF, b"\x80, 198.51.100.7")],
                decision: Decision::LimitedAs(U),
                counters: Counters {
                    tallies: 1,
                    forwarded: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_U),
                ..ROW
            },
            Row {
                name: "L6 direct client, header ignored",
                peer: Some(D),
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::LimitedAs(D),
                counters: Counters {
                    tallies: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_D),
                ..ROW
            },
            Row {
                name: "L7 no peer address",
                peer: None,
                decision: Decision::RefusedWithText(NO_PEER_TEXT),
                ..ROW
            },
            // Under the default action deny.
            Row {
                name: "Y1 direct client",
                default: deny,
                peer: Some(D),
                decision: Decision::Refused,
                counters: refused,
                ..ROW
            },
            Row {
                name: "Y2 forwarder names a user",
                default: deny,
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::Refused,
                counters: Counters {
                    forwarded: 1,
                    ..refused
                },
                ..ROW
            },
            Row {
                name: "Y2 forwarder names a user that an allow rule serves",
                default: deny,
                allow: &[U],
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::AllowedAs(U),
                counters: Counters {
                    forwarded: 1,
                    allow_rule: 1,
                    ..Counters::default()
                },
                ..ROW
            },
            Row {
                name: "Y3 forwarder, no header",
                default: deny,
                decision: Decision::Refused,
                counters: Counters {
                    no_header: 1,
                    ..refused
                },
                warnings: &[NO_HEADER],
                ..ROW
            },
            Row {
                name: "Y3 forwarder, no header, allow rule for the forwarder",
                default: deny,
                allow: &[F],
                decision: Decision::AllowedAs(F),
                counters: Counters {
                    no_header: 1,
                    allow_rule: 1,
                    ..Counters::default()
                },
                warnings: &[NO_HEADER],
                ..ROW
            },
            Row {
                name: "Y4 forwarder, bad header",
                default: deny,
                fields: &[(XFF, b"not-an-address")],
                decision: Decision::Refused,
                counters: Counters {
                    not_an_address: 1,
                    ..refused
                },
                warnings: &[NOT_AN_ADDRESS],
                ..ROW
            },
            Row {
                name: "Y5 selected entry not UTF-8",
                default: deny,
                fields: &[(XFF, b"\x80")],
                decision: Decision::RefusedWithText(NOT_UTF8_TEXT),
                warnings: &[NOT_UTF8_LOG],
                ..ROW
            },
            Row {
                name: "Y6 direct client with the header",
                default: deny,
                peer: Some(D),
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::Refused,
                counters: refused,
                ..ROW
            },
            Row {
                name: "Y7 no peer address",
                default: deny,
                peer: None,
                decision: Decision::RefusedWithText(NO_PEER_TEXT),
                ..ROW
            },
            // Rules.
            Row {
                name: "R1 deny rule for the forwarder, a user",
                deny: &[F],
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::Refused,
                counters: forwarder_denied,
                ..ROW
            },
            Row {
                name: "R1 deny rule for the forwarder, no header",
                deny: &[F],
                decision: Decision::Refused,
                counters: Counters {
                    no_header: 1,
                    ..forwarder_denied
                },
                warnings: &[NO_HEADER],
                ..ROW
            },
            Row {
                name: "R1 deny rule for the forwarder, bad header",
                deny: &[F],
                fields: &[(XFF, b"not-an-address")],
                decision: Decision::Refused,
                counters: Counters {
                    not_an_address: 1,
                    ..forwarder_denied
                },
                warnings: &[NOT_AN_ADDRESS],
                ..ROW
            },
            Row {
                name: "R1 deny rule for the forwarder, default deny",
                default: deny,
                deny: &[F],
                decision: Decision::Refused,
                counters: Counters {
                    no_header: 1,
                    ..forwarder_denied
                },
                warnings: &[NO_HEADER],
                ..ROW
            },
            Row {
                name: "R2 allow rule before a wider deny rule keeps the forwarder served",
                allow: &[F],
                deny: &["10.0.0.0/8"],
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::LimitedAs(U),
                counters: Counters {
                    tallies: 1,
                    forwarded: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_U),
                ..ROW
            },
            Row {
                name: "R2 allow rule for the forwarder serves its request with no header",
                allow: &[F],
                decision: Decision::AllowedAs(F),
                counters: Counters {
                    no_header: 1,
                    allow_rule: 1,
                    ..Counters::default()
                },
                warnings: &[NO_HEADER],
                ..ROW
            },
            Row {
                name: "R3 allow rule for the user",
                allow: &[U],
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::AllowedAs(U),
                counters: Counters {
                    forwarded: 1,
                    allow_rule: 1,
                    ..Counters::default()
                },
                ..ROW
            },
            // Dry run counts what it would refuse and serves the request.
            Row {
                name: "Y1 under dry run",
                default: deny,
                dry_run: true,
                peer: Some(D),
                decision: Decision::AllowedAs(D),
                counters: Counters {
                    dry_run_default_deny: 1,
                    ..Counters::default()
                },
                ..ROW
            },
            Row {
                name: "Y2 under dry run",
                default: deny,
                dry_run: true,
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::AllowedAs(U),
                counters: Counters {
                    forwarded: 1,
                    dry_run_default_deny: 1,
                    ..Counters::default()
                },
                ..ROW
            },
            Row {
                name: "Y3 under dry run",
                default: deny,
                dry_run: true,
                decision: Decision::AllowedAs(F),
                counters: Counters {
                    dry_run_default_deny: 1,
                    ..stopped(no_header)
                },
                warnings: &[NO_HEADER],
                ..ROW
            },
            Row {
                name: "Y4 under dry run",
                default: deny,
                dry_run: true,
                fields: &[(XFF, b"not-an-address")],
                decision: Decision::AllowedAs(F),
                counters: Counters {
                    dry_run_default_deny: 1,
                    ..stopped(not_an_address)
                },
                warnings: &[NOT_AN_ADDRESS],
                ..ROW
            },
            Row {
                name: "R1 under dry run",
                dry_run: true,
                deny: &[F],
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::AllowedAs(U),
                counters: Counters {
                    forwarded: 1,
                    dry_run_deny_rule: 1,
                    ..Counters::default()
                },
                ..ROW
            },
            Row {
                name: "R1 under dry run, no header",
                dry_run: true,
                deny: &[F],
                decision: Decision::AllowedAs(F),
                counters: Counters {
                    dry_run_deny_rule: 1,
                    ..stopped(no_header)
                },
                warnings: &[NO_HEADER],
                ..ROW
            },
            // A forwarder that names its header, with two hops.
            Row {
                name: "N1 the header of the entry, the last entry",
                forwarders: &[(F, Some("x-iota-client-ip"))],
                fields: &[
                    ("x-iota-client-ip", b"192.0.2.1, 198.51.100.7"),
                    (XFF, b"203.0.113.50"),
                ],
                decision: Decision::LimitedAs(U),
                counters: Counters {
                    tallies: 1,
                    forwarded: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_U),
                ..ROW
            },
            Row {
                name: "N2 only the default header is there",
                forwarders: &[(F, Some("x-iota-client-ip"))],
                fields: &[(XFF, b"198.51.100.7, 192.0.2.1")],
                decision: Decision::LimitedAs(F),
                counters: charged(stopped(no_header)),
                warnings: &[NO_HEADER_CUSTOM],
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            // An IPv4 address in its IPv6-mapped form is the IPv4 client.
            Row {
                name: "M1 a mapped forwarder names a mapped user",
                peer: Some("::ffff:10.0.0.5"),
                fields: &[(XFF, b"::ffff:198.51.100.7")],
                decision: Decision::LimitedAs(U),
                counters: Counters {
                    tallies: 1,
                    forwarded: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_U),
                ..ROW
            },
            Row {
                name: "M2 a mapped direct client",
                peer: Some("::ffff:203.0.113.9"),
                decision: Decision::LimitedAs(D),
                counters: Counters {
                    tallies: 1,
                    ..Counters::default()
                },
                block_line: Some(BLOCK_LINE_OF_D),
                ..ROW
            },
            // A forwarder that names itself is the client, and needs an allow
            // rule under the default action deny.
            Row {
                name: "Y8 forwarder names itself under deny",
                default: deny,
                fields: &[(XFF, b"10.0.0.5")],
                decision: Decision::Refused,
                counters: Counters {
                    forwarded: 1,
                    ..refused
                },
                ..ROW
            },
            Row {
                name: "Y8 forwarder names itself under deny, allow rule for the forwarder",
                default: deny,
                allow: &[F],
                fields: &[(XFF, b"10.0.0.5")],
                decision: Decision::AllowedAs(F),
                counters: Counters {
                    forwarded: 1,
                    allow_rule: 1,
                    ..Counters::default()
                },
                ..ROW
            },
            // A listed forwarder that a forwarder selects is the next step.
            Row {
                name: "C1 a service behind the proxy, the same header",
                forwarders: CHAIN,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C1 an address of the same network as the forwarder is the next step",
                forwarders: &[("10.0.0.0/24", None)],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: "10.0.0.0/24",
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C1 a user inside a listed network names another user",
                forwarders: &[(F, None), ("10.0.1.0/24", None)],
                fields: &[(XFF, b"198.51.100.7, 10.0.1.9")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: "10.0.1.0/24",
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C1 the selected entry has a port",
                forwarders: CHAIN,
                fields: &[(XFF, b"198.51.100.7:8080, 10.0.0.6:443")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            // A forwarder that names itself is the client.
            Row {
                name: "C2 the service names itself",
                forwarders: CHAIN,
                fields: &[(XFF, b"10.0.0.6, 10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(named_forwarder),
                counted_for: S,
                max_hops: 2,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            Row {
                name: "C2 the service on the host of the proxy names its user",
                fields: &[(XFF, b"198.51.100.7, 10.0.0.5")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C2 the service on the host of the proxy sends its own request",
                fields: &[(XFF, b"10.0.0.5, 10.0.0.5")],
                decision: Decision::LimitedAs(F),
                counters: charged(named_forwarder),
                max_hops: 2,
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "C2 a network entry names its own address",
                forwarders: &[("10.0.0.0/24", None)],
                peer: Some(S),
                fields: &[(XFF, b"10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(named_forwarder),
                counted_for: "10.0.0.0/24",
                block_warning: Some(BLOCKED_NETWORK_ENTRY),
                ..ROW
            },
            // A client of the proxy that writes entries of its own.
            Row {
                name: "C3 a public client of the proxy",
                forwarders: CHAIN,
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C3 the client writes the address of the service",
                forwarders: CHAIN,
                fields: &[(XFF, b"10.0.0.6, 203.0.113.9")],
                decision: Decision::LimitedAs(D),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_D),
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C3 the client writes the proxy, the service and a victim",
                forwarders: CHAIN,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.5, 10.0.0.6, 203.0.113.9")],
                decision: Decision::LimitedAs(D),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_D),
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C3 the client writes an address that an allow rule serves",
                forwarders: CHAIN,
                allow: &[U],
                fields: &[(XFF, b"198.51.100.7, 203.0.113.9")],
                decision: Decision::LimitedAs(D),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_D),
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C3 the client writes a second field",
                forwarders: CHAIN,
                fields: &[(XFF, b"10.0.0.6"), (XFF, b"203.0.113.9")],
                decision: Decision::LimitedAs(D),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_D),
                max_hops: 2,
                ..ROW
            },
            // The entries of an earlier step are not read again.
            Row {
                name: "C4 a header with one value serves one forwarder: the second is the client",
                forwarders: CHAIN,
                fields: &[(XFF, b"10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(Counters {
                    too_few_entries: 1,
                    ..stopped(|_| ())
                }),
                warnings: &[NO_ENTRY_LEFT_FOR_THE_SERVICE],
                counted_for: S,
                max_hops: 2,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            Row {
                name: "C4 only the header of the service is there",
                forwarders: &[(F, None), (S, Some(SERVICE_HEADER))],
                fields: &[(SERVICE_HEADER, b"198.51.100.7")],
                decision: Decision::LimitedAs(F),
                counters: charged(stopped(no_header)),
                warnings: &[NO_HEADER],
                max_hops: 2,
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "C4 an unusable entry at step 2, not an address",
                forwarders: CHAIN,
                fields: &[(XFF, b"not-an-address, 10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(stopped(not_an_address)),
                warnings: &[NOT_AN_ADDRESS_OF_THE_SERVICE],
                counted_for: S,
                max_hops: 2,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            Row {
                name: "C4 an unusable entry at step 2, unspecified",
                forwarders: CHAIN,
                fields: &[(XFF, b"::, 10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(stopped(not_a_user)),
                warnings: &[NAMES_UNSPECIFIED_AT_STEP_2],
                counted_for: S,
                max_hops: 2,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            Row {
                name: "C4 an unusable entry at step 2, loopback of a remote service",
                forwarders: CHAIN,
                fields: &[(XFF, b"127.0.0.1, 10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(stopped(not_a_user)),
                warnings: &[NAMES_LOOPBACK_AT_STEP_2],
                counted_for: S,
                max_hops: 2,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            Row {
                name: "C4 a remote forwarder names a loopback address that is listed",
                forwarders: &[(F, None), ("127.0.0.1", None)],
                fields: &[(XFF, b"127.0.0.1")],
                decision: Decision::LimitedAs(F),
                counters: charged(stopped(not_a_user)),
                warnings: &[NAMES_LOOPBACK],
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "C4 a loopback forwarder names a loopback user",
                forwarders: &[("127.0.0.1", None)],
                peer: Some("127.0.0.1"),
                fields: &[(XFF, b"127.0.0.2")],
                decision: Decision::LimitedAs("127.0.0.2"),
                counters: named,
                block_line: Some("client_blocked client=127.0.0.2 reason=spam ttl_secs=120"),
                counted_for: "127.0.0.1",
                ..ROW
            },
            Row {
                name: "C5 an entry that is not UTF-8 at step 2",
                forwarders: CHAIN,
                fields: &[(XFF, b"\x80, 10.0.0.6")],
                decision: Decision::RefusedWithText(NOT_UTF8_TEXT),
                warnings: &[NOT_UTF8_LOG_OF_THE_SERVICE],
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C5 bytes that are not UTF-8 before the entries that the steps select",
                forwarders: CHAIN,
                fields: &[(XFF, b"\x80, 198.51.100.7, 10.0.0.6")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            // A loop ends with no client.
            Row {
                name: "C6 A names B names A, the entries end at A",
                forwarders: CHAIN,
                fields: &[(XFF, b"10.0.0.5, 10.0.0.6")],
                decision: Decision::LimitedAs(F),
                counters: charged(Counters {
                    too_few_entries: 1,
                    ..stopped(|_| ())
                }),
                warnings: &[NO_ENTRY_LEFT_FOR_THE_PROXY],
                counted_for: F,
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "C6 A names B names A, max-hops 2 ends at A",
                forwarders: CHAIN,
                fields: &[(XFF, b"10.0.0.5, 10.0.0.6")],
                decision: Decision::LimitedAs(F),
                counters: charged(Counters {
                    too_many_forwarders: 1,
                    ..stopped(|_| ())
                }),
                warnings: &[LOOP_ENDS_AT_TWO_STEPS],
                counted_for: F,
                max_hops: 2,
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "C6 A names B names A, ends at the step limit",
                fields: &[(XFF, b"10.0.0.6, 10.0.0.5, 10.0.0.6, 10.0.0.5, 10.0.0.6")],
                forwarders: CHAIN,
                decision: Decision::LimitedAs(F),
                counters: charged(Counters {
                    too_many_forwarders: 1,
                    ..stopped(|_| ())
                }),
                warnings: &[LOOP_ENDS_AT_THE_STEP_LIMIT],
                counted_for: F,
                max_hops: 4,
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            // The step limit.
            Row {
                name: "C7 four steps pass",
                forwarders: CHAIN4,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.8, 10.0.0.7, 10.0.0.6")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: W,
                max_hops: 4,
                ..ROW
            },
            Row {
                name: "C7 the last value that max-hops reaches is the client",
                forwarders: CHAIN5,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.9, 10.0.0.8, 10.0.0.7, 10.0.0.6")],
                decision: Decision::LimitedAs(FIFTH),
                counters: charged(Counters {
                    too_many_forwarders: 1,
                    ..stopped(|_| ())
                }),
                warnings: &[FIVE_FORWARDERS],
                counted_for: FIFTH,
                max_hops: 4,
                block_warning: Some(BLOCKED_FIFTH),
                ..ROW
            },
            // An inner forwarder reads its own header. The walk stops at it if that
            // header holds no value.
            Row {
                name: "C9 an inner forwarder reads its own header, which holds no value",
                forwarders: &[(F, None), (S, Some(SERVICE_HEADER))],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(stopped(no_header)),
                warnings: &[SERVICE_SENT_NO_SERVICE_HEADER],
                counted_for: S,
                max_hops: 2,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            Row {
                name: "C9 an inner forwarder reads its own header",
                forwarders: &[(F, None), (S, Some(SERVICE_HEADER))],
                fields: &[(XFF, b"10.0.0.6"), (SERVICE_HEADER, b"198.51.100.7")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C9 a chain through two header names, with the cursor of the first continuing",
                forwarders: CHAIN3_TWO_HEADERS,
                fields: &[
                    (XFF, b"198.51.100.7, 10.0.0.6"),
                    (REAL_IP_HEADER, b"10.0.0.7"),
                ],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: T,
                ..ROW
            },
            // Three forwarders: the user passes through T, S and F, which connects. The
            // user writes a victim and a listed forwarder at the left of each header.
            Row {
                name: "C10 three forwarders, all on one header",
                forwarders: CHAIN3,
                fields: &[(
                    XFF,
                    b"198.51.100.66, 10.0.0.5, 198.51.100.7, 10.0.0.7, 10.0.0.6",
                )],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: T,
                ..ROW
            },
            Row {
                name: "C10 three forwarders, each on its own header",
                forwarders: CHAIN3_THREE_HEADERS,
                fields: &[
                    (XFF, b"198.51.100.66, 10.0.0.5, 198.51.100.7"),
                    (REAL_IP_HEADER, b"198.51.100.66, 10.0.0.5, 10.0.0.7"),
                    (CLIENT_IP_HEADER, b"198.51.100.66, 10.0.0.5, 10.0.0.6"),
                ],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: T,
                ..ROW
            },
            Row {
                name: "C10 three forwarders, the two nearest the user on one header, the connecting one on another",
                forwarders: CHAIN3_CONNECTING_APART,
                fields: &[
                    (XFF, b"198.51.100.66, 10.0.0.5, 198.51.100.7, 10.0.0.7"),
                    (REAL_IP_HEADER, b"198.51.100.66, 10.0.0.5, 10.0.0.6"),
                ],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: T,
                ..ROW
            },
            Row {
                name: "C10 three forwarders, the nearest the user and the connecting one on one header, the middle one on another",
                forwarders: CHAIN3_TWO_HEADERS,
                fields: &[
                    (XFF, b"198.51.100.66, 10.0.0.5, 198.51.100.7, 10.0.0.6"),
                    (REAL_IP_HEADER, b"198.51.100.66, 10.0.0.5, 10.0.0.7"),
                ],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: T,
                ..ROW
            },
            Row {
                name: "C10 three forwarders, the two nearest the node on one header, the nearest the user on another",
                forwarders: CHAIN3_NEAREST_USER_APART,
                fields: &[
                    (XFF, b"198.51.100.66, 10.0.0.5, 10.0.0.7, 10.0.0.6"),
                    (REAL_IP_HEADER, b"198.51.100.66, 10.0.0.5, 198.51.100.7"),
                ],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: T,
                ..ROW
            },
            // `max-hops`: the most listed forwarders that the walk passes.
            Row {
                name: "X1 max-hops 1: the service behind the proxy is the last value reached",
                forwarders: CHAIN,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::LimitedAs(S),
                max_hops: 1,
                counters: charged(Counters {
                    too_many_forwarders: 1,
                    ..stopped(|_| ())
                }),
                warnings: &[ONE_FORWARDER_ALLOWED],
                counted_for: S,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            Row {
                name: "X1 max-hops 1: a public client of the proxy is the client",
                forwarders: CHAIN,
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                max_hops: 1,
                ..ROW
            },
            Row {
                name: "X2 max-hops 3: three forwarders pass",
                forwarders: CHAIN4,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.7, 10.0.0.6")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: T,
                max_hops: 3,
                ..ROW
            },
            Row {
                name: "X2 max-hops 2: the third forwarder is the last value reached",
                forwarders: CHAIN4,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.7, 10.0.0.6")],
                decision: Decision::LimitedAs(T),
                counters: charged(Counters {
                    too_many_forwarders: 1,
                    ..stopped(|_| ())
                }),
                warnings: &[TWO_FORWARDERS_ALLOWED],
                counted_for: T,
                max_hops: 2,
                block_warning: Some(BLOCKED_T),
                ..ROW
            },
            Row {
                name: "X3 the default max-hops 5: five steps reach the user",
                forwarders: CHAIN5,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.9, 10.0.0.8, 10.0.0.7, 10.0.0.6")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: FIFTH,
                ..ROW
            },
            Row {
                name: "X3 the default max-hops 5: the sixth forwarder is the last value reached",
                forwarders: CHAIN6,
                fields: &[(
                    XFF,
                    b"198.51.100.7, 10.0.0.10, 10.0.0.9, 10.0.0.8, 10.0.0.7, 10.0.0.6",
                )],
                decision: Decision::LimitedAs(SIXTH),
                counters: charged(Counters {
                    too_many_forwarders: 1,
                    ..stopped(|_| ())
                }),
                warnings: &[SIX_FORWARDERS],
                counted_for: SIXTH,
                block_warning: Some(BLOCKED_SIXTH),
                ..ROW
            },
            // A deny rule for any forwarder of the chain refuses the request.
            Row {
                name: "C8 deny rule for the service",
                forwarders: CHAIN,
                deny: &[S],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::Refused,
                counters: forwarder_denied,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C8 deny rule for the service, under dry run",
                forwarders: CHAIN,
                dry_run: true,
                deny: &[S],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::AllowedAs(U),
                counters: Counters {
                    dry_run_deny_rule: 1,
                    ..named_forwarder
                },
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C8 deny rule for the proxy and the service, under dry run",
                forwarders: CHAIN,
                dry_run: true,
                deny: &[F, S],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::AllowedAs(U),
                counters: Counters {
                    dry_run_deny_rule: 1,
                    ..named_forwarder
                },
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C8 deny rule for the service, the proxy has an allow rule",
                forwarders: CHAIN,
                allow: &[F],
                deny: &[S],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::Refused,
                counters: forwarder_denied,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C8 deny rule for the service, the service sends no usable header",
                forwarders: CHAIN,
                deny: &[S],
                fields: &[(XFF, b"not-an-address, 10.0.0.6")],
                decision: Decision::Refused,
                counters: Counters {
                    not_an_address: 1,
                    ..forwarder_denied
                },
                warnings: &[NOT_AN_ADDRESS_OF_THE_SERVICE],
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C8 deny rule for the address where the step limit stopped the walk",
                forwarders: CHAIN5,
                deny: &[FIFTH],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.9, 10.0.0.8, 10.0.0.7, 10.0.0.6")],
                decision: Decision::Refused,
                counters: Counters {
                    too_many_forwarders: 1,
                    ..forwarder_denied
                },
                warnings: &[FIVE_FORWARDERS],
                counted_for: FIFTH,
                max_hops: 4,
                ..ROW
            },
            Row {
                name: "C8 deny rule for the address where max-hops stopped the walk",
                forwarders: CHAIN,
                deny: &[S],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::Refused,
                counters: Counters {
                    too_many_forwarders: 1,
                    ..forwarder_denied
                },
                warnings: &[ONE_FORWARDER_ALLOWED],
                counted_for: S,
                max_hops: 1,
                ..ROW
            },
            Row {
                name: "C8 deny rule for an address that is no forwarder of the chain",
                forwarders: CHAIN,
                deny: &[S],
                fields: &[(XFF, b"10.0.0.6, 203.0.113.9")],
                decision: Decision::LimitedAs(D),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_D),
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C8 allow rules for both forwarders before a wider deny rule",
                forwarders: CHAIN,
                allow: &[F, S],
                deny: &["10.0.0.0/8"],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "C8 a wider deny rule for the service only",
                forwarders: &[(F, None), ("10.1.0.6", None)],
                deny: &["10.1.0.0/16"],
                fields: &[(XFF, b"198.51.100.7, 10.1.0.6")],
                decision: Decision::Refused,
                counters: forwarder_denied,
                max_hops: 2,
                ..ROW
            },
            // Default action deny for the user of a chain.
            Row {
                name: "Y9 a user behind a service under deny",
                forwarders: CHAIN,
                default: deny,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::Refused,
                counters: Counters {
                    forwarded: 1,
                    ..refused
                },
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "Y9 a user behind a service under deny, allow rule for the user",
                forwarders: CHAIN,
                default: deny,
                allow: &[U],
                fields: &[(XFF, b"198.51.100.7, 10.0.0.6")],
                decision: Decision::AllowedAs(U),
                counters: Counters {
                    forwarded: 1,
                    allow_rule: 1,
                    ..Counters::default()
                },
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            // An IPv4 address in its IPv6-mapped form, in a chain.
            Row {
                name: "M3 a mapped chain",
                forwarders: CHAIN,
                peer: Some("::ffff:10.0.0.5"),
                fields: &[(XFF, b"::ffff:198.51.100.7, ::ffff:10.0.0.6")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "M3 a mapped forwarder names itself in the IPv4 form",
                forwarders: CHAIN,
                peer: Some("::ffff:10.0.0.5"),
                fields: &[(XFF, b"10.0.0.5")],
                decision: Decision::LimitedAs(F),
                counters: charged(named_forwarder),
                max_hops: 2,
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            Row {
                name: "M3 a forwarder names itself in the mapped form",
                forwarders: CHAIN,
                fields: &[(XFF, b"::ffff:10.0.0.5")],
                decision: Decision::LimitedAs(F),
                counters: charged(named_forwarder),
                max_hops: 2,
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            // Forwarders that connect over IPv6 and share their prefix with a
            // direct client.
            Row {
                name: "H1 a direct client in the prefix of the first forwarder",
                forwarders: CHAIN_V6,
                peer: Some("2001:db8:1::99"),
                decision: Decision::LimitedAs("2001:db8:1::99"),
                counters: Counters {
                    tallies: 1,
                    ..Counters::default()
                },
                block_warning: Some(BLOCKED_PREFIX_1),
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "H1 a direct client in the prefix of the second forwarder",
                forwarders: CHAIN_V6,
                peer: Some("2001:db8:2::99"),
                decision: Decision::LimitedAs("2001:db8:2::99"),
                counters: Counters {
                    tallies: 1,
                    ..Counters::default()
                },
                block_warning: Some(BLOCKED_PREFIX_2),
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "H2 a service behind a proxy, both over IPv6",
                forwarders: CHAIN_V6,
                peer: Some("2001:db8:1::5"),
                fields: &[(XFF, b"198.51.100.7, 2001:db8:2::5")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: "2001:db8:2::5",
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "H2 the service names a user in its own prefix",
                forwarders: CHAIN_V6,
                peer: Some("2001:db8:1::5"),
                fields: &[(XFF, b"2001:db8:2::77, 2001:db8:2::5")],
                decision: Decision::LimitedAs("2001:db8:2::77"),
                counters: named,
                block_warning: Some(BLOCKED_PREFIX_2),
                counted_for: "2001:db8:2::5",
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "H2 the forwarder names itself over IPv6",
                forwarders: CHAIN_V6,
                peer: Some("2001:db8:1::5"),
                fields: &[(XFF, b"2001:db8:1::5")],
                decision: Decision::LimitedAs("2001:db8:1::5"),
                counters: charged(named_forwarder),
                counted_for: "2001:db8:1::5",
                max_hops: 2,
                block_warning: Some(BLOCKED_PREFIX_1),
                ..ROW
            },
            // The rules and the default action decide for the forwarder where the
            // walk stopped, not for the first one of the chain.
            Row {
                name: "A1 default deny, an allow rule for the proxy only, the service behind it sends no header",
                default: deny,
                allow: &[F],
                forwarders: CHAIN,
                fields: &[(XFF, b"10.0.0.6")],
                decision: Decision::Refused,
                counters: Counters {
                    too_few_entries: 1,
                    ..refused
                },
                warnings: &[NO_ENTRY_LEFT_FOR_THE_SERVICE],
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "A1 default deny, an allow rule for the service, the service sends no header",
                default: deny,
                allow: &[S],
                forwarders: CHAIN,
                fields: &[(XFF, b"10.0.0.6")],
                decision: Decision::AllowedAs(S),
                counters: Counters {
                    too_few_entries: 1,
                    allow_rule: 1,
                    ..Counters::default()
                },
                warnings: &[NO_ENTRY_LEFT_FOR_THE_SERVICE],
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "A1 default deny, a deny rule for the proxy, an allow rule for the service",
                default: deny,
                allow: &[S],
                deny: &[F],
                forwarders: CHAIN,
                fields: &[(XFF, b"10.0.0.6")],
                decision: Decision::Refused,
                counters: Counters {
                    too_few_entries: 1,
                    ..forwarder_denied
                },
                warnings: &[NO_ENTRY_LEFT_FOR_THE_SERVICE],
                counted_for: S,
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "A1 default deny, an allow rule for the proxy only, the fifth forwarder is the last value reached",
                default: deny,
                allow: &[F],
                forwarders: CHAIN5,
                fields: &[(XFF, b"198.51.100.7, 10.0.0.9, 10.0.0.8, 10.0.0.7, 10.0.0.6")],
                decision: Decision::Refused,
                counters: Counters {
                    too_many_forwarders: 1,
                    ..refused
                },
                warnings: &[FIVE_FORWARDERS],
                counted_for: FIFTH,
                max_hops: 4,
                ..ROW
            },
            // A local proxy on loopback and a remote service: the loopback
            // address that the service names is no user, whatever connects.
            Row {
                name: "A2 a local proxy and a remote service, the service names 127.0.0.1",
                forwarders: &[("127.0.0.1", None), (S, None)],
                peer: Some("127.0.0.1"),
                fields: &[(XFF, b"127.0.0.1, 10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(stopped(not_a_user)),
                warnings: &[NAMES_LOOPBACK_AT_STEP_2],
                counted_for: S,
                max_hops: 2,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            Row {
                name: "A2 a local proxy and a remote service, the service names ::1",
                forwarders: &[("127.0.0.1", None), (S, None)],
                peer: Some("127.0.0.1"),
                fields: &[(XFF, b"::1, 10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(stopped(not_a_user)),
                warnings: &[
                    "The forwarder 10.0.0.6 named ::1, a loopback address, as its \
                    client, but it does not connect over loopback itself. The node takes the \
                    forwarder 10.0.0.6 as the client",
                ],
                counted_for: S,
                max_hops: 2,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            Row {
                name: "A2 a local proxy and a remote service, the service names ::ffff:127.0.0.1",
                forwarders: &[("127.0.0.1", None), (S, None)],
                peer: Some("127.0.0.1"),
                fields: &[(XFF, b"::ffff:127.0.0.1, 10.0.0.6")],
                decision: Decision::LimitedAs(S),
                counters: charged(stopped(not_a_user)),
                warnings: &[NAMES_LOOPBACK_AT_STEP_2],
                counted_for: S,
                max_hops: 2,
                block_warning: Some(BLOCKED_S),
                ..ROW
            },
            // The header name of the forwarder is in the refusal and the
            // warning.
            Row {
                name: "A3 selected entry not UTF-8 in another header",
                forwarders: &[(F, Some(CLIENT_IP_HEADER))],
                fields: &[(CLIENT_IP_HEADER, b"198.51.100.7, \x80")],
                decision: Decision::RefusedWithText(
                    "The cf-connecting-ip entry this node selects is not valid UTF-8.",
                ),
                warnings: &[
                    "The forwarder 10.0.0.5 sent an entry in cf-connecting-ip that is \
                    not valid UTF-8. The node refuses the request",
                ],
                ..ROW
            },
            Row {
                name: "A3 unusable entry in another header",
                forwarders: &[(F, Some(CLIENT_IP_HEADER))],
                fields: &[(CLIENT_IP_HEADER, b"not-an-address")],
                decision: Decision::LimitedAs(F),
                counters: charged(stopped(not_an_address)),
                warnings: &["The forwarder 10.0.0.5 named \"not-an-address\" in \
                    cf-connecting-ip, which is not an IP address. The node takes the forwarder \
                    10.0.0.5 as the client"],
                block_warning: Some(BLOCKED_F),
                ..ROW
            },
            // A member of a listed network that names another member as its
            // last entry is not "itself": the other member is the next step.
            Row {
                name: "A4 a network entry names another member of the same entry",
                forwarders: &[("10.0.0.0/24", None)],
                peer: Some(S),
                fields: &[(XFF, b"10.0.0.7")],
                decision: Decision::LimitedAs(T),
                counters: charged(stopped(|counters| counters.too_few_entries = 1)),
                warnings: &[
                    "The forwarder 10.0.0.7 found no entry left in x-forwarded-for: the \
                    forwarders before it used all of them. The node takes the forwarder \
                    10.0.0.7 as the client",
                ],
                counted_for: "10.0.0.0/24",
                max_hops: 5,
                block_warning: Some(BLOCKED_MEMBER_7),
                ..ROW
            },
            // Cloudflare ranges read `cf-connecting-ip`, and Traefik behind
            // them reads `x-forwarded-for`.
            Row {
                name: "A5 Cloudflare, then Traefik: the visitor",
                forwarders: &[("103.21.244.0/22", Some(CLIENT_IP_HEADER)), (F, None)],
                fields: &[
                    (XFF, b"198.51.100.7, 103.21.244.7"),
                    (CLIENT_IP_HEADER, b"198.51.100.7"),
                ],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: "103.21.244.0/22",
                max_hops: 2,
                ..ROW
            },
            Row {
                name: "A5 a client that reaches Traefik directly and writes cf-connecting-ip is the client by its own address",
                forwarders: &[("103.21.244.0/22", Some(CLIENT_IP_HEADER)), (F, None)],
                fields: &[(XFF, b"198.51.100.9"), (CLIENT_IP_HEADER, b"198.51.100.7")],
                decision: Decision::LimitedAs("198.51.100.9"),
                counters: named,
                block_line: Some("client_blocked client=198.51.100.9 reason=spam ttl_secs=120"),
                counted_for: F,
                max_hops: 2,
                ..ROW
            },
            // A proxy that passes the header of its client on, instead of
            // appending to it: the client names any user, also one that an
            // allow rule serves.
            Row {
                name: "A6 a proxy that passes the header of its client on: the client names another address",
                default: deny,
                allow: &[D],
                fields: &[(XFF, b"203.0.113.9")],
                decision: Decision::AllowedAs(D),
                counters: Counters {
                    forwarded: 1,
                    allow_rule: 1,
                    ..Counters::default()
                },
                ..ROW
            },
            // A key of 56 bits that holds a forwarder outside its first 64 bits.
            Row {
                name: "A8 a neighbour in the 56-bit key of a forwarder",
                forwarders: &[("2001:db8:1:7f::5", None)],
                ipv6_prefix_len: 56,
                peer: Some("2001:db8:1:5::1"),
                decision: Decision::LimitedAs("2001:db8:1:5::1"),
                counters: Counters {
                    tallies: 1,
                    ..Counters::default()
                },
                block_warning: Some(BLOCKED_PREFIX_56),
                ..ROW
            },
            Row {
                name: "A8 the forwarder in its 56-bit key sends its own request",
                forwarders: &[("2001:db8:1:7f::5", None)],
                ipv6_prefix_len: 56,
                peer: Some("2001:db8:1:7f::5"),
                decision: Decision::LimitedAs("2001:db8:1:7f::5"),
                counters: charged(stopped(no_header)),
                warnings: &[
                    "The forwarder 2001:db8:1:7f::5 sent no x-forwarded-for header. The \
                    node takes the forwarder 2001:db8:1:7f::5 as the client",
                ],
                counted_for: "2001:db8:1:7f::5",
                block_warning: Some(BLOCKED_PREFIX_56),
                ..ROW
            },
            Row {
                name: "A8 a 56-bit key with no forwarder in it",
                forwarders: &[("2001:db8:1:7f::5", None)],
                ipv6_prefix_len: 56,
                peer: Some("2001:db8:2:5::1"),
                decision: Decision::LimitedAs("2001:db8:2:5::1"),
                counters: Counters {
                    tallies: 1,
                    ..Counters::default()
                },
                block_line: Some("client_blocked client=2001:db8:2::/56 reason=spam ttl_secs=120"),
                ..ROW
            },
            // The key of an IPv6 forwarder is its prefix: a user that it names
            // inside the same prefix is the same client for the blocklist.
            Row {
                name: "E2 a forwarder names a user inside its own IPv6 prefix",
                forwarders: &[("2001:db8:1::5", None)],
                peer: Some("2001:db8:1::5"),
                fields: &[(XFF, b"2001:db8:1::77")],
                decision: Decision::LimitedAs("2001:db8:1::77"),
                counters: named,
                counted_for: "2001:db8:1::5",
                block_warning: Some(BLOCKED_PREFIX_1),
                ..ROW
            },
            // A host inside a listed IPv6 network that is no proxy is trusted
            // as a forwarder.
            Row {
                name: "A7 a host inside a listed IPv6 network names any user",
                forwarders: &[("2001:db8:1::/64", None)],
                peer: Some("2001:db8:1::99"),
                fields: &[(XFF, b"198.51.100.7")],
                decision: Decision::LimitedAs(U),
                counters: named,
                block_line: Some(BLOCK_LINE_OF_U),
                counted_for: "2001:db8:1::/64",
                ..ROW
            },
        ]
    }

    /// The goal that every row of [`goal_rows`] asserts for a request: the
    /// decision and the whole text of a refusal, the client, the gas that the
    /// request reserves, each counter, the warnings, and the block line of one
    /// breach of the charged key. The expected values are those that the
    /// client and the operator must see, not those of the implementation.
    fn controller_of_row(row: &Row, dry_run: bool) -> TrafficController {
        let mut policy_config = policy_config(dry_run, PolicyKind::Spam);
        policy_config.ipv6_prefix_len = row.ipv6_prefix_len;
        policy_config.access_rules = AccessRules {
            rules: rules_in_a_valid_order(row.allow, row.deny),
            default: row.default,
            forwarders: row
                .forwarders
                .iter()
                .map(|(network, header)| Forwarder {
                    network: network.to_string(),
                    header: header.map(|name| ForwarderHeader {
                        name: name.to_string(),
                    }),
                })
                .collect(),
            max_hops: row.max_hops,
        };
        policy_config.simulation_gas_limit = Some(SimulationGasLimitConfig {
            gas_per_sec: 1,
            burst_gas: 100,
        });
        let controller = TrafficController::init_for_test(policy_config);
        controller.set_max_simulation_computation(100);
        controller
    }

    fn assert_the_goal_of_a_row(row: &Row) {
        let controller = controller_of_row(row, row.dry_run);
        let peer = row.peer.map(|peer| peer.parse::<IpAddr>().unwrap());
        let context = row.name;

        let mut checked = None;
        let mut refusal_text = None;
        let log = capture_plain(|| {
            let resolution = controller.resolve_client(peer, &headers_of(row.fields));
            if resolution.status().should_refuse_request() {
                refusal_text = Some(resolution.status().to_string());
            }
            checked = Some(controller.check_resolved_client(&resolution));
        });
        let checked = checked.unwrap();
        let actual = match (&refusal_text, &checked) {
            (Some(text), Err(_)) => format!("refused with the text {text:?}"),
            (Some(_), Ok(_)) => panic!("{context}: a refused request was checked"),
            (None, Err(_)) => Decision::Refused.describe(),
            (None, Ok(client)) => match (client.ip(), client.allowed) {
                (None, _) => "served with no client".to_string(),
                (Some(ip), true) => format!("served, allowed as {ip}"),
                (Some(ip), false) => format!("served, limited as {ip}"),
            },
        };
        assert_eq!(actual, row.decision.describe(), "{context}");

        let warnings = log
            .lines()
            .into_iter()
            .filter(|line| line.contains(" WARN "))
            .collect::<Vec<_>>();
        assert_eq!(
            warnings.len(),
            row.warnings.len(),
            "{context}: {warnings:#?}"
        );
        for (line, text) in warnings.iter().zip(row.warnings) {
            assert!(
                line.ends_with(&format!(
                    " WARN iota_traffic_controller::client_access: {text}"
                )),
                "{context}: {line}"
            );
        }

        let mut block_line = None;
        let mut block_warning = None;
        if let Ok(client) = &checked {
            // A limited client reserves gas. A client that an allow rule
            // serves reserves none.
            let reservation = client.reserve_simulation_gas();
            assert_eq!(
                matches!(reservation, Ok(Some(_))),
                client.ip().is_some() && !client.allowed,
                "{context}"
            );
            let log = capture_plain(|| client.tally(Weight::one(), None));
            block_line = log.block_lines().into_iter().next();
            assert!(log.block_lines().len() <= 1, "{context}");
            block_warning = log.lines().into_iter().find(|line| line.contains(" WARN "));
        }
        assert_eq!(
            block_line
                .as_deref()
                .map(|line| line.split_once(": ").unwrap().1),
            row.block_line,
            "{context}"
        );
        assert_eq!(
            block_warning.as_deref().map(|line| {
                line.split_once(" WARN iota_traffic_controller::block_log: ")
                    .unwrap_or_else(|| panic!("{context}: {line}"))
                    .1
            }),
            row.block_warning,
            "{context}"
        );

        assert_eq!(Counters::of(&controller.metrics), row.counters, "{context}");
        // The series: every increment is on the label of the row.
        let c = row.counters;
        let reasons = [
            ("no_header", c.no_header),
            ("too_few_entries", c.too_few_entries),
            ("not_an_address", c.not_an_address),
            ("not_a_user", c.not_a_user),
            ("too_many_forwarders", c.too_many_forwarders),
        ];
        let expected_no_user = reasons
            .iter()
            .filter(|(_, count)| *count > 0)
            .map(|(reason, count)| {
                (
                    format!("forwarder={},reason={reason}", row.counted_for),
                    *count,
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            controller.metrics.naming_no_user_series(),
            expected_no_user,
            "{context}"
        );
        let expected_forwarded = (c.forwarded > 0)
            .then(|| (format!("forwarder={}", row.counted_for), c.forwarded))
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            controller.metrics.forwarded_series(),
            expected_forwarded,
            "{context}"
        );

        if checked.is_ok() {
            assert_the_requests_after_a_breach(row, &controller, peer);
        }
    }

    /// The user that a forwarder names in the second request after a breach.
    const ANOTHER_USER: &str = "198.51.100.99";

    /// A block refuses what the log says it refuses: after the request of a row
    /// and its breach, the same request is refused when the row logs a block
    /// line or a block warning, and is served otherwise. A request in which the
    /// forwarder of the row names another user is decided as on a controller
    /// that saw no breach: a block of the client refuses no other user.
    fn assert_the_requests_after_a_breach(
        row: &Row,
        controller: &TrafficController,
        peer: Option<IpAddr>,
    ) {
        let context = row.name;
        let blocked = row.block_line.is_some() || row.block_warning.is_some();
        let again = controller
            .check_resolved_client(&controller.resolve_client(peer, &headers_of(row.fields)));
        assert_eq!(
            again.is_err(),
            blocked,
            "{context}: the same request after the breach"
        );
        let Some(peer) = peer.map(|peer| peer.to_canonical()) else {
            return;
        };
        let Some((_, header)) = row.forwarders.iter().find(|(network, _)| {
            network
                .parse::<ipnet::IpNet>()
                .is_ok_and(|network| network.contains(&peer))
        }) else {
            return;
        };
        let fields = [(header.unwrap_or(XFF), ANOTHER_USER.as_bytes())];
        let named_after_the_breach = check_request(controller, peer, &fields).is_ok();
        let named_without_a_breach =
            check_request(&controller_of_row(row, row.dry_run), peer, &fields).is_ok();
        assert_eq!(
            named_after_the_breach, named_without_a_breach,
            "{context}: a request that names another user after the breach"
        );
    }

    /// A row that blocks its client under dry run serves the same request
    /// again, logs nothing about the block, and logs the block when dry run
    /// goes off, whole: its block line or its block warning. The next request
    /// is then refused.
    #[tokio::test]
    async fn the_block_of_each_row_takes_effect_when_dry_run_goes_off() {
        let mut checked_rows = 0;
        for row in goal_rows() {
            let blocks = !row.dry_run
                && matches!(row.decision, Decision::LimitedAs(_))
                && (row.block_line.is_some() || row.block_warning.is_some());
            if !blocks {
                continue;
            }
            checked_rows += 1;
            let context = row.name;
            let controller = controller_of_row(&row, true);
            let peer = row.peer.map(|peer| peer.parse::<IpAddr>().unwrap());
            let request = || {
                controller.check_resolved_client(
                    &controller.resolve_client(peer, &headers_of(row.fields)),
                )
            };
            let log = capture_plain(|| request().unwrap().tally(Weight::one(), None));
            assert!(log.block_lines().is_empty(), "{context}");
            assert!(
                !log.lines()
                    .iter()
                    .any(|line| line.contains("A policy blocked")),
                "{context}"
            );
            assert!(request().is_ok(), "{context}: served under dry run");
            let log = capture_plain(|| turn_dry_run_off(&controller));
            let logged = |line: &String| line.split_once(": ").map(|(_, text)| text.to_string());
            let lines = log.lines();
            assert_eq!(lines.len(), 1, "{context}: {lines:#?}");
            let text = if row.block_line.is_some() {
                logged(&lines[0])
            } else {
                lines[0]
                    .split_once(" WARN iota_traffic_controller::block_log: ")
                    .map(|(_, text)| text.to_string())
            };
            assert_eq!(
                text.as_deref(),
                row.block_line.or(row.block_warning),
                "{context}"
            );
            assert!(request().is_err(), "{context}: refused once dry run is off");
        }
        assert!(checked_rows > 30, "{checked_rows} rows");
    }

    /// Every case of a request has its decision, its counters, its warnings
    /// and its block line. The rows are the cases of the design: the default
    /// action `limit` and `deny`, the rules, dry run, a forwarder that names
    /// its header, and an IPv4 address in its IPv6-mapped form.
    #[tokio::test]
    async fn each_case_of_a_request_has_its_decision_counters_and_block_line() {
        for row in goal_rows() {
            assert_the_goal_of_a_row(&row);
        }
    }

    /// Positive control of the table: a request of each kind that the table
    /// holds reaches the effect that the table reads. The first rows of each
    /// group would stay green if the helper read nothing, so the helper must
    /// fail when a goal is wrong.
    #[tokio::test]
    #[should_panic(expected = "served, limited as 10.0.0.6")]
    async fn the_goal_table_fails_when_a_goal_is_wrong() {
        let row = goal_rows()
            .into_iter()
            .find(|row| row.name == "L3 forwarder, no header")
            .unwrap();
        assert_the_goal_of_a_row(&Row {
            decision: Decision::LimitedAs(S),
            ..row
        });
    }

    /// A forwarder that does not send its own header, and a second forwarder
    /// with a deny rule: the deny rule of one forwarder refuses its requests
    /// and no request of the other.
    #[tokio::test]
    async fn the_deny_rule_of_a_forwarder_does_not_reach_another_forwarder() {
        let mut policy_config = policy_config(false, PolicyKind::Spam);
        policy_config.access_rules = AccessRules {
            rules: rules_in_a_valid_order(&[], &[F]),
            forwarders: vec![Forwarder::new(F), Forwarder::new("10.0.0.6")],
            ..Default::default()
        };
        let controller = TrafficController::init_for_test(policy_config);
        assert!(check_request(&controller, FORWARDER, &[]).is_err());
        let other: IpAddr = "10.0.0.6".parse().unwrap();
        let served = check_request(&controller, other, &[]).expect("the other forwarder is served");
        assert_eq!(served.ip(), Some(other));
        assert_eq!(controller.metrics.deny_rule_requests.get(), 1);
        assert_eq!(controller.metrics.unresolved_client_requests.get(), 0);
    }

    /// U, named by F and connecting directly, is one client: a breach through
    /// F blocks U's direct requests too, and the block gets its line.
    #[tokio::test]
    async fn a_user_that_a_forwarder_names_and_the_same_direct_client_share_one_block() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        let named = check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.7")]).unwrap();
        let log = capture_plain(|| named.tally(Weight::one(), None));
        let [line] = log.block_lines().try_into().unwrap();
        assert!(line.ends_with(BLOCK_LINE_OF_U), "{line}");
        assert!(check_request(&controller, USER, &[]).is_err());
        assert!(check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.7")]).is_err());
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
            ..Default::default()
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
        headers_of(&[("x-forwarded-for", value)])
    }

    /// A controller that lists [`FORWARDER`] with the header
    /// `x-forwarded-for`.
    fn controller_with_a_forwarder() -> TrafficController {
        let mut policy_config = policy_config(false, PolicyKind::Spam);
        policy_config.access_rules.forwarders = vec![Forwarder::new(FORWARDER.to_string())];
        TrafficController::init_for_test(policy_config)
    }

    /// What the node found out about a request that [`FORWARDER`] sent with
    /// `headers`, and whether a server must refuse it.
    fn status_of(headers: &http::HeaderMap) -> (ClientIpStatus, bool) {
        let controller = controller_with_a_forwarder();
        let resolution = controller.resolve_client(Some(FORWARDER), headers);
        let status = resolution.status().clone();
        let refused = status.should_refuse_request();
        (status, refused)
    }

    #[tokio::test]
    async fn a_byte_the_client_sent_does_not_hide_the_entry_the_proxy_wrote() {
        // The client sent a byte that is not readable as text, and the proxy
        // appended its own entry after it.
        let headers = forwarded(b"\x80, 10.0.0.1");
        assert_eq!(status_of(&headers), (ClientIpStatus::Ok(CLIENT), false));
    }

    #[test]
    fn the_hop_depth_survives_a_byte_the_client_sent() {
        assert_eq!(forwarded_hop_depth(&forwarded(b"\x80, 10.0.0.1")), Some(1));
        assert_eq!(forwarded_hop_depth(&forwarded(b"10.0.0.1")), Some(0));
        assert_eq!(forwarded_hop_depth(&http::HeaderMap::new()), None);
    }

    #[tokio::test]
    async fn a_second_header_field_does_not_hide_the_entry_the_proxy_wrote() {
        // A proxy that adds a field of its own rather than appending to the
        // client's leaves the client's field first.
        let headers = headers_of(&[
            ("x-forwarded-for", b"10.0.0.9"),
            ("x-forwarded-for", b"10.0.0.1"),
        ]);
        assert_eq!(status_of(&headers), (ClientIpStatus::Ok(CLIENT), false));
    }

    #[tokio::test]
    async fn a_client_cannot_move_the_selected_entry_by_adding_its_own() {
        let headers = forwarded(b"1.2.3.4, 5.6.7.8, 10.0.0.1");
        assert_eq!(status_of(&headers), (ClientIpStatus::Ok(CLIENT), false));
    }

    #[tokio::test]
    async fn an_unreadable_selected_entry_is_refused() {
        let (status, refused) = status_of(&forwarded(b"10.0.0.1, \x80"));
        assert_eq!(
            status,
            ClientIpStatus::ForwarderEntryNotUtf8 {
                forwarder: FORWARDER,
                header: "x-forwarded-for".to_string(),
            }
        );
        assert!(refused);
    }

    #[tokio::test]
    async fn a_selected_entry_that_is_not_an_address_resolves_no_client() {
        let (status, refused) = status_of(&forwarded(b"10.0.0.1, not-an-address"));
        assert_eq!(
            status,
            ClientIpStatus::ForwarderTakenAsClient {
                forwarder: FORWARDER,
                reason: NoUserReason::NotAnAddress,
            }
        );
        assert!(!refused);
    }

    #[tokio::test]
    async fn a_request_without_a_peer_address_is_refused() {
        let controller = controller_with_a_forwarder();
        let resolution = controller.resolve_client(None, &http::HeaderMap::new());
        assert_eq!(*resolution.status(), ClientIpStatus::SocketAddrMissing);
        assert!(resolution.status().should_refuse_request());
        assert!(controller.check_resolved_client(&resolution).is_err());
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

    /// The rules in the order given, which must be a valid order.
    fn access_rules(rules: &[(AccessRuleAction, &str)]) -> AccessRules {
        AccessRules {
            rules: rules
                .iter()
                .map(|(action, network)| AccessRule {
                    action: *action,
                    network: network.to_string(),
                })
                .collect(),
            ..Default::default()
        }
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

    /// Sets dry run through the admin API.
    fn set_dry_run(controller: &TrafficController, dry_run: bool) {
        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                dry_run: Some(dry_run),
                ..Default::default()
            })
            .unwrap();
    }

    /// An unblock notes a deny rule that still refuses the address as the
    /// operator wrote it, also when the rule does not hold the whole IPv6
    /// prefix that the blocklist holds.
    #[tokio::test]
    async fn an_unblock_notes_a_deny_rule_of_the_address_as_written() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                rules: vec![AccessRule {
                    action: AccessRuleAction::Deny,
                    network: "2001:db8:1:2::5".to_string(),
                }],
                ..Default::default()
            },
            ..policy_config(false, PolicyKind::Spam)
        });
        assert_eq!(
            controller.unblock_client("2001:db8:1:2::5").unwrap().notes,
            ["The deny rule 2001:db8:1:2::5/128 still refuses 2001:db8:1:2::5 outside dry run."]
        );
        for client in ["2001:db8:1:2::6", "2001:db8:1:2::/64"] {
            assert_eq!(
                controller.unblock_client(client).unwrap().notes,
                Vec::<String>::new(),
                "{client}"
            );
        }
    }

    /// A firewall ban from a block line outlives a restart of the node, while
    /// the blocklist does not. So an unblock logs its line also when the node
    /// holds no block for the client: a firewall lifts its ban, and ignores
    /// the unban of an address that it does not ban.
    #[tokio::test]
    async fn an_unblock_logs_its_line_also_when_the_node_holds_no_block() {
        for dry_run in [false, true] {
            let controller =
                TrafficController::init_for_test(policy_config(dry_run, PolicyKind::Spam));
            let log = capture_plain(|| {
                assert!(!controller.unblock_client("203.0.113.9").unwrap().outcome);
                assert!(
                    !controller
                        .unblock_client("2001:db8:1:2::5")
                        .unwrap()
                        .outcome
                );
                assert!(
                    !controller
                        .unblock_client("::ffff:198.51.100.7")
                        .unwrap()
                        .outcome
                );
            });
            let lines = log.lines();
            assert_eq!(lines.len(), 3, "dry run {dry_run}: {lines:#?}");
            for (line, client) in
                lines
                    .iter()
                    .zip(["203.0.113.9", "2001:db8:1:2::/64", "198.51.100.7"])
            {
                assert!(
                    line.ends_with(&format!(
                        "iota_node::client_blocked: client_unblocked client={client}"
                    )),
                    "{line}"
                );
            }
        }
    }

    /// Only a change of the allow or the deny rules can make an allow rule
    /// decide for more clients, so only such a change lifts blocks. Here the
    /// breach of an address inside a denied IPv6 prefix logs its line for the
    /// whole prefix, and an allow rule holds that prefix.
    #[tokio::test]
    async fn only_a_change_of_the_allow_or_deny_rules_lifts_a_block() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: access_rules(&[
                (AccessRuleAction::Deny, "2001:db8:1:2::/64"),
                (AccessRuleAction::Allow, "2001:db8::/32"),
            ]),
            ..policy_config(false, PolicyKind::Spam)
        });
        let blocked_keys = || {
            controller
                .blocklist(10)
                .clients
                .into_iter()
                .map(|block| block.client)
                .collect::<Vec<_>>()
        };
        let log = capture_plain(|| {
            block_by_breach(&controller, address("2001:db8:1:2::5"));
            assert_eq!(blocked_keys(), ["2001:db8:1:2::/64"]);
            let reconfigure = |params| controller.admin_reconfigure(params);
            reconfigure(TrafficControlReconfigParams {
                dry_run: Some(false),
                ..Default::default()
            })
            .unwrap();
            reconfigure(TrafficControlReconfigParams {
                default_action: Some(DefaultAction::Deny),
                ..Default::default()
            })
            .unwrap();
            reconfigure(TrafficControlReconfigParams {
                default_action: Some(DefaultAction::Limit),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(
                controller
                    .add_access_rule(AccessRuleAction::Deny, "2001:db8:1:2::/64")
                    .unwrap()
                    .outcome,
                AccessRuleAdded::AlreadyHeld
            );
            assert!(
                controller
                    .add_access_rule(AccessRuleAction::Deny, "2001:db8::/32")
                    .is_err()
            );
            assert!(
                !controller
                    .remove_access_rule(AccessRuleAction::Allow, "2001:db8:1::/48")
                    .unwrap()
                    .outcome
            );
        });
        assert_eq!(blocked_keys(), ["2001:db8:1:2::/64"]);
        let lines = log
            .lines()
            .into_iter()
            .filter(|line| line.contains("client_blocked ") || line.contains("client_unblocked "))
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].contains("client_blocked client=2001:db8:1:2::/64 reason=spam ttl_secs="),
            "{lines:#?}"
        );

        let log = capture_plain(|| {
            assert!(
                controller
                    .remove_access_rule(AccessRuleAction::Deny, "2001:db8:1:2::/64")
                    .unwrap()
                    .outcome
            );
        });
        assert_eq!(blocked_keys(), Vec::<String>::new());
        let [line] = log.lines().try_into().unwrap();
        assert!(
            line.ends_with("client_unblocked client=2001:db8:1:2::/64"),
            "{line}"
        );
    }

    #[tokio::test]
    async fn an_ipv6_client_is_blocked_and_unblocked_by_the_name_the_blocklist_gives() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        block_by_breach(&controller, address("2001:db8:1:2::5"));
        let [block] = controller.blocklist(10).clients.try_into().unwrap();
        assert_eq!(block.client, "2001:db8:1:2::/64");
        let other = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, 9));
        assert!(controller.check(&Some(other), &None).is_err());

        assert!(controller.unblock_client(&block.client).unwrap().outcome);
        assert!(controller.check(&Some(other), &None).is_ok());
    }

    #[tokio::test]
    async fn an_unblocked_client_starts_again_with_its_whole_burst() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: PolicyType::TestNConnIP(3),
            ..policy_config(false, PolicyKind::Spam)
        });
        let tally = || TrafficTally::new(Some(CLIENT), None, None, Weight::one());
        for _ in 0..3 {
            controller.tally(tally());
        }
        assert!(!controller.check(&Some(CLIENT), &None).is_ok());

        let log = capture_plain(|| assert!(controller.unblock_client("10.0.0.1").unwrap().outcome));
        assert!(
            log.lines()
                .iter()
                .any(|line| line.ends_with("client_unblocked client=10.0.0.1")),
            "{:?}",
            log.lines()
        );
        assert!(controller.check(&Some(CLIENT), &None).is_ok());
        // The policy forgot the tallies before the unblock.
        controller.tally(tally());
        controller.tally(tally());
        assert!(controller.check(&Some(CLIENT), &None).is_ok());
        assert!(!controller.unblock_client("10.0.0.1").unwrap().outcome);
    }

    #[tokio::test]
    async fn an_unblock_forgets_the_errors_of_the_client() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            error_policy_type: PolicyType::TestNConnIP(2),
            ..policy_config(false, PolicyKind::Error)
        });
        for _ in 0..2 {
            controller.tally(breach(PolicyKind::Error));
        }
        assert!(!controller.check(&Some(CLIENT), &None).is_ok());

        assert!(controller.unblock_client("10.0.0.1").unwrap().outcome);
        controller.tally(breach(PolicyKind::Error));
        assert!(controller.check(&Some(CLIENT), &None).is_ok());
    }

    #[tokio::test]
    async fn an_unblock_gives_the_client_a_full_gas_balance() {
        let controller = gas_limited(false, vec![]);
        controller
            .reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited)
            .unwrap()
            .unwrap()
            .settle(60, 1);
        assert_eq!(controller.simulation_gas_balances(10).balances.len(), 1);

        assert!(!controller.unblock_client("10.0.0.1").unwrap().outcome);
        assert_eq!(controller.simulation_gas_balances(10).balances, vec![]);
    }

    #[tokio::test]
    async fn an_unblock_drops_the_block_of_a_client_behind_a_fullnode() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: freq_threshold(1),
            ..policy_config(false, PolicyKind::Spam)
        });
        let tally = || TrafficTally::new(None, Some(CLIENT), None, Weight::one());
        let mut burst = 0;
        while controller.check(&None, &Some(CLIENT)).is_ok() {
            assert!(burst < 100, "the policy never blocked the client");
            controller.tally(tally());
            burst += 1;
        }
        assert_eq!(controller.status().blocked_clients, 1);

        let log = capture_plain(|| assert!(controller.unblock_client("10.0.0.1").unwrap().outcome));
        assert!(controller.check(&None, &Some(CLIENT)).is_ok());
        assert_eq!(controller.status().blocked_clients, 0);
        // The node never logged a block line for it, and an unblock logs its
        // line anyway.
        let [line] = log.lines().try_into().unwrap();
        assert!(line.ends_with("client_unblocked client=10.0.0.1"), "{line}");
        // The policy forgot the tallies before the unblock.
        for _ in 1..burst {
            controller.tally(tally());
        }
        assert!(controller.check(&None, &Some(CLIENT)).is_ok());
    }

    #[tokio::test]
    async fn a_client_blocked_directly_and_behind_a_fullnode_counts_as_one_blocked_client() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: freq_threshold(0),
            ..policy_config(false, PolicyKind::Spam)
        });
        controller.tally(TrafficTally::new(None, Some(CLIENT), None, Weight::one()));
        block_by_breach(&controller, CLIENT);
        assert_eq!(controller.blocklist(10).clients.len(), 2);
        assert_eq!(controller.status().blocked_clients, 1);
    }

    #[tokio::test]
    async fn the_admin_api_warns_when_it_sets_the_default_deny() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let deny = || {
            controller
                .admin_reconfigure(TrafficControlReconfigParams {
                    default_action: Some(DefaultAction::Deny),
                    ..Default::default()
                })
                .unwrap()
        };
        let warned = |log: &CapturedLog| {
            log.lines().iter().any(|line| {
                line.contains("WARN")
                    && line.contains("The admin API set the default action deny.")
                    && line.contains(DEFAULT_DENY_WARNING)
            })
        };
        assert!(warned(&capture_plain(|| {
            deny();
        })));
        assert!(!warned(&capture_plain(|| {
            deny();
        })));
    }

    #[tokio::test]
    async fn a_listing_says_how_many_entries_it_left_out() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        for last in 1..=5 {
            block_by_breach(&controller, IpAddr::V4(Ipv4Addr::new(10, 0, 0, last)));
        }
        let blocklist = controller.blocklist(2);
        let clients = blocklist
            .clients
            .iter()
            .map(|block| block.client.as_str())
            .collect::<Vec<_>>();
        assert_eq!(clients, ["10.0.0.1", "10.0.0.2"]);
        assert_eq!(blocklist.omitted, 3);
        assert_eq!(controller.status().blocked_clients, 5);
    }

    #[tokio::test]
    async fn the_runtime_config_holds_the_changes_of_the_admin_api() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: freq_threshold(100),
            dry_run: true,
            ..Default::default()
        });
        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                spam_threshold: Some(200),
                dry_run: Some(false),
                connection_blocklist_ttl_sec: Some(90),
                default_action: Some(DefaultAction::Deny),
                simulation_gas_per_sec: Some(10),
                simulation_burst_gas: Some(20),
                ..Default::default()
            })
            .unwrap();
        controller
            .add_access_rule(AccessRuleAction::Allow, "::ffff:198.51.100.0/120")
            .unwrap();

        let config = controller.runtime_policy_config();
        let PolicyType::FreqThreshold(spam) = &config.spam_policy_type else {
            panic!("the spam policy rate limits");
        };
        assert_eq!(spam.client_threshold, 200);
        assert!(!config.dry_run);
        assert_eq!(config.connection_blocklist_ttl_sec, 90);
        assert_eq!(
            config.access_rules,
            AccessRules {
                rules: vec![AccessRule {
                    action: AccessRuleAction::Allow,
                    network: "198.51.100.0/24".to_string(),
                }],
                default: DefaultAction::Deny,
                forwarders: vec![],
                max_hops: 5,
            }
        );
        assert_eq!(
            config.simulation_gas_limit,
            Some(SimulationGasLimitConfig {
                gas_per_sec: 10,
                burst_gas: 20
            })
        );
        let status = controller.status();
        assert_eq!(status.default_action, DefaultAction::Deny);
        assert_eq!(status.allow_rules, 1);
    }

    #[tokio::test]
    async fn the_admin_api_sets_the_default_action() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        assert!(controller.check(&Some(CLIENT), &None).is_ok());
        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                default_action: Some(DefaultAction::Deny),
                ..Default::default()
            })
            .unwrap();
        assert!(controller.check(&Some(CLIENT), &None).is_err());
    }

    /// Reads `observe` of `controller` at each event of `target` at `level`,
    /// and keeps what it read.
    struct ObserveOnEvent<T> {
        controller: TrafficController,
        target: &'static str,
        level: tracing::Level,
        observe: fn(&TrafficController) -> T,
        observations: Arc<std::sync::Mutex<Vec<T>>>,
    }

    impl<S: tracing::Subscriber, T: 'static> tracing_subscriber::Layer<S> for ObserveOnEvent<T> {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let metadata = event.metadata();
            if metadata.target() == self.target && *metadata.level() == self.level {
                let observation = (self.observe)(&self.controller);
                self.observations.lock().unwrap().push(observation);
            }
        }
    }

    /// What `observe` reads of `controller` at each event of `target` at
    /// `level` that `change` logs.
    fn collect_at_events<T: Send + 'static>(
        controller: &TrafficController,
        target: &'static str,
        level: tracing::Level,
        observe: fn(&TrafficController) -> T,
        change: impl FnOnce(),
    ) -> Vec<T> {
        let observations = Arc::default();
        let subscriber = tracing_subscriber::registry().with(ObserveOnEvent {
            controller: controller.clone(),
            target,
            level,
            observe,
            observations: Arc::clone(&observations),
        });
        tracing::subscriber::with_default(subscriber, change);
        let mut observations = observations.lock().unwrap();
        std::mem::take(&mut *observations)
    }

    /// What `controller` decides for a client that no rule names at each event
    /// of `target` at `level` that `change` logs.
    fn collect_decisions_at_events(
        controller: &TrafficController,
        target: &'static str,
        level: tracing::Level,
        change: impl FnOnce(),
    ) -> Vec<ClientAccess> {
        let check_stranger = |controller: &TrafficController| {
            let stranger = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
            controller.client_access.check(&Some(stranger), &None)
        };
        collect_at_events(controller, target, level, check_stranger, change)
    }

    /// Tallies a breach of `client` at the first block log line that the
    /// subscriber sees.
    struct BreachAtFirstBlockLine {
        controller: TrafficController,
        client: IpAddr,
        breached: std::sync::atomic::AtomicBool,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for BreachAtFirstBlockLine {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().target() == block_log::BLOCK_LOG_TARGET
                && !self
                    .breached
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                let tally = TrafficTally::new(Some(self.client), None, None, Weight::one());
                self.controller.tally(tally);
            }
        }
    }

    #[tokio::test]
    async fn a_client_blocked_as_dry_run_goes_off_gets_the_new_ttl() {
        let controller = TrafficController::init_for_test(policy_config(true, PolicyKind::Spam));
        // A block that dry run kept from the log, so that turning dry run off
        // logs its line.
        controller.tally(breach(PolicyKind::Spam));
        let subscriber = tracing_subscriber::registry().with(BreachAtFirstBlockLine {
            controller: controller.clone(),
            client: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            breached: Default::default(),
        });
        tracing::subscriber::with_default(subscriber, || {
            controller
                .admin_reconfigure(TrafficControlReconfigParams {
                    dry_run: Some(false),
                    connection_blocklist_ttl_sec: Some(30),
                    ..Default::default()
                })
                .unwrap();
        });
        let blocklist = controller.blocklist(10);
        let block = blocklist
            .clients
            .iter()
            .find(|block| block.client == "10.0.0.2")
            .expect("the breach blocked the client");
        assert!(block.seconds_left <= 30, "{block:?}");
    }

    #[tokio::test]
    async fn turning_dry_run_off_and_the_default_deny_off_at_once_refuses_no_client() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                default: DefaultAction::Deny,
                ..Default::default()
            },
            ..policy_config(true, PolicyKind::Spam)
        });
        // A block that dry run kept from the log, so that turning dry run off
        // logs its line.
        controller.tally(breach(PolicyKind::Spam));
        let decisions = collect_decisions_at_events(
            &controller,
            block_log::BLOCK_LOG_TARGET,
            tracing::Level::INFO,
            || {
                controller
                    .admin_reconfigure(TrafficControlReconfigParams {
                        dry_run: Some(false),
                        default_action: Some(DefaultAction::Limit),
                        ..Default::default()
                    })
                    .unwrap();
            },
        );
        assert_eq!(decisions, [ClientAccess::Limited]);
    }

    #[tokio::test]
    async fn turning_dry_run_on_and_the_default_deny_on_at_once_refuses_no_client() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        // The node warns once the default action deny is in force.
        let decisions = collect_decisions_at_events(
            &controller,
            "iota_traffic_controller",
            tracing::Level::WARN,
            || {
                controller
                    .admin_reconfigure(TrafficControlReconfigParams {
                        dry_run: Some(true),
                        default_action: Some(DefaultAction::Deny),
                        ..Default::default()
                    })
                    .unwrap();
            },
        );
        assert_eq!(decisions, [ClientAccess::Allowed]);
    }

    /// Dry run goes off after the other changes of the same request, so that a
    /// simulation checked meanwhile meets the new gas limit, not the old one.
    #[tokio::test]
    async fn turning_dry_run_off_and_changing_the_gas_limit_at_once_applies_the_gas_limit_first() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 100,
            }),
            ..policy_config(true, PolicyKind::Spam)
        });
        controller.set_max_simulation_computation(100);
        // A block that dry run kept from the log, so that turning dry run off
        // logs its line.
        controller.tally(breach(PolicyKind::Spam));
        let limits = collect_at_events(
            &controller,
            block_log::BLOCK_LOG_TARGET,
            tracing::Level::INFO,
            |controller| controller.status().simulation_gas_limit,
            || {
                controller
                    .admin_reconfigure(TrafficControlReconfigParams {
                        dry_run: Some(false),
                        simulation_gas_per_sec: Some(1_000),
                        simulation_burst_gas: Some(200),
                        ..Default::default()
                    })
                    .unwrap();
            },
        );
        assert_eq!(
            limits,
            [Some(SimulationGasLimitStatus {
                gas_per_sec: 1_000,
                burst_gas: 200,
            })]
        );
    }

    /// How long [`ActAtFirstLogLine`] waits for its action.
    const ACTION_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

    /// At the first log line that starts with `prefix`, of any target, runs
    /// the action on another thread, and waits up to [`ACTION_WAIT`] for it
    /// before the line is written. Unless the node holds the action back, the
    /// action thus comes at the point of that line. The action writes its log
    /// lines to `log`.
    struct ActAtFirstLogLine {
        prefix: &'static str,
        action: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
        thread: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
        log: CapturedLog,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ActAtFirstLogLine {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut message = MessageField::default();
            event.record(&mut message);
            if !message.0.starts_with(self.prefix) {
                return;
            }
            let action = self.action.lock().unwrap().take();
            let Some(action) = action else {
                return;
            };
            let log = self.log.clone();
            let (done, wait_for_done) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let subscriber = tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_writer(log)
                    .finish();
                tracing::subscriber::with_default(subscriber, action);
                let _ = done.send(());
            });
            let _ = wait_for_done.recv_timeout(ACTION_WAIT);
            *self.thread.lock().unwrap() = Some(thread);
        }
    }

    /// The `message` field of an event.
    #[derive(Default)]
    struct MessageField(String);

    impl tracing::field::Visit for MessageField {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    /// The block log lines that `change` writes in plain text, with `action`
    /// run as [`ActAtFirstLogLine`] runs it at the first log line that starts
    /// with `prefix`.
    fn block_log_lines_with_action_at_first_line(
        prefix: &'static str,
        action: impl FnOnce() + Send + 'static,
        change: impl FnOnce(),
    ) -> Vec<String> {
        let log = CapturedLog::default();
        let thread = Arc::default();
        // The layer comes before the one that writes, so that it runs before
        // the line is written.
        let subscriber = tracing_subscriber::registry()
            .with(ActAtFirstLogLine {
                prefix,
                action: std::sync::Mutex::new(Some(Box::new(action))),
                thread: Arc::clone(&thread),
                log: log.clone(),
            })
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(log.clone()),
            );
        tracing::subscriber::with_default(subscriber, change);
        let thread = thread.lock().unwrap().take();
        thread.expect("a line started the action").join().unwrap();
        log.lines()
            .into_iter()
            .filter(|line| line.contains("client_blocked ") || line.contains("client_unblocked "))
            .collect()
    }

    /// Checks that the last block log line of [`CLIENT`] agrees with whether
    /// the node blocks it, so that a firewall that acts on the lines bans the
    /// client exactly while the node blocks it.
    fn assert_the_last_line_agrees_with_the_blocklist(
        controller: &TrafficController,
        lines: &[String],
    ) {
        let blocked = controller
            .blocklist(10)
            .clients
            .iter()
            .any(|block| block.client == CLIENT.to_string());
        let last_line = lines
            .iter()
            .rev()
            .find(|line| {
                line.contains(&format!("client={CLIENT} "))
                    || line.ends_with(&format!("client={CLIENT}"))
            })
            .expect("a line names the client");
        let expected = if blocked {
            "client_blocked "
        } else {
            "client_unblocked "
        };
        assert!(
            last_line.contains(expected),
            "the node blocks the client: {blocked}, lines: {lines:#?}"
        );
    }

    #[tokio::test]
    async fn an_unblock_right_after_a_breach_logs_its_line_after_the_block_line() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let unblocker = controller.clone();
        let lines = block_log_lines_with_action_at_first_line(
            "client_blocked ",
            move || {
                unblocker.unblock_client(&CLIENT.to_string()).unwrap();
            },
            || controller.tally(breach(PolicyKind::Spam)),
        );
        assert_the_last_line_agrees_with_the_blocklist(&controller, &lines);
    }

    #[tokio::test]
    async fn an_unblock_as_dry_run_goes_off_logs_its_line_after_the_block_line() {
        let controller = TrafficController::init_for_test(policy_config(true, PolicyKind::Spam));
        // A block that dry run kept from the log, so that turning dry run off
        // logs its line.
        controller.tally(breach(PolicyKind::Spam));
        let unblocker = controller.clone();
        let lines = block_log_lines_with_action_at_first_line(
            "client_blocked ",
            move || {
                unblocker.unblock_client(&CLIENT.to_string()).unwrap();
            },
            || {
                controller
                    .admin_reconfigure(TrafficControlReconfigParams {
                        dry_run: Some(false),
                        ..Default::default()
                    })
                    .unwrap();
            },
        );
        assert_the_last_line_agrees_with_the_blocklist(&controller, &lines);
    }

    #[tokio::test]
    async fn an_unblock_while_a_breach_adds_its_block_drops_the_block_line() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let unblocker = controller.clone();
        // The blocklist logs this debug line while the breach adds the block,
        // before the node logs the block line.
        let lines = block_log_lines_with_action_at_first_line(
            "Adding client",
            move || {
                unblocker.unblock_client(&CLIENT.to_string()).unwrap();
            },
            || controller.tally(breach(PolicyKind::Spam)),
        );
        assert_the_last_line_agrees_with_the_blocklist(&controller, &lines);
    }

    #[tokio::test]
    async fn a_breach_right_after_an_unblock_logs_its_line_after_the_unblock_line() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        controller.tally(breach(PolicyKind::Spam));
        let breacher = controller.clone();
        let lines = block_log_lines_with_action_at_first_line(
            "client_unblocked ",
            move || breacher.tally(breach(PolicyKind::Spam)),
            || {
                controller.unblock_client(&CLIENT.to_string()).unwrap();
            },
        );
        assert_the_last_line_agrees_with_the_blocklist(&controller, &lines);
    }

    #[tokio::test]
    async fn the_simulation_gas_balances_list_the_lowest_first() {
        let controller = gas_limited(false, vec![]);
        let low = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
        controller
            .reserve_simulation_gas(Some(CLIENT), ClientAccess::Limited)
            .unwrap()
            .unwrap()
            .settle(30, 1);
        controller
            .reserve_simulation_gas(Some(low), ClientAccess::Limited)
            .unwrap()
            .unwrap()
            .settle(60, 1);
        let balances = controller.simulation_gas_balances(1);
        assert_eq!(balances.balances.len(), 1);
        assert_eq!(balances.balances[0].client, "10.0.0.2");
        assert!(
            (40..=41).contains(&balances.balances[0].gas),
            "{balances:?}"
        );
        assert_eq!(balances.omitted, 1);
    }

    fn denying_by_default() -> TrafficController {
        TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                rules: vec![AccessRule {
                    action: AccessRuleAction::Allow,
                    network: CLIENT.to_string(),
                }],
                default: DefaultAction::Deny,
                ..Default::default()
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
        assert_eq!(
            controller
                .add_access_rule(AccessRuleAction::Allow, "10.0.0.0/24")
                .unwrap()
                .outcome,
            AccessRuleAdded::AtEnd
        );
        assert!(controller.check(&Some(stranger), &None).unwrap().allowed);
        assert!(
            controller
                .remove_access_rule(AccessRuleAction::Allow, "::ffff:10.0.0.0/120")
                .unwrap()
                .outcome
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
        assert_eq!(
            controller.access_rules(),
            access_rules(&[
                (AccessRuleAction::Allow, "10.0.0.0/24"),
                (AccessRuleAction::Deny, "192.0.2.7/32"),
            ])
        );
        assert!(controller.check(&Some(CLIENT), &None).unwrap().allowed);
        assert_eq!(
            controller
                .check(&Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))), &None)
                .unwrap_err(),
            ClientRefused
        );

        // A network inside a network with the other action is not the same
        // network.
        assert_eq!(
            controller
                .add_access_rule(AccessRuleAction::Deny, "10.0.0.7")
                .unwrap()
                .outcome,
            AccessRuleAdded::Before(AccessRule {
                action: AccessRuleAction::Allow,
                network: "10.0.0.0/24".to_string(),
            })
        );
    }

    /// The tally of one request with the spam and the error weight, and the
    /// counts, of a request that breaches the policy of `kind`.
    fn tally_breaching(checked_client: &CheckedClient, kind: PolicyKind) {
        let error_info =
            matches!(kind, PolicyKind::Error).then(|| (Weight::one(), "error".to_string()));
        match kind {
            PolicyKind::Count(limit) => {
                let (response_items, rendered_fields) = counts_for(limit, 1);
                checked_client.tally_with_response_counts(
                    Weight::one(),
                    error_info,
                    response_items,
                    rendered_fields,
                );
            }
            PolicyKind::Spam | PolicyKind::Error => checked_client.tally(Weight::one(), error_info),
        }
    }

    #[tokio::test]
    async fn a_client_that_an_allow_rule_serves_is_not_tallied() {
        for kind in ALL_KINDS {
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
        for kind in ALL_KINDS {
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
    }

    /// How many unblock lines of [`CLIENT`] `log` holds.
    fn unblock_lines_of_the_client(log: &CapturedLog) -> usize {
        let line = format!("client_unblocked client={CLIENT}");
        log.lines()
            .iter()
            .filter(|logged| logged.ends_with(&line))
            .count()
    }

    #[tokio::test]
    async fn an_allow_rule_added_for_a_blocked_client_lifts_the_block() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        controller.tally(breach(PolicyKind::Spam));
        assert_eq!(controller.blocklist(10).clients.len(), 1);

        let log = capture_plain(|| {
            controller
                .add_access_rule(AccessRuleAction::Allow, &CLIENT.to_string())
                .unwrap();
        });
        assert_eq!(controller.blocklist(10), BlockedClients::default());
        assert_eq!(unblock_lines_of_the_client(&log), 1, "{:#?}", log.lines());
    }

    #[tokio::test]
    async fn removing_a_deny_rule_inside_an_allowed_network_lifts_the_block_inside() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                rules: rules_in_a_valid_order(&["10.0.0.0/24"], &[CLIENT.to_string().as_str()]),
                default: DefaultAction::Limit,
                forwarders: vec![],
                max_hops: 1,
            },
            ..policy_config(false, PolicyKind::Spam)
        });
        block_by_breach(&controller, CLIENT);

        let log = capture_plain(|| {
            controller
                .remove_access_rule(AccessRuleAction::Deny, &CLIENT.to_string())
                .unwrap();
        });
        assert_eq!(controller.blocklist(10), BlockedClients::default());
        assert_eq!(unblock_lines_of_the_client(&log), 1, "{:#?}", log.lines());
    }

    #[tokio::test]
    async fn an_allow_rule_added_under_dry_run_keeps_the_block_line_of_its_client_out_of_the_log() {
        let controller = TrafficController::init_for_test(policy_config(true, PolicyKind::Spam));
        controller.tally(breach(PolicyKind::Spam));
        controller
            .add_access_rule(AccessRuleAction::Allow, &CLIENT.to_string())
            .unwrap();

        let log = capture_plain(|| {
            controller
                .admin_reconfigure(TrafficControlReconfigParams {
                    dry_run: Some(false),
                    ..Default::default()
                })
                .unwrap();
        });
        assert_eq!(log.block_lines(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_breach_of_a_client_that_an_allow_rule_decides_for_makes_no_block() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        // Checked before the rule is added, and tallied after.
        let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
        controller
            .add_access_rule(AccessRuleAction::Allow, &CLIENT.to_string())
            .unwrap();

        let log = capture_plain(|| tally_breaching(&checked_client, PolicyKind::Spam));
        assert_eq!(controller.blocklist(10), BlockedClients::default());
        assert_eq!(log.block_lines(), Vec::<String>::new());
    }

    /// A blocklist key for the tests of the block line goals, with an allow
    /// rule that holds all of it or one part of it, and an address of each
    /// role.
    struct KeyRow {
        ipv6_prefix_len: u8,
        /// The key, as the blocklist and the block lines name it.
        key: &'static str,
        allow_rule: &'static str,
        /// An address of the key that `allow_rule` does not serve, or another
        /// address of the key when it holds the whole key.
        neighbour: IpAddr,
        /// An address of the key that `allow_rule` serves.
        allowed: IpAddr,
    }

    fn address(address: &str) -> IpAddr {
        address.parse().unwrap()
    }

    /// An IPv4 key, with its allow rule written as an IPv4-mapped address.
    fn ipv4_key() -> KeyRow {
        KeyRow {
            ipv6_prefix_len: 64,
            key: "10.0.0.1",
            allow_rule: "::ffff:10.0.0.1",
            neighbour: CLIENT,
            allowed: CLIENT,
        }
    }

    fn ipv6_key_that_an_allow_rule_serves_whole() -> KeyRow {
        KeyRow {
            ipv6_prefix_len: 64,
            key: "2001:db8:1:2::/64",
            allow_rule: "2001:db8:1::/48",
            neighbour: address("2001:db8:1:2::5"),
            allowed: address("2001:db8:1:2::7"),
        }
    }

    fn ipv6_key_with_an_allowed_address_inside() -> KeyRow {
        KeyRow {
            ipv6_prefix_len: 64,
            key: "2001:db8:1:2::/64",
            allow_rule: "2001:db8:1:2::7",
            neighbour: address("2001:db8:1:2::5"),
            allowed: address("2001:db8:1:2::7"),
        }
    }

    fn ipv6_56_key_with_an_allowed_60_inside() -> KeyRow {
        KeyRow {
            ipv6_prefix_len: 56,
            key: "2001:db8:1::/56",
            allow_rule: "2001:db8:1:20::/60",
            neighbour: address("2001:db8:1:5::1"),
            allowed: address("2001:db8:1:27::1"),
        }
    }

    /// A controller for `row` whose spam policy blocks on every tally, with
    /// the allow rule of the row when `with_allow_rule`.
    fn controller_for(row: &KeyRow, dry_run: bool, with_allow_rule: bool) -> TrafficController {
        TrafficController::init_for_test(policy_config_for(row, dry_run, with_allow_rule))
    }

    /// The policy config of [`controller_for`].
    fn policy_config_for(row: &KeyRow, dry_run: bool, with_allow_rule: bool) -> PolicyConfig {
        PolicyConfig {
            ipv6_prefix_len: row.ipv6_prefix_len,
            access_rules: access_rules(
                &with_allow_rule
                    .then_some((AccessRuleAction::Allow, row.allow_rule))
                    .into_iter()
                    .collect::<Vec<_>>(),
            ),
            ..policy_config(dry_run, PolicyKind::Spam)
        }
    }

    /// A request of `client` that the node checks, and whose tally breaches
    /// the spam policy. The node tallies no request that it refuses, nor one
    /// that an allow rule serves.
    fn breach_of(controller: &TrafficController, client: IpAddr) {
        if let Ok(checked_client) = controller.check(&Some(client), &None) {
            tally_breaching(&checked_client, PolicyKind::Spam);
        }
    }

    /// What the goals expect for the key of a row after an event.
    #[derive(Clone, Copy, Debug)]
    struct Expected {
        /// The blocklist lists the key.
        blocked: bool,
        /// The node refuses the neighbour, with dry run considered.
        neighbour_refused: bool,
        /// A firewall that acts on the block lines bans the key.
        banned: bool,
        /// How many warnings about the block of a key that holds a forwarder the
        /// node logged so far.
        forwarder_warnings: usize,
    }

    const NOT_BLOCKED: Expected = Expected {
        blocked: false,
        neighbour_refused: false,
        banned: false,
        forwarder_warnings: 0,
    };

    const BLOCKED_AND_BANNED: Expected = Expected {
        blocked: true,
        neighbour_refused: true,
        banned: true,
        forwarder_warnings: 0,
    };

    const BLOCKED_WITH_NO_LINE: Expected = Expected {
        blocked: true,
        neighbour_refused: true,
        banned: false,
        forwarder_warnings: 1,
    };

    /// The clients that a firewall which acts on `lines` bans: each client
    /// whose last line is `client_blocked`.
    fn banned_by_the_block_lines(lines: &[String]) -> BTreeSet<String> {
        let mut banned = BTreeSet::new();
        for line in lines {
            if let Some((_, block)) = line.split_once("client_blocked client=") {
                let client = block.split(' ').next().expect("the line names the client");
                banned.insert(client.to_string());
            } else if let Some((_, client)) = line.split_once("client_unblocked client=") {
                banned.remove(client);
            }
        }
        banned
    }

    /// Asserts the goals of the block lines for the key of `row`, after the
    /// node wrote `lines`:
    /// - the blocklist lists the key, and the node refuses the neighbour, as `expected` says;
    /// - while the allow rule of the row is in force, the node serves the allowed address by it,
    ///   also while it blocks the key;
    /// - a firewall that acts on `lines` bans the key as `expected` says, so a ban that an earlier
    ///   line set ends with a `client_unblocked` line;
    /// - in every case, the firewall bans no key that the blocklist does not list, nor a key that
    ///   the allow rule of the row holds whole while it is in force;
    /// - the node logged no warning, except the warnings about the block of a key that holds a
    ///   forwarder.
    ///
    /// The events of these tests change no gas balance or answer of a request
    /// that the node serves, so this does not read them.
    fn assert_the_block_line_goals(
        controller: &TrafficController,
        row: &KeyRow,
        lines: &[String],
        expected: Expected,
    ) {
        let context = format!("{}, {expected:?}, lines: {lines:#?}", row.key);
        let blocked = controller
            .blocklist(100)
            .clients
            .into_iter()
            .map(|block| block.client)
            .collect::<BTreeSet<_>>();
        let banned = banned_by_the_block_lines(lines);
        let allow_rule = parse_access_rule(row.allow_rule).unwrap();
        let allow_rule_in_force = controller.access_rules().rules.contains(&AccessRule {
            action: AccessRuleAction::Allow,
            network: allow_rule.to_string(),
        });
        let key = row
            .key
            .parse::<IpNet>()
            .unwrap_or_else(|_| IpNet::from(address(row.key)));

        assert_eq!(blocked.contains(row.key), expected.blocked, "{context}");
        assert_eq!(
            controller.check(&Some(row.neighbour), &None).is_err(),
            expected.neighbour_refused,
            "{context}"
        );
        if allow_rule_in_force {
            assert!(
                controller
                    .check(&Some(row.allowed), &None)
                    .is_ok_and(|client| client.allowed),
                "{context}"
            );
            assert!(
                !(allow_rule.contains(&key) && banned.contains(row.key)),
                "a firewall bans a key that an allow rule serves whole: {context}"
            );
        }
        assert_eq!(banned.contains(row.key), expected.banned, "{context}");
        assert!(
            banned.is_subset(&blocked),
            "a firewall bans a client that the node does not block: {context}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains(" WARN ") && !line.contains("A policy blocked")),
            "{context}"
        );
    }

    /// How many `client_unblocked` lines of `key` `lines` holds.
    fn unblock_lines_of(key: &str, lines: &[String]) -> usize {
        let line = format!("client_unblocked client={key}");
        lines
            .iter()
            .filter(|logged| logged.ends_with(&line))
            .count()
    }

    /// The address that breaches a policy decides: a breach blocks the whole
    /// key, with its block line, unless an allow rule decides for that
    /// address. An allow rule for another address of the key does not count.
    /// The address is checked before the allow rule goes in and tallied
    /// after, so the decision is the one at the tally. Under dry run, the
    /// block gets its line when dry run goes off.
    #[tokio::test]
    async fn a_breach_blocks_the_key_unless_an_allow_rule_decides_for_the_breaching_address() {
        let rows = [
            (ipv4_key(), CLIENT, NOT_BLOCKED),
            (
                ipv6_key_that_an_allow_rule_serves_whole(),
                address("2001:db8:1:2::5"),
                NOT_BLOCKED,
            ),
            (
                ipv6_key_with_an_allowed_address_inside(),
                address("2001:db8:1:2::5"),
                BLOCKED_AND_BANNED,
            ),
            (
                ipv6_key_with_an_allowed_address_inside(),
                address("2001:db8:1:2::7"),
                NOT_BLOCKED,
            ),
            (
                ipv6_56_key_with_an_allowed_60_inside(),
                address("2001:db8:1:5::1"),
                BLOCKED_AND_BANNED,
            ),
            (
                ipv6_56_key_with_an_allowed_60_inside(),
                address("2001:db8:1:27::1"),
                NOT_BLOCKED,
            ),
        ];
        for (row, breaching, expected) in rows {
            for dry_run in [false, true] {
                let context = format!("{breaching}, dry run {dry_run}");
                let controller = controller_for(&row, dry_run, false);
                let checked_client = controller.check(&Some(breaching), &None).unwrap();
                let log = CapturedLog::default();
                capture_plain_into(&log, || {
                    controller
                        .add_access_rule(AccessRuleAction::Allow, row.allow_rule)
                        .unwrap();
                    tally_breaching(&checked_client, PolicyKind::Spam);
                });
                assert_eq!(controller.metrics.tallies.get(), 1, "{context}");
                if dry_run {
                    let under_dry_run = Expected {
                        neighbour_refused: false,
                        banned: false,
                        ..expected
                    };
                    assert_the_block_line_goals(&controller, &row, &log.lines(), under_dry_run);
                    capture_plain_into(&log, || set_dry_run(&controller, false));
                }
                assert_the_block_line_goals(&controller, &row, &log.lines(), expected);
            }
        }
    }

    /// A rule change lifts the block of a key that an allow rule decides for
    /// as a whole, so a breach makes no such block either: also one of an
    /// address that a deny rule before it decides for, checked before the rules
    /// go in and tallied after.
    #[tokio::test]
    async fn a_breach_makes_no_block_of_a_key_that_an_allow_rule_decides_for_as_a_whole() {
        let row = KeyRow {
            ipv6_prefix_len: 64,
            key: "2001:db8:1:2::/64",
            allow_rule: "2001:db8:1:2::/64",
            neighbour: address("2001:db8:1:2::9"),
            allowed: address("2001:db8:1:2::9"),
        };
        let breaching = address("2001:db8:1:2::5");
        for dry_run in [false, true] {
            let context = format!("dry run {dry_run}");
            let controller = controller_for(&row, dry_run, false);
            let checked_client = controller.check(&Some(breaching), &None).unwrap();
            let log = CapturedLog::default();
            capture_plain_into(&log, || {
                controller
                    .add_access_rule(AccessRuleAction::Allow, row.allow_rule)
                    .unwrap();
                controller
                    .add_access_rule(AccessRuleAction::Deny, "2001:db8:1:2::5")
                    .unwrap();
                tally_breaching(&checked_client, PolicyKind::Spam);
            });
            assert_eq!(controller.metrics.tallies.get(), 1, "{context}");
            // Also under dry run: dry run going off would drop such a block.
            assert_the_block_line_goals(&controller, &row, &log.lines(), NOT_BLOCKED);
            if dry_run {
                capture_plain_into(&log, || set_dry_run(&controller, false));
            }
            assert_the_block_line_goals(&controller, &row, &log.lines(), NOT_BLOCKED);
            assert!(
                controller.check(&Some(breaching), &None).is_err(),
                "the deny rule refuses the address, {context}"
            );
        }
    }

    /// A rule change lifts a block only where an allow rule then decides for
    /// the whole key: an allow rule that holds the key lifts the block and
    /// its ban with one `client_unblocked` line, while an allow rule for part
    /// of the key leaves both. A block under dry run that the rule leaves gets
    /// its line when dry run goes off. A later rule change changes neither.
    #[tokio::test]
    async fn an_allow_rule_lifts_a_block_only_when_it_decides_for_the_whole_key() {
        for (row, lifted) in [
            (ipv4_key(), true),
            (ipv6_key_that_an_allow_rule_serves_whole(), true),
            (ipv6_key_with_an_allowed_address_inside(), false),
            (ipv6_56_key_with_an_allowed_60_inside(), false),
        ] {
            for dry_run in [false, true] {
                let context = format!("{}, dry run {dry_run}", row.key);
                let controller = controller_for(&row, dry_run, false);
                let log = CapturedLog::default();
                capture_plain_into(&log, || breach_of(&controller, row.neighbour));
                let blocked = Expected {
                    neighbour_refused: !dry_run,
                    banned: !dry_run,
                    ..BLOCKED_AND_BANNED
                };
                assert_the_block_line_goals(&controller, &row, &log.lines(), blocked);

                capture_plain_into(&log, || {
                    controller
                        .add_access_rule(AccessRuleAction::Allow, row.allow_rule)
                        .unwrap();
                });
                let after_the_rule = if lifted { NOT_BLOCKED } else { blocked };
                assert_the_block_line_goals(&controller, &row, &log.lines(), after_the_rule);

                if dry_run {
                    capture_plain_into(&log, || set_dry_run(&controller, false));
                }
                capture_plain_into(&log, || {
                    controller
                        .add_access_rule(AccessRuleAction::Deny, "192.0.2.1")
                        .unwrap();
                });
                let expected = if lifted {
                    NOT_BLOCKED
                } else {
                    BLOCKED_AND_BANNED
                };
                assert_the_block_line_goals(&controller, &row, &log.lines(), expected);
                assert_eq!(
                    unblock_lines_of(row.key, &log.lines()),
                    usize::from(lifted && !dry_run),
                    "{context}: {:#?}",
                    log.lines()
                );
            }
        }
    }

    /// The thresholds that the node clamps at start are the ones that
    /// `with_thresholds_clamped` clamps, to the same value.
    #[tokio::test]
    async fn thresholds_are_clamped_as_the_node_clamps_them() {
        let high = |threshold| {
            PolicyType::FreqThreshold(FreqThresholdConfig {
                client_threshold: threshold,
                proxied_client_threshold: threshold,
                burst_secs: 5,
                ..Default::default()
            })
        };
        let mut policy_config = PolicyConfig {
            spam_policy_type: high(5_000_000_000),
            error_policy_type: high(MAX_CLIENT_THRESHOLD - 1),
            ..Default::default()
        };
        let PolicyType::FreqThreshold(spam) = &mut policy_config.spam_policy_type else {
            unreachable!("the spam policy is freq-threshold");
        };
        spam.response_items_threshold = Some(5_000_000_000);
        spam.rendered_fields_threshold = Some(MAX_CLIENT_THRESHOLD - 1);
        let clamped = with_thresholds_clamped(&policy_config);
        let count_thresholds = |policy_type: &PolicyType| match policy_type {
            PolicyType::FreqThreshold(config) => (
                config.response_items_threshold,
                config.rendered_fields_threshold,
            ),
            _ => panic!("the policies of the test are freq-threshold"),
        };
        assert_eq!(
            count_thresholds(&clamped.spam_policy_type),
            (Some(MAX_CLIENT_THRESHOLD), Some(MAX_CLIENT_THRESHOLD - 1))
        );
        let thresholds = |policy_type: &PolicyType| match policy_type {
            PolicyType::FreqThreshold(config) => {
                (config.client_threshold, config.proxied_client_threshold)
            }
            _ => panic!("the policies of the test are freq-threshold"),
        };
        assert_eq!(
            thresholds(&clamped.spam_policy_type),
            (MAX_CLIENT_THRESHOLD, MAX_CLIENT_THRESHOLD)
        );
        assert_eq!(
            thresholds(&clamped.error_policy_type),
            (MAX_CLIENT_THRESHOLD - 1, MAX_CLIENT_THRESHOLD - 1)
        );
        let node = TrafficController::init_for_test(policy_config).runtime_policy_config();
        assert_eq!(
            thresholds(&node.spam_policy_type).0,
            thresholds(&clamped.spam_policy_type).0
        );
        assert_eq!(
            count_thresholds(&node.spam_policy_type),
            count_thresholds(&clamped.spam_policy_type)
        );
        let test_policy = PolicyConfig {
            spam_policy_type: PolicyType::TestNConnIP(5_000_000_000),
            ..Default::default()
        };
        assert!(matches!(
            with_thresholds_clamped(&test_policy).spam_policy_type,
            PolicyType::TestNConnIP(5_000_000_000)
        ));
    }

    #[tokio::test]
    async fn canonical_access_rules_are_the_rules_the_admin_api_reports() {
        let rule = |action, network: &str| AccessRule {
            action,
            network: network.to_string(),
        };
        let rules = AccessRules {
            rules: vec![
                rule(AccessRuleAction::Deny, "2001:db8::1"),
                rule(AccessRuleAction::Allow, "203.0.113.7"),
                rule(AccessRuleAction::Deny, "::ffff:198.51.100.0/120"),
                rule(AccessRuleAction::Allow, "::ffff:10.0.0.0/104"),
            ],
            default: DefaultAction::Deny,
            forwarders: vec![Forwarder::new("::ffff:10.0.0.0/120")],
            max_hops: 2,
        };
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: rules.clone(),
            ..Default::default()
        });
        let canonical = canonical_access_rules(&rules).unwrap();
        assert_eq!(canonical, controller.access_rules());
        assert_eq!(
            canonical.rules,
            [
                rule(AccessRuleAction::Deny, "2001:db8::1/128"),
                rule(AccessRuleAction::Allow, "203.0.113.7/32"),
                rule(AccessRuleAction::Deny, "198.51.100.0/24"),
                rule(AccessRuleAction::Allow, "10.0.0.0/8"),
            ]
        );
        assert_eq!(canonical.forwarders, [Forwarder::new("10.0.0.0/24")]);
        let error = canonical_access_rules(&AccessRules {
            rules: vec![rule(AccessRuleAction::Deny, "10.0.0.300")],
            ..Default::default()
        })
        .unwrap_err();
        assert!(error.starts_with("access rule \"10.0.0.300\""), "{error}");
    }

    /// A key that holds the listed forwarder `2001:db8:1:2::5`, with the
    /// neighbour `2001:db8:1:2::9`. Its allow rule, for another address of the
    /// key, is in force only where a test adds it.
    fn ipv6_key_with_a_forwarder_inside() -> (KeyRow, IpAddr) {
        let row = KeyRow {
            ipv6_prefix_len: 64,
            key: "2001:db8:1:2::/64",
            allow_rule: "2001:db8:1:2::7",
            neighbour: address("2001:db8:1:2::9"),
            allowed: address("2001:db8:1:2::7"),
        };
        (row, address("2001:db8:1:2::5"))
    }

    /// A controller as [`controller_for`] gives it, with `forwarder` as a
    /// forwarder.
    fn controller_with_a_forwarder_for(
        row: &KeyRow,
        forwarder: IpAddr,
        dry_run: bool,
        with_allow_rule: bool,
    ) -> TrafficController {
        let mut policy_config = policy_config_for(row, dry_run, with_allow_rule);
        policy_config.access_rules.forwarders = vec![Forwarder::new(forwarder.to_string())];
        TrafficController::init_for_test(policy_config)
    }

    /// Asserts the goals of [`assert_the_block_line_goals`] for the key of
    /// `row`, which holds the listed forwarder `forwarder`. It asserts these:
    /// - a request in which the forwarder names a user is served, whatever the block;
    /// - a request of the forwarder with no header, which takes the forwarder as the client, is
    ///   refused when the block refuses its key;
    /// - a firewall bans no key that holds a forwarder, since that would cut off the users that it
    ///   names;
    /// - the node logged the warning `warning` about the block, as many times as `expected` says.
    fn assert_the_block_line_goals_with_a_forwarder(
        controller: &TrafficController,
        row: &KeyRow,
        forwarder: IpAddr,
        lines: &[String],
        expected: Expected,
        warning: &str,
    ) {
        let context = format!("{}, {expected:?}, lines: {lines:#?}", row.key);
        assert_the_block_line_goals(controller, row, lines, expected);
        assert_eq!(
            check_request(controller, forwarder, &[]).is_err(),
            expected.neighbour_refused,
            "a request with no header: {context}"
        );
        assert!(
            check_request(controller, forwarder, &[(XFF, b"198.51.100.7")]).is_ok(),
            "a request that names a user: {context}"
        );
        assert!(
            !banned_by_the_block_lines(lines).contains(row.key),
            "a firewall bans a forwarder: {context}"
        );
        let warnings = lines
            .iter()
            .filter(|line| line.contains("A policy blocked"))
            .collect::<Vec<_>>();
        assert_eq!(warnings.len(), expected.forwarder_warnings, "{context}");
        for line in warnings {
            assert!(
                line.ends_with(&format!(
                    " WARN iota_traffic_controller::block_log: {warning}"
                )),
                "{context}"
            );
        }
    }

    /// A breach of the neighbour of a forwarder blocks the key with a warning
    /// and no block line. The block refuses the requests that take the
    /// forwarder as the client, and no request in which it names a user. A
    /// breach of a key that holds no forwarder still logs its line.
    #[tokio::test]
    async fn a_breach_inside_the_key_of_a_forwarder_blocks_it_with_a_warning_and_no_block_line() {
        let (row, forwarder) = ipv6_key_with_a_forwarder_inside();
        let controller = controller_with_a_forwarder_for(&row, forwarder, false, false);
        let log = capture_plain(|| breach_of(&controller, row.neighbour));
        assert_the_block_line_goals_with_a_forwarder(
            &controller,
            &row,
            forwarder,
            &log.lines(),
            BLOCKED_WITH_NO_LINE,
            BLOCKED_PREFIX_OF_THE_FORWARDER_INSIDE,
        );

        let log = capture_plain(|| breach_of(&controller, address("2001:db8:1:3::9")));
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=2001:db8:1:3::/64 reason=spam ttl_secs=120"),
            "{line}"
        );
    }

    /// A block of the key of a forwarder under dry run logs its warning, and no
    /// block line, when dry run goes off, also when an allow rule for another
    /// address of the key went in meanwhile. An unblock still logs its unblock
    /// line, as every unblock does, so that a firewall can lift a ban from
    /// before the forwarder was listed.
    #[tokio::test]
    async fn dry_run_going_off_logs_the_warning_for_the_key_of_a_forwarder_and_an_unblock_logs_a_line()
     {
        for add_allow_rule in [false, true] {
            let (row, forwarder) = ipv6_key_with_a_forwarder_inside();
            let controller = controller_with_a_forwarder_for(&row, forwarder, true, false);
            let log = CapturedLog::default();
            capture_plain_into(&log, || {
                breach_of(&controller, row.neighbour);
                if add_allow_rule {
                    controller
                        .add_access_rule(AccessRuleAction::Allow, row.allow_rule)
                        .unwrap();
                }
            });
            let under_dry_run = Expected {
                neighbour_refused: false,
                forwarder_warnings: 0,
                ..BLOCKED_WITH_NO_LINE
            };
            assert_the_block_line_goals_with_a_forwarder(
                &controller,
                &row,
                forwarder,
                &log.lines(),
                under_dry_run,
                BLOCKED_PREFIX_OF_THE_FORWARDER_INSIDE,
            );

            capture_plain_into(&log, || set_dry_run(&controller, false));
            assert_the_block_line_goals_with_a_forwarder(
                &controller,
                &row,
                forwarder,
                &log.lines(),
                BLOCKED_WITH_NO_LINE,
                BLOCKED_PREFIX_OF_THE_FORWARDER_INSIDE,
            );

            capture_plain_into(&log, || {
                assert!(controller.unblock_client(row.key).unwrap().outcome);
            });
            assert_the_block_line_goals_with_a_forwarder(
                &controller,
                &row,
                forwarder,
                &log.lines(),
                Expected {
                    forwarder_warnings: 1,
                    ..NOT_BLOCKED
                },
                BLOCKED_PREFIX_OF_THE_FORWARDER_INSIDE,
            );
            assert_eq!(unblock_lines_of(row.key, &log.lines()), 1, "{}", row.key);
        }
    }

    /// The reason that the blocklist and the block line give a block after a
    /// breach of `limit`.
    fn count_limit_reason(limit: CountLimit) -> BlockReason {
        limit.block_reason()
    }

    /// Charges `count` for `limit` in one request of `client`, which the
    /// node checks first. The node tallies no request that it refuses, nor one
    /// that an allow rule serves.
    fn charge_count(controller: &TrafficController, client: IpAddr, limit: CountLimit, count: u32) {
        if let Ok(checked_client) = controller.check(&Some(client), &None) {
            let (response_items, rendered_fields) = counts_for(limit, count);
            checked_client.tally_with_response_counts(
                Weight::one(),
                None,
                response_items,
                rendered_fields,
            );
        }
    }

    /// Asserts the goals of [`assert_the_block_line_goals`] for the key of
    /// `row` after a breach of `limit`, and that the blocklist and each block
    /// line of the key give the reason of the limit.
    fn assert_the_count_limit_goals(
        controller: &TrafficController,
        row: &KeyRow,
        lines: &[String],
        expected: Expected,
        limit: CountLimit,
    ) {
        assert_the_block_line_goals(controller, row, lines, expected);
        let reason = count_limit_reason(limit);
        let context = format!("{}, {limit:?}, lines: {lines:#?}", row.key);
        for block in controller.blocklist(100).clients {
            if block.client == row.key {
                assert_eq!(block.reason, reason, "{context}");
            }
        }
        let line_of_the_key = format!("client_blocked client={} ", row.key);
        for line in lines.iter().filter(|line| line.contains(&line_of_the_key)) {
            assert!(line.contains(&format!(" reason={reason} ")), "{context}");
        }
    }

    /// A breach of a count limit blocks the key of its client. The block
    /// line follows the rules of every other breach. Two addresses of one
    /// key, also an IPv4 address and its IPv4-mapped form, share the cells of
    /// the limit, and an allow rule that serves the whole key keeps it from
    /// being charged.
    #[tokio::test]
    async fn a_breach_of_a_count_limit_blocks_the_key_of_its_client() {
        let second_address_of_the_ipv6_key = address("2001:db8:1:2::9");
        for limit in CountLimit::ALL {
            for (row, with_allow_rule, second_address, expected) in [
                (
                    ipv4_key(),
                    false,
                    address("::ffff:10.0.0.1"),
                    BLOCKED_AND_BANNED,
                ),
                (
                    ipv6_key_that_an_allow_rule_serves_whole(),
                    false,
                    second_address_of_the_ipv6_key,
                    BLOCKED_AND_BANNED,
                ),
                (
                    ipv6_key_with_an_allowed_address_inside(),
                    true,
                    second_address_of_the_ipv6_key,
                    BLOCKED_AND_BANNED,
                ),
                (
                    ipv6_key_that_an_allow_rule_serves_whole(),
                    true,
                    second_address_of_the_ipv6_key,
                    NOT_BLOCKED,
                ),
            ] {
                let controller = TrafficController::init_for_test(PolicyConfig {
                    spam_policy_type: count_limited(limit, 10),
                    ..policy_config_for(&row, false, with_allow_rule)
                });
                // Each charge takes 60 of the burst of 100, so only the
                // second one breaches, and only when both share the cells.
                let log = capture_plain(|| {
                    for client in [row.neighbour, second_address] {
                        charge_count(&controller, client, limit, 60);
                    }
                });
                assert_the_count_limit_goals(&controller, &row, &log.lines(), expected, limit);
            }
        }
    }

    /// A user that a forwarder names is charged as the user: a breach blocks
    /// the user, with its block line as for any client, and leaves the
    /// forwarder and its other users served. A listed forwarder is the client
    /// of its own requests, and a count limit charges it for them as any
    /// client: a breach blocks the forwarder, with the warning and no block
    /// line, and the block refuses its own requests, not the users it names.
    #[tokio::test]
    async fn a_count_limit_charges_a_user_that_a_forwarder_names_as_the_user() {
        for limit in CountLimit::ALL {
            let (response_items, rendered_fields) = counts_for(limit, 101);
            let controller_with_a_forwarder = || {
                let mut policy_config = PolicyConfig {
                    spam_policy_type: count_limited(limit, 10),
                    ..policy_config(false, PolicyKind::Spam)
                };
                policy_config.access_rules.forwarders = vec![Forwarder::new(FORWARDER.to_string())];
                TrafficController::init_for_test(policy_config)
            };
            let context = format!("{limit:?}");

            let controller = controller_with_a_forwarder();
            let log = capture_plain(|| {
                check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.7")])
                    .expect("the user is served")
                    .tally_with_response_counts(
                        Weight::one(),
                        None,
                        response_items,
                        rendered_fields,
                    );
            });
            let [line] = log.block_lines().try_into().unwrap();
            assert!(
                line.ends_with(&format!(
                    "client_blocked client=198.51.100.7 reason={} ttl_secs=120",
                    count_limit_reason(limit)
                )),
                "{context}: {line}"
            );
            assert!(check_request(&controller, USER, &[]).is_err(), "{context}");
            let [blocked] = controller.blocklist(10).clients.try_into().unwrap();
            assert_eq!(
                (blocked.client, blocked.reason),
                (USER.to_string(), count_limit_reason(limit)),
                "{context}"
            );
            for fields in [&[(XFF, &b"198.51.100.8"[..])][..], &[]] {
                assert!(
                    check_request(&controller, FORWARDER, fields).is_ok(),
                    "{context}: another user of the forwarder, and the forwarder itself, are served"
                );
            }

            let controller = controller_with_a_forwarder();
            let own_request =
                check_request(&controller, FORWARDER, &[]).expect("the forwarder is served");
            let log = capture_plain(|| {
                own_request.tally_with_response_counts(
                    Weight::one(),
                    None,
                    response_items,
                    rendered_fields,
                );
            });
            assert_eq!(log.block_lines(), Vec::<String>::new(), "{context}");
            assert_eq!(
                block_warnings(&log),
                [format!(
                    "A policy blocked the forwarder 10.0.0.5 for 120 seconds because of {}. The \
                     node refuses every request that takes it as the client until the block \
                     ends. It still serves the users that a forwarder names outside the \
                     blocked key. It logs no block line, so that a firewall does not ban \
                     the forwarder.",
                    count_limit_reason(limit)
                )],
                "{context}"
            );
            let [blocked] = controller.blocklist(10).clients.try_into().unwrap();
            assert_eq!(
                (blocked.client, blocked.reason),
                (FORWARDER.to_string(), count_limit_reason(limit)),
                "{context}"
            );
            assert!(
                check_request(&controller, FORWARDER, &[]).is_err(),
                "{context}: the own request of the blocked forwarder is refused"
            );
            assert!(
                check_request(&controller, FORWARDER, &[(XFF, b"198.51.100.8")]).is_ok(),
                "{context}: a user that the blocked forwarder names is served"
            );
        }
    }

    /// The requests that a user sends itself and the requests in which a
    /// forwarder names it share the cells of a count limit. A breach in its
    /// own request logs the block line.
    #[tokio::test]
    async fn the_own_requests_of_a_user_and_those_that_a_forwarder_names_share_a_count_limit() {
        for limit in CountLimit::ALL {
            let mut policy_config = PolicyConfig {
                spam_policy_type: count_limited(limit, 10),
                ..policy_config(false, PolicyKind::Spam)
            };
            policy_config.access_rules.forwarders = vec![Forwarder::new(FORWARDER.to_string())];
            let controller = TrafficController::init_for_test(policy_config);
            let (response_items, rendered_fields) = counts_for(limit, 60);
            let log = capture_plain(|| {
                check_request_forwarded_for_client(&controller)
                    .expect("the user is served")
                    .tally_with_response_counts(
                        Weight::one(),
                        None,
                        response_items,
                        rendered_fields,
                    );
                charge_count(&controller, CLIENT, limit, 60);
            });
            let [line] = log.block_lines().try_into().unwrap();
            assert!(
                line.ends_with(&format!(
                    "client_blocked client=10.0.0.1 reason={} ttl_secs=120",
                    count_limit_reason(limit)
                )),
                "{line}"
            );
            assert!(check_request_forwarded_for_client(&controller).is_err());
        }
    }

    /// A request that breaches the request limit and a count limit blocks
    /// with the reason `spam`. Of the count limits, the response-item limit
    /// gives the reason when both breach. A breach of a count limit does not
    /// give its reason to the block of a client behind a fullnode, which only
    /// the request limit blocks.
    #[tokio::test]
    async fn a_request_that_breaches_several_limits_blocks_with_the_reason_of_the_first() {
        let behind_a_fullnode = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        for (client_threshold, response_items, rendered_fields, reason) in [
            (0, 1, 1, BlockReason::Spam),
            (0, 0, 0, BlockReason::Spam),
            (1_000_000, 1, 1, BlockReason::ResponseItems),
            (1_000_000, 1, 0, BlockReason::ResponseItems),
            (1_000_000, 0, 1, BlockReason::RenderedFields),
        ] {
            let context = format!("{client_threshold}, {response_items}, {rendered_fields}");
            let controller = TrafficController::init_for_test(PolicyConfig {
                spam_policy_type: PolicyType::FreqThreshold(FreqThresholdConfig {
                    client_threshold,
                    // Blocks every client behind a fullnode.
                    proxied_client_threshold: 0,
                    burst_secs: 10,
                    response_items_threshold: Some(0),
                    rendered_fields_threshold: Some(0),
                }),
                ..policy_config(false, PolicyKind::Spam)
            });
            let mut tally =
                TrafficTally::new(Some(CLIENT), Some(behind_a_fullnode), None, Weight::one());
            tally.response_items = response_items;
            tally.rendered_fields = rendered_fields;
            let log = capture_plain(|| controller.tally(tally));
            let [line] = log.block_lines().try_into().unwrap();
            assert!(
                line.ends_with(&format!(
                    "client_blocked client=10.0.0.1 reason={reason} ttl_secs=120"
                )),
                "{context}: {line}"
            );
            let listed = controller
                .blocklist(10)
                .clients
                .into_iter()
                .map(|block| (block.client, block.proxied, block.reason))
                .collect::<Vec<_>>();
            assert_eq!(
                listed,
                [
                    ("10.0.0.1".to_string(), false, reason),
                    ("192.0.2.1".to_string(), true, BlockReason::Spam),
                ],
                "{context}"
            );
        }
    }

    #[tokio::test]
    async fn dry_run_serves_a_breach_of_a_count_limit_and_logs_it_when_dry_run_goes_off() {
        for kind in COUNT_KINDS {
            let PolicyKind::Count(limit) = kind else {
                unreachable!("a count kind");
            };
            let controller = TrafficController::init_for_test(policy_config(true, kind));
            let log = capture_plain(|| controller.tally(breach(kind)));
            assert_eq!(log.block_lines(), Vec::<String>::new(), "{kind:?}");
            let [listed] = controller.blocklist(10).clients.try_into().unwrap();
            assert_eq!(
                (listed.client.as_str(), listed.reason),
                ("10.0.0.1", count_limit_reason(limit)),
                "{kind:?}"
            );
            assert!(controller.check(&Some(CLIENT), &None).is_ok(), "{kind:?}");
            assert_eq!(
                controller.metrics.num_dry_run_blocked_requests.get(),
                1,
                "{kind:?}"
            );

            let log = capture_plain(|| turn_dry_run_off(&controller));
            let [line] = log.block_lines().try_into().unwrap();
            assert!(
                line.ends_with(&format!(
                    "client_blocked client=10.0.0.1 reason={} ttl_secs=120",
                    count_limit_reason(limit)
                )),
                "{line}"
            );
            assert!(controller.check(&Some(CLIENT), &None).is_err(), "{kind:?}");
        }
    }

    /// The count limits charge only the tallies that the spam policy samples,
    /// as the request limit does.
    #[tokio::test]
    async fn the_count_limits_charge_only_the_tallies_that_the_spam_policy_samples() {
        for kind in COUNT_KINDS {
            for (spam_sample_rate, spam_weight, charged) in [
                (Weight::one(), Weight::one(), true),
                (Weight::zero(), Weight::one(), false),
                (Weight::one(), Weight::zero(), false),
            ] {
                let context = format!(
                    "{kind:?}, rate {}, weight {}",
                    spam_sample_rate.value(),
                    spam_weight.value()
                );
                let controller = TrafficController::init_for_test(PolicyConfig {
                    spam_sample_rate,
                    ..policy_config(false, kind)
                });
                let mut tally = breach(kind);
                tally.spam_weight = spam_weight;
                controller.tally(tally);
                assert_eq!(controller.metrics.tallies.get(), 1, "{context}");
                assert_eq!(
                    controller.metrics.tally_handled.get(),
                    u64::from(charged),
                    "{context}"
                );
                assert_eq!(
                    controller.check(&Some(CLIENT), &None).is_err(),
                    charged,
                    "{context}"
                );
            }
        }
    }

    /// A charge of counts alone is one tally for each call, and the spam
    /// policy samples it as it samples any tally. It charges no request limit,
    /// so any number of them leaves the request limit as it was.
    #[tokio::test]
    async fn a_charge_of_counts_alone_is_sampled_per_tally_and_charges_no_request() {
        for limit in CountLimit::ALL {
            for (spam_sample_rate, charged) in [(Weight::one(), true), (Weight::zero(), false)] {
                let context = format!("{limit:?}, rate {}", spam_sample_rate.value());
                // The request limit holds one cell, and the count limit breaches
                // on any charge.
                let PolicyType::FreqThreshold(mut spam) = count_limited(limit, 0) else {
                    unreachable!()
                };
                spam.client_threshold = 1;
                spam.burst_secs = 1;
                let controller = TrafficController::init_for_test(PolicyConfig {
                    spam_policy_type: PolicyType::FreqThreshold(spam),
                    spam_sample_rate,
                    connection_blocklist_ttl_sec: 120,
                    dry_run: false,
                    ..PolicyConfig::default()
                });
                let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
                let (response_items, rendered_fields) = counts_for(limit, 1);
                for _ in 0..3 {
                    checked_client.tally_response_counts_only(response_items, rendered_fields);
                }
                assert_eq!(controller.metrics.tallies.get(), 3, "{context}");
                assert_eq!(
                    controller.metrics.tally_handled.get(),
                    if charged { 3 } else { 0 },
                    "{context}"
                );
                assert_eq!(
                    controller.check(&Some(CLIENT), &None).is_err(),
                    charged,
                    "{context}: the count limit"
                );
            }
        }
    }

    /// Counts alone never charge the request limit: with a count limit that
    /// never breaches, the one cell of the request limit is still there after
    /// many of them.
    #[tokio::test]
    async fn a_charge_of_counts_alone_leaves_the_request_limit_as_it_was() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: PolicyType::FreqThreshold(FreqThresholdConfig {
                client_threshold: 1,
                burst_secs: 1,
                response_items_threshold: Some(1_000_000),
                rendered_fields_threshold: Some(1_000_000),
                ..Default::default()
            }),
            spam_sample_rate: Weight::one(),
            connection_blocklist_ttl_sec: 120,
            dry_run: false,
            ..PolicyConfig::default()
        });
        let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
        for _ in 0..5 {
            checked_client.tally_response_counts_only(1, 1);
        }
        assert!(controller.check(&Some(CLIENT), &None).is_ok());
        checked_client.tally(Weight::one(), None);
        assert!(controller.check(&Some(CLIENT), &None).is_ok());
        checked_client.tally(Weight::one(), None);
        assert!(controller.check(&Some(CLIENT), &None).is_err());
    }

    /// A tally that carries counts of 0 charges no count limit, also at a
    /// threshold of 0, which breaches on any charge.
    #[tokio::test]
    async fn a_tally_with_no_counts_charges_no_count_limit() {
        for kind in COUNT_KINDS {
            let controller = TrafficController::init_for_test(policy_config(false, kind));
            let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
            for _ in 0..3 {
                checked_client.tally(Weight::one(), None);
            }
            assert_eq!(controller.metrics.tally_handled.get(), 3, "{kind:?}");
            assert!(controller.check(&Some(CLIENT), &None).is_ok(), "{kind:?}");

            tally_breaching(&checked_client, kind);
            assert!(controller.check(&Some(CLIENT), &None).is_err(), "{kind:?}");
        }
    }

    /// A count limit charges the direct client of a tally only: not a client
    /// whose IP the node could not resolve, nor a client behind a fullnode.
    #[tokio::test]
    async fn a_count_limit_charges_neither_an_unresolved_client_nor_a_client_behind_a_fullnode() {
        for kind in COUNT_KINDS {
            let controller = TrafficController::init_for_test(policy_config(false, kind));
            for _ in 0..3 {
                tally_breaching(&controller.check(&None, &None).unwrap(), kind);
                let mut behind_a_fullnode = breach(kind);
                behind_a_fullnode.direct = None;
                behind_a_fullnode.through_fullnode = Some(CLIENT);
                controller.tally(behind_a_fullnode);
            }
            assert_eq!(controller.metrics.tally_handled.get(), 6, "{kind:?}");
            assert_eq!(
                controller.blocklist(10),
                BlockedClients::default(),
                "{kind:?}"
            );
            assert!(controller.check(&None, &None).is_ok(), "{kind:?}");
            assert!(controller.check(&None, &Some(CLIENT)).is_ok(), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn an_unblock_resets_the_count_limits_of_the_client() {
        for limit in CountLimit::ALL {
            let controller = TrafficController::init_for_test(PolicyConfig {
                spam_policy_type: count_limited(limit, 10),
                ..policy_config(false, PolicyKind::Spam)
            });
            // The burst is 100.
            charge_count(&controller, CLIENT, limit, 60);
            charge_count(&controller, CLIENT, limit, 60);
            assert!(controller.check(&Some(CLIENT), &None).is_err(), "{limit:?}");

            assert!(controller.unblock_client("10.0.0.1").unwrap().outcome);
            // 40 cells were left before the unblock.
            charge_count(&controller, CLIENT, limit, 60);
            assert!(controller.check(&Some(CLIENT), &None).is_ok(), "{limit:?}");
            charge_count(&controller, CLIENT, limit, 60);
            assert!(controller.check(&Some(CLIENT), &None).is_err(), "{limit:?}");
        }
    }

    /// The count limits belong to the spam policy alone, and an error policy
    /// that sets one stops the node, as a config the node cannot apply does.
    #[tokio::test]
    async fn an_error_policy_with_a_count_limit_stops_the_node() {
        for limit in CountLimit::ALL {
            let policy_type = count_limited(limit, 10);
            let started = TrafficController::init_for_test(PolicyConfig {
                spam_policy_type: policy_type.clone(),
                ..Default::default()
            });
            assert_eq!(
                started.policies.spam.count_limit_settings(limit),
                Some(CountLimitSettings {
                    threshold: Some(10),
                    enabled: true
                })
            );

            let panic = std::panic::catch_unwind(|| {
                TrafficController::init_for_test(PolicyConfig {
                    error_policy_type: policy_type,
                    ..Default::default()
                })
            })
            .expect_err("the node does not start");
            let message = panic
                .downcast_ref::<&str>()
                .map(|message| message.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .expect("a panic message");
            assert_eq!(
                message,
                "error-policy-type takes no response-items-threshold or \
                 rendered-fields-threshold; only spam-policy-type limits them",
                "{limit:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_count_limit_gauges_show_the_thresholds_in_force() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: PolicyType::FreqThreshold(FreqThresholdConfig {
                response_items_threshold: Some(7),
                rendered_fields_threshold: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(controller.metrics.spam_response_items_threshold.get(), 7);
        assert_eq!(controller.metrics.spam_rendered_fields_threshold.get(), 0);

        for spam_policy_type in [
            PolicyType::FreqThreshold(FreqThresholdConfig::default()),
            PolicyType::TestNConnIP(5),
            PolicyType::NoOp,
        ] {
            let controller = TrafficController::init_for_test(PolicyConfig {
                spam_policy_type,
                ..Default::default()
            });
            assert_eq!(controller.metrics.spam_response_items_threshold.get(), -1);
            assert_eq!(controller.metrics.spam_rendered_fields_threshold.get(), -1);
        }
    }

    /// A request of the admin API that changes only `limit`, to `threshold`
    /// and `enabled`.
    fn count_limit_change(
        limit: CountLimit,
        threshold: Option<u64>,
        enabled: Option<bool>,
    ) -> TrafficControlReconfigParams {
        match limit {
            CountLimit::ResponseItems => TrafficControlReconfigParams {
                response_items_threshold: threshold,
                response_items_enabled: enabled,
                ..Default::default()
            },
            CountLimit::RenderedFields => TrafficControlReconfigParams {
                rendered_fields_threshold: threshold,
                rendered_fields_enabled: enabled,
                ..Default::default()
            },
        }
    }

    /// The threshold and whether it is on of `limit` in `state`, as the admin
    /// API answers them.
    fn count_limit_in(
        state: &TrafficControlReconfigParams,
        limit: CountLimit,
    ) -> (Option<u64>, Option<bool>) {
        match limit {
            CountLimit::ResponseItems => {
                (state.response_items_threshold, state.response_items_enabled)
            }
            CountLimit::RenderedFields => (
                state.rendered_fields_threshold,
                state.rendered_fields_enabled,
            ),
        }
    }

    /// A spam policy whose request limit no test reaches, with no count
    /// limit.
    fn without_count_limits() -> PolicyType {
        PolicyType::FreqThreshold(FreqThresholdConfig {
            client_threshold: 1_000_000,
            proxied_client_threshold: 1_000_000,
            burst_secs: 10,
            ..Default::default()
        })
    }

    /// The admin API turns a count limit on with a threshold alone, turns it
    /// off and on again with `enabled`, and keeps its threshold while it is
    /// off. The answer, the settings in force and the gauge show each step,
    /// and the other count limit stays as it was.
    #[tokio::test]
    async fn the_admin_api_turns_a_count_limit_on_and_off() {
        for limit in CountLimit::ALL {
            let [other] = CountLimit::ALL
                .into_iter()
                .filter(|other| *other != limit)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            let controller = TrafficController::init_for_test(PolicyConfig {
                spam_policy_type: without_count_limits(),
                ..policy_config(false, PolicyKind::Spam)
            });
            let breach_blocks = || {
                charge_count(&controller, CLIENT, limit, 1);
                let blocked = controller.check(&Some(CLIENT), &None).is_err();
                controller.unblock_client("10.0.0.1").unwrap();
                blocked
            };
            let gauge = |limit| count_limit_gauge(&controller.metrics, limit).get();
            assert_eq!(
                count_limit_in(&controller.get_current_state(), limit),
                (None, Some(false))
            );
            assert_eq!(gauge(limit), -1);
            assert!(!breach_blocks(), "{limit:?}");

            for (change, expected, gauge_value, blocks) in [
                ((Some(0), None), (Some(0), Some(true)), 0, true),
                ((None, Some(false)), (Some(0), Some(false)), -1, false),
                ((None, Some(true)), (Some(0), Some(true)), 0, true),
                ((Some(5), Some(false)), (Some(5), Some(false)), -1, false),
                ((Some(7), None), (Some(7), Some(true)), 7, false),
            ] {
                let context = format!("{limit:?}, {change:?}");
                let answer = controller
                    .admin_reconfigure(count_limit_change(limit, change.0, change.1))
                    .unwrap();
                assert_eq!(count_limit_in(&answer, limit), expected, "{context}");
                assert_eq!(
                    count_limit_in(&controller.get_current_state(), limit),
                    expected,
                    "{context}"
                );
                assert_eq!(gauge(limit), gauge_value, "{context}");
                assert_eq!(breach_blocks(), blocks, "{context}");
                assert_eq!(
                    count_limit_in(&answer, other),
                    (None, Some(false)),
                    "{context}"
                );
                assert_eq!(gauge(other), -1, "{context}");
            }
        }
    }

    /// A rejected change of a count limit applies nothing, not even the valid
    /// settings of the same request.
    #[tokio::test]
    async fn the_admin_api_rejects_a_count_limit_change_that_it_cannot_apply() {
        for limit in CountLimit::ALL {
            for (spam_policy_type, change, message) in [
                (
                    without_count_limits(),
                    (None, Some(true)),
                    "limit has no threshold to turn on",
                ),
                (
                    without_count_limits(),
                    (Some(MAX_CLIENT_THRESHOLD + 1), None),
                    "exceeds the maximum",
                ),
                (
                    PolicyType::NoOp,
                    (Some(10), None),
                    "only a freq-threshold spam policy has one",
                ),
                (
                    PolicyType::TestNConnIP(5),
                    (None, Some(false)),
                    "only a freq-threshold spam policy has one",
                ),
            ] {
                let context = format!("{limit:?}, {spam_policy_type:?}, {change:?}");
                let controller = TrafficController::init_for_test(PolicyConfig {
                    spam_policy_type,
                    ..policy_config(false, PolicyKind::Spam)
                });
                let before = controller.get_current_state();
                let gauges = || {
                    CountLimit::ALL.map(|limit| count_limit_gauge(&controller.metrics, limit).get())
                };
                let gauges_before = gauges();
                let result = controller.admin_reconfigure(TrafficControlReconfigParams {
                    dry_run: Some(true),
                    connection_blocklist_ttl_sec: Some(5),
                    ..count_limit_change(limit, change.0, change.1)
                });
                assert!(
                    matches!(&result, Err(IotaError::InvalidAdminRequest(text)) if text.contains(message)),
                    "{context}: {result:?}"
                );
                let after = controller.get_current_state();
                assert_eq!(
                    (after.dry_run, after.connection_blocklist_ttl_sec),
                    (before.dry_run, before.connection_blocklist_ttl_sec),
                    "{context}"
                );
                for limit in CountLimit::ALL {
                    assert_eq!(
                        count_limit_in(&after, limit),
                        count_limit_in(&before, limit),
                        "{context}"
                    );
                }
                assert_eq!(gauges(), gauges_before, "{context}");
            }
        }
    }

    /// A request with the settings in force keeps what the count limit
    /// counted for each client. A new threshold, or turning the limit off and
    /// on, starts each client again with its whole burst. Blocks in force
    /// stay.
    #[tokio::test]
    async fn the_same_count_limit_settings_keep_the_counts_and_a_change_resets_them() {
        let client = |last| IpAddr::V4(Ipv4Addr::new(10, 0, 0, last));
        for limit in CountLimit::ALL {
            let controller = TrafficController::init_for_test(PolicyConfig {
                spam_policy_type: count_limited(limit, 10),
                ..policy_config(false, PolicyKind::Spam)
            });
            let reconfigure = |threshold, enabled| {
                controller
                    .admin_reconfigure(count_limit_change(limit, threshold, enabled))
                    .unwrap();
            };
            let served = |client| controller.check(&Some(client), &None).is_ok();
            // Each charge takes 60 of a burst of 100, or of 110 at 11 per
            // second.
            let blocked = client(1);
            charge_count(&controller, blocked, limit, 60);
            charge_count(&controller, blocked, limit, 60);
            assert!(!served(blocked), "{limit:?}");

            let kept = client(2);
            charge_count(&controller, kept, limit, 60);
            reconfigure(Some(10), Some(true));
            charge_count(&controller, kept, limit, 60);
            assert!(!served(kept), "{limit:?}");

            for (reset, case, change) in [
                (client(3), "a new threshold", [(Some(11), None)].as_slice()),
                (
                    client(4),
                    "off and on",
                    &[(None, Some(false)), (None, Some(true))],
                ),
            ] {
                charge_count(&controller, reset, limit, 60);
                for (threshold, enabled) in change {
                    reconfigure(*threshold, *enabled);
                }
                charge_count(&controller, reset, limit, 60);
                assert!(served(reset), "{limit:?}, {case}");
            }
            assert!(!served(blocked), "{limit:?}");
            assert!(!served(kept), "{limit:?}");
        }
    }

    /// Turning a count limit off keeps the blocks that it made, with their
    /// reason. Under dry run the block line comes when dry run goes off.
    #[tokio::test]
    async fn turning_a_count_limit_off_keeps_the_blocks_that_it_made() {
        for kind in COUNT_KINDS {
            let PolicyKind::Count(limit) = kind else {
                unreachable!("a count kind");
            };
            for dry_run in [false, true] {
                let context = format!("{kind:?}, dry run {dry_run}");
                let controller = TrafficController::init_for_test(policy_config(dry_run, kind));
                let log = capture_plain(|| {
                    controller.tally(breach(kind));
                    controller
                        .admin_reconfigure(count_limit_change(limit, None, Some(false)))
                        .unwrap();
                    if dry_run {
                        turn_dry_run_off(&controller);
                    }
                });
                let [line] = log.block_lines().try_into().unwrap();
                assert!(
                    line.ends_with(&format!(
                        "client_blocked client=10.0.0.1 reason={} ttl_secs=120",
                        count_limit_reason(limit)
                    )),
                    "{context}: {line}"
                );
                let [listed] = controller.blocklist(10).clients.try_into().unwrap();
                assert_eq!(listed.reason, count_limit_reason(limit), "{context}");
                assert!(controller.check(&Some(CLIENT), &None).is_err(), "{context}");
            }
        }
    }

    /// A request that turns a count limit off with a threshold of 0 blocks no
    /// client, also with tallies at the same time: the tallies see the
    /// threshold of 0 only together with the limit turned off.
    #[tokio::test]
    async fn turning_a_count_limit_off_with_a_threshold_of_0_blocks_no_client_meanwhile() {
        for limit in CountLimit::ALL {
            let controller = TrafficController::init_for_test(PolicyConfig {
                spam_policy_type: count_limited(limit, 1_000_000),
                ..policy_config(false, PolicyKind::Spam)
            });
            let changes_done = std::sync::atomic::AtomicBool::new(false);
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..1000 {
                        for (threshold, enabled) in [(0, false), (1_000_000, true)] {
                            controller
                                .admin_reconfigure(count_limit_change(
                                    limit,
                                    Some(threshold),
                                    Some(enabled),
                                ))
                                .unwrap();
                        }
                    }
                    changes_done.store(true, std::sync::atomic::Ordering::Release);
                });
                start.wait();
                let (response_items, rendered_fields) = counts_for(limit, 1);
                while !changes_done.load(std::sync::atomic::Ordering::Acquire) {
                    let mut tally = TrafficTally::new(Some(CLIENT), None, None, Weight::one());
                    tally.response_items = response_items;
                    tally.rendered_fields = rendered_fields;
                    controller.tally(tally);
                }
            });
            assert_eq!(
                controller.blocklist(10),
                BlockedClients::default(),
                "{limit:?}"
            );
        }
    }

    /// The status and the runtime config show the count limits in force. A
    /// limit that is off has no threshold in the runtime config, also one
    /// that the node started with, so that a saved config does what the node
    /// does now.
    #[tokio::test]
    async fn the_status_and_the_runtime_config_show_the_count_limits_in_force() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            spam_policy_type: PolicyType::FreqThreshold(FreqThresholdConfig {
                client_threshold: 100,
                response_items_threshold: Some(2000),
                rendered_fields_threshold: Some(3000),
                ..Default::default()
            }),
            ..Default::default()
        });
        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                response_items_enabled: Some(false),
                rendered_fields_threshold: Some(4000),
                ..Default::default()
            })
            .unwrap();

        let status = controller.status();
        assert_eq!(
            (
                status.response_items_threshold,
                status.response_items_enabled,
                status.rendered_fields_threshold,
                status.rendered_fields_enabled,
            ),
            (Some(2000), Some(false), Some(4000), Some(true))
        );
        let config = controller.runtime_policy_config();
        let PolicyType::FreqThreshold(spam) = &config.spam_policy_type else {
            panic!("the spam policy rate limits");
        };
        assert_eq!(
            (
                spam.client_threshold,
                spam.response_items_threshold,
                spam.rendered_fields_threshold,
            ),
            (100, None, Some(4000))
        );

        for spam_policy_type in [PolicyType::NoOp, PolicyType::TestNConnIP(5)] {
            let status = TrafficController::init_for_test(PolicyConfig {
                spam_policy_type,
                ..Default::default()
            })
            .status();
            assert_eq!(
                (
                    status.response_items_threshold,
                    status.response_items_enabled,
                    status.rendered_fields_threshold,
                    status.rendered_fields_enabled,
                ),
                (None, None, None, None)
            );
        }
    }
}
