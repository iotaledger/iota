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
    net::{IpAddr, Ipv6Addr, SocketAddr},
    str,
    sync::Arc,
    time::Instant,
};

use iota_common::fatal;
use iota_types::{
    error::IotaError,
    traffic_control::{
        AccessRuleList, AccessRules, BlockReason, BlockedClient, BlockedClients, ClientGasBalance,
        ClientIdSource, DEFAULT_DENY_WARNING, DefaultAction, FORWARDED_CLIENT_IP_HEADER,
        PolicyConfig, PolicyType, SimulationGasBalances, SimulationGasLimitStatus,
        TrafficControlChange, TrafficControlReconfigParams, TrafficControlStatus, Weight,
    },
};
use ipnet::IpNet;
use prometheus_filtered::IntGauge;
use tracing::{error, warn};

use self::{
    block_log::client_name,
    client_access::{
        ClientAccessManager, RequestClient, client_prefix, ipv6_prefix_len_of, parse_access_rule,
    },
    metrics::TrafficControllerMetrics,
    simulation_gas::SimulationGasLimiter,
};
use crate::policies::{
    CountLimit, CountLimitSettings, MAX_CLIENT_THRESHOLD, TrafficControlPolicy, TrafficTally,
};
pub use crate::simulation_gas::{SimulationGasRefusal, SimulationGasReservation};

/// The spam and error policies.
struct Policies {
    spam: TrafficControlPolicy,
    error: TrafficControlPolicy,
}

/// What the access rules, the blocklist and the default action decide for a
/// request, with dry run considered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientAccess {
    /// An allow rule decides for the client: serve the request, and do not
    /// tally it, so that no policy counts or blocks the client.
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
    /// Whether a trusted forwarder named the client in the request.
    named_by_forwarder: bool,
}

impl CheckedClient {
    /// The IP address that the check matched and that the tallies charge, or
    /// `None` when the node could not resolve one.
    pub fn ip(&self) -> Option<IpAddr> {
        self.ip
    }

    /// Whether an allow rule serves the client.
    pub fn is_allowed(&self) -> bool {
        self.allowed
    }

    /// Charges one request of the client against the spam policy with
    /// `spam_weight`, and against the error policy with the weight and the
    /// type of its error, if it failed. Does nothing when an allow rule served
    /// the client at its check, so that no policy counts or blocks it.
    pub fn tally(&self, spam_weight: Weight, error_info: Option<(Weight, String)>) {
        self.tally_with_response_counts(spam_weight, error_info, 0, 0);
    }

    /// As [`Self::tally`], and charges `response_items` and
    /// `rendered_fields` against the count limits of the spam policy.
    fn tally_with_response_counts(
        &self,
        spam_weight: Weight,
        error_info: Option<(Weight, String)>,
        response_items: u32,
        rendered_fields: u32,
    ) {
        if self.allowed {
            return;
        }
        self.traffic_controller.tally(TrafficTally {
            direct: self.ip,
            direct_named_by_forwarder: self.named_by_forwarder,
            through_fullnode: None,
            error_info,
            spam_weight,
            response_items,
            rendered_fields,
        });
    }

    /// Reserves gas for one simulation of the client. Returns `None` when
    /// there is nothing to reserve: simulations have no gas limit, an allow
    /// rule served the client at its check, or the node could not resolve the
    /// address of the client, as the policies charge nobody for such a
    /// request. In dry run a client over the limit is served, and counted.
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
    /// has host bits set, if a network is both an allow rule and a deny rule,
    /// if a forwarder is a network of prefix length 0 or has host bits set, if
    /// a blocklist TTL exceeds the maximum, if `ipv6-prefix-len` is out of
    /// range, if a `freq-threshold` policy has a `burst-secs` of 0, if the
    /// error policy sets `response-items-threshold` or
    /// `rendered-fields-threshold`, or if a value of `simulation-gas-limit`
    /// is 0.
    pub fn init(policy_config: PolicyConfig, metrics: Arc<TrafficControllerMetrics>) -> Self {
        warn_about_removed_keys(&policy_config);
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
            allow_rules: rules.allow.len(),
            deny_rules: rules.deny.len(),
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

    /// Whether to serve a request that `client` sent with `headers`, with dry
    /// run considered. Returns the client to tally the request through, or
    /// [`ClientRefused`]. A forwarder can name a user in one
    /// [`FORWARDED_CLIENT_IP_HEADER`] header. A deny rule or a manual block of
    /// the forwarder then refuses the request, unless an allow rule decides for
    /// the forwarder; a block that a policy gave the forwarder does not. Otherwise the user is
    /// checked as [`Self::check`] checks a client, except that the default action does not
    /// apply, and is the client returned. Any other request is `client`'s own, checked as
    /// [`Self::check`] does: also a forwarder's request whose header is there but names no user
    /// that the node takes.
    pub fn resolve_forwarded_client_and_check(
        &self,
        client: Option<IpAddr>,
        headers: &http::HeaderMap,
    ) -> Result<CheckedClient, ClientRefused> {
        let forwarded: Vec<&[u8]> = headers
            .get_all(FORWARDED_CLIENT_IP_HEADER)
            .iter()
            .map(http::HeaderValue::as_bytes)
            .collect();
        let (client, access) = self
            .client_access
            .resolve_forwarded_client_and_check(client, &forwarded);
        let named_by_forwarder = matches!(client, RequestClient::NamedByForwarder(_));
        self.checked_client(client.ip(), named_by_forwarder, access)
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

    /// Refuses the requests whose client is `client` for `ttl_sec` seconds,
    /// with the reason `manual`, and returns its block in force. The client of
    /// a request is the address that connects to this node, the one that
    /// `client-id-source` names, or a user that a trusted forwarder names.
    /// Like the access rules, it does not refuse requests that reach this node
    /// through a fullnode. `client` is an IP address, or an IPv6 prefix as the
    /// blocklist names it; an IPv6 address is blocked with its whole
    /// `ipv6-prefix-len` prefix. Logs the block line outside dry run, unless
    /// `client` holds a listed forwarder. A block in force that lasts longer
    /// keeps its expiration and its reason; the returned block then gives that
    /// reason, and the end of the manual block apart. The block lasts until it
    /// expires or the node restarts. Under dry run the node still serves the
    /// client.
    ///
    /// # Errors
    ///
    /// `InvalidAdminRequest` when `client` is neither an IP address nor an
    /// IPv6 prefix as the blocklist names it, when `ttl_sec` is 0 or above the
    /// longest blocklist TTL, or when an allow rule decides for `client` as
    /// written: for an address, that address; for an IPv6 prefix, the whole
    /// prefix.
    pub fn block_client_manually(
        &self,
        client: &str,
        ttl_sec: u64,
    ) -> Result<BlockedClient, IotaError> {
        let target = self.parse_client_network(client)?;
        self.client_access
            .block_manually(target, ttl_sec)
            .map_err(IotaError::InvalidAdminRequest)
    }

    /// Whether dry run is on, in which case the node serves every client.
    pub fn dry_run(&self) -> bool {
        self.client_access.dry_run()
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
    /// its length as the blocklist names it, such as `2001:db8:1:2::/64`.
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
                    "{client:?} is a network. A manual block takes one IP address, or one IPv6 \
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

    /// Adds an access rule, an IP address or a CIDR network, to `list`, and
    /// returns whether the list did not hold it already, with notes for the
    /// operator: on allow rules that a new deny rule holds, and on an IPv6
    /// allow rule longer than the prefix that the policies count. The next
    /// check applies it. The rule lasts until the node restarts. Drops the block of
    /// each client that an allow rule then decides for as a whole, and logs its
    /// unblock line.
    ///
    /// # Errors
    ///
    /// [`IotaError::InvalidAdminRequest`] if `rule` is neither an IP address
    /// nor a CIDR network, if it has host bits set, or if the other list holds
    /// the same network. A rejected rule changes nothing.
    pub fn add_access_rule(
        &self,
        list: AccessRuleList,
        rule: &str,
    ) -> Result<TrafficControlChange<bool>, IotaError> {
        let invalid = |err| IotaError::InvalidAdminRequest(format!("{rule:?}: {err}"));
        let network = parse_access_rule(rule).map_err(invalid)?;
        self.client_access.add_rule(list, network).map_err(invalid)
    }

    /// Removes an access rule from `list`, and returns whether the list held
    /// it, with a note when no allow rule is left under the default action
    /// `deny`. The rule is compared in its canonical form, so
    /// `::ffff:198.51.100.0/120` removes `198.51.100.0/24`. Drops the block of
    /// each client that an allow rule then decides for as a whole, and logs
    /// its unblock line.
    ///
    /// # Errors
    ///
    /// [`IotaError::InvalidAdminRequest`] if `rule` is neither an IP address
    /// nor a CIDR network, or if it has host bits set.
    pub fn remove_access_rule(
        &self,
        list: AccessRuleList,
        rule: &str,
    ) -> Result<TrafficControlChange<bool>, IotaError> {
        let rule = parse_access_rule(rule)
            .map_err(|err| IotaError::InvalidAdminRequest(format!("{rule:?}: {err}")))?;
        Ok(self.client_access.remove_rule(list, rule))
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
    /// bits of its address. It counts a client that an allow rule serves too, but
    /// no client is refused whose own address, or whose whole key, an allow rule
    /// decides for. Tally through [`CheckedClient::tally`], which skips a client
    /// that an allow rule served.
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
            self.client_access.block(
                response,
                BlockReason::Spam,
                direct_client_address,
                tally.direct_named_by_forwarder,
            );
        }
        if let Some((error_weight, error_type)) = &tally.error_info {
            if error_weight.is_sampled() {
                self.metrics
                    .tally_error_types
                    .with_label_values(&[error_type.as_str()])
                    .inc();
                let response = policies.error.charge(&tally);
                self.metrics.error_tally_handled.inc();
                self.client_access.block(
                    response,
                    BlockReason::Error,
                    direct_client_address,
                    tally.direct_named_by_forwarder,
                );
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
        let named_by_forwarder = false;
        self.checked_client(*client, named_by_forwarder, access)
    }

    /// `client` with the decision `access`, or [`ClientRefused`].
    fn checked_client(
        &self,
        client: Option<IpAddr>,
        named_by_forwarder: bool,
        access: ClientAccess,
    ) -> Result<CheckedClient, ClientRefused> {
        if !access.is_served() {
            return Err(ClientRefused);
        }
        Ok(CheckedClient {
            traffic_controller: self.clone(),
            ip: client,
            allowed: access == ClientAccess::Allowed,
            named_by_forwarder,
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

/// Warns about each key of `policy_config` that earlier versions read, and
/// that has no effect now.
fn warn_about_removed_keys(policy_config: &PolicyConfig) {
    for key in policy_config.removed_keys_present() {
        warn!(
            "The policy-config key {key} has no effect, and the node ignores it. Earlier \
             versions read it. Remove it from the config"
        );
    }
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
/// For a rule that is neither an IP address nor a CIDR network, or that has
/// host bits set, the rule and why it does not parse.
pub fn canonical_access_rules(rules: &AccessRules) -> Result<AccessRules, String> {
    let canonical = |rules: &[String]| {
        rules
            .iter()
            .map(|rule| {
                parse_access_rule(rule)
                    .map(|network| network.to_string())
                    .map_err(|err| format!("access rule {rule:?}: {err}"))
            })
            .collect::<Result<Vec<_>, _>>()
    };
    Ok(AccessRules {
        allow: canonical(&rules.allow)?,
        deny: canonical(&rules.deny)?,
        default: rules.default,
        forwarders: canonical(&rules.forwarders)?,
    })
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
    use std::{collections::BTreeSet, net::Ipv4Addr};

    use iota_macros::sim_test;
    use iota_types::traffic_control::{
        AccessRules, DefaultAction, FreqThresholdConfig, SimulationGasLimitConfig, Weight,
        default_blocklist_ttl_sec,
    };
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::{
        block_log::tests::{CapturedLog, capture_plain, capture_plain_into},
        client_access::MAX_BLOCKLIST_TTL_SEC,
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

    /// Tools of earlier versions wrote the keys that later versions removed
    /// into saved configs, so the operator may never have written them.
    #[tokio::test]
    async fn each_removed_policy_config_key_is_warned_about_at_startup() {
        let policy_config: PolicyConfig = serde_json::from_str(
            r#"{
                "spam-policy-type": {"freq-threshold": {
                    "client-threshold": 1000,
                    "update-interval-secs": 1,
                    "sketch-capacity": 50000,
                    "sketch-probability": 0.999,
                    "sketch-tolerance": 0.2
                }},
                "error-policy-type": {"freq-threshold": {"client-threshold": 50}},
                "channel-capacity": 6000
            }"#,
        )
        .unwrap();
        let warnings = capture_plain(|| drop(TrafficController::init_for_test(policy_config)))
            .lines()
            .into_iter()
            .filter(|line| line.contains("WARN"))
            .collect::<Vec<_>>();
        let keys = [
            "channel-capacity",
            "spam-policy-type.freq-threshold.update-interval-secs",
            "spam-policy-type.freq-threshold.sketch-capacity",
            "spam-policy-type.freq-threshold.sketch-probability",
            "spam-policy-type.freq-threshold.sketch-tolerance",
        ];
        assert_eq!(warnings.len(), keys.len(), "{warnings:?}");
        for (warning, key) in warnings.iter().zip(keys) {
            assert!(
                warning.ends_with(&format!(
                    "The policy-config key {key} has no effect, and the node ignores it. Earlier \
                     versions read it. Remove it from the config"
                )),
                "{warning}"
            );
        }

        let warnings = capture_plain(|| {
            drop(TrafficController::init_for_test(
                PolicyConfig::default_dos_protection_policy(),
            ))
        })
        .lines();
        assert!(
            warnings.iter().all(|line| !line.contains("WARN")),
            "{warnings:?}"
        );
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

    /// [`policy_config`] for the spam policy, with [`FORWARDER`] as a
    /// forwarder.
    fn policy_config_with_a_forwarder(dry_run: bool) -> PolicyConfig {
        let mut policy_config = policy_config(dry_run, PolicyKind::Spam);
        policy_config.access_rules.forwarders = vec![FORWARDER.to_string()];
        policy_config
    }

    /// Checks a request in which [`FORWARDER`] names [`CLIENT`].
    fn check_request_forwarded_for_client(
        controller: &TrafficController,
    ) -> Result<CheckedClient, ClientRefused> {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            FORWARDED_CLIENT_IP_HEADER,
            http::HeaderValue::from_static("10.0.0.1"),
        );
        controller.resolve_forwarded_client_and_check(Some(FORWARDER), &headers)
    }

    fn turn_dry_run_off(controller: &TrafficController) {
        controller
            .admin_reconfigure(TrafficControlReconfigParams {
                dry_run: Some(false),
                ..Default::default()
            })
            .expect("the request changes only the dry-run flag");
    }

    #[tokio::test]
    async fn a_block_of_a_client_that_a_forwarder_names_is_not_logged() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        let client = check_request_forwarded_for_client(&controller).unwrap();
        let log = capture_plain(|| client.tally(Weight::one(), None));
        assert_eq!(log.block_lines(), Vec::<String>::new());
        assert!(check_request_forwarded_for_client(&controller).is_err());
        assert!(controller.check(&Some(CLIENT), &None).is_err());

        // A manual block of the same client is logged.
        let log = capture_plain(|| {
            controller.block_client_manually("10.0.0.1", 300).unwrap();
        });
        assert_eq!(log.block_lines().len(), 1);
    }

    #[tokio::test]
    async fn turning_dry_run_off_does_not_log_the_block_of_a_client_that_a_forwarder_names() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(true));
        check_request_forwarded_for_client(&controller)
            .unwrap()
            .tally(Weight::one(), None);
        let log = capture_plain(|| turn_dry_run_off(&controller));
        assert_eq!(log.block_lines(), Vec::<String>::new());
        assert!(check_request_forwarded_for_client(&controller).is_err());
    }

    #[tokio::test]
    async fn a_client_that_breaches_on_its_own_gets_the_block_line_also_after_a_forwarder_named_it()
    {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(true));
        let client = check_request_forwarded_for_client(&controller).unwrap();
        client.tally(Weight::one(), None);
        controller.tally(breach(PolicyKind::Spam));
        client.tally(Weight::one(), None);
        let log = capture_plain(|| turn_dry_run_off(&controller));
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=10.0.0.1 reason=spam ttl_secs=120"),
            "{line}"
        );
    }

    /// The client of a request in the case table of the default action for
    /// listed forwarders.
    #[derive(Clone, Copy, Debug)]
    enum CaseRequest {
        /// The own request of this address, with no client IP header.
        Own(Option<&'static str>),
        /// [`FORWARDER`] names this user.
        NamedBy(&'static str),
    }

    /// What the node does with the request of a case.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CaseOutcome {
        Refused,
        /// Served, and limited by the policies and the gas limit.
        Limited,
        /// Served, and limited by nothing.
        Allowed,
    }

    /// A row of the case table of the default action for listed forwarders:
    /// the name of the case, the default action, the allow rules, the deny
    /// rules, the request, and what the node does with it.
    type Case = (
        &'static str,
        DefaultAction,
        &'static [&'static str],
        &'static [&'static str],
        CaseRequest,
        CaseOutcome,
    );

    /// Checks `request` with `controller`.
    fn check_case_request(
        controller: &TrafficController,
        request: CaseRequest,
    ) -> Result<CheckedClient, ClientRefused> {
        match request {
            CaseRequest::Own(client) => controller.resolve_forwarded_client_and_check(
                client.map(|client| client.parse().unwrap()),
                &http::HeaderMap::new(),
            ),
            CaseRequest::NamedBy(user) => {
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    FORWARDED_CLIENT_IP_HEADER,
                    http::HeaderValue::from_static(user),
                );
                controller.resolve_forwarded_client_and_check(Some(FORWARDER), &headers)
            }
        }
    }

    /// The default action decides only for direct clients that are not listed
    /// forwarders. For the own requests of a listed forwarder, and for the
    /// users that it names, a request that no rule decides for is limited,
    /// also under `default: deny`. Rules and blocks decide as for any client.
    /// Each row asserts what the request does after the decision: a limited
    /// request is charged to the gas limit and tallied, so that the spam
    /// policy blocks its client; an allowed one is charged nothing.
    #[tokio::test]
    async fn the_default_action_limits_a_listed_forwarder_and_the_users_it_names() {
        use CaseOutcome::*;
        use CaseRequest::*;
        use DefaultAction::{Deny, Limit};
        const USER: &str = "198.51.100.7";
        let cases: [Case; 16] = [
            (
                "own request",
                Deny,
                &[],
                &[],
                Own(Some("10.0.0.5")),
                Limited,
            ),
            (
                "own request, IPv4-mapped",
                Deny,
                &[],
                &[],
                Own(Some("::ffff:10.0.0.5")),
                Limited,
            ),
            ("named user", Deny, &[], &[], NamedBy(USER), Limited),
            (
                "unlisted direct client",
                Deny,
                &[],
                &[],
                Own(Some("203.0.113.9")),
                Refused,
            ),
            ("no resolved client", Deny, &[], &[], Own(None), Refused),
            (
                "deny rule on the user",
                Deny,
                &[],
                &[USER],
                NamedBy(USER),
                Refused,
            ),
            (
                "allow rule on the user",
                Deny,
                &[USER],
                &[],
                NamedBy(USER),
                Allowed,
            ),
            (
                "deny rule on the forwarder",
                Deny,
                &[],
                &["10.0.0.5"],
                Own(Some("10.0.0.5")),
                Refused,
            ),
            (
                "deny rule on the forwarder",
                Deny,
                &[],
                &["10.0.0.5"],
                NamedBy(USER),
                Refused,
            ),
            (
                "allow rule on the forwarder",
                Deny,
                &["10.0.0.5"],
                &[],
                Own(Some("10.0.0.5")),
                Allowed,
            ),
            (
                "allow rule on the forwarder",
                Deny,
                &["10.0.0.5"],
                &[],
                NamedBy(USER),
                Limited,
            ),
            (
                "deny rule on the network",
                Deny,
                &[],
                &["198.51.100.0/24"],
                NamedBy(USER),
                Refused,
            ),
            (
                "own request",
                Limit,
                &[],
                &[],
                Own(Some("10.0.0.5")),
                Limited,
            ),
            ("named user", Limit, &[], &[], NamedBy(USER), Limited),
            (
                "unlisted direct client",
                Limit,
                &[],
                &[],
                Own(Some("203.0.113.9")),
                Limited,
            ),
            (
                "deny rule on the user",
                Limit,
                &[],
                &[USER],
                NamedBy(USER),
                Refused,
            ),
        ];
        for (case, default, allow, deny, request, expected) in cases {
            let context = format!("{case}, default {default:?}, {request:?}");
            let mut policy_config = policy_config_with_a_forwarder(false);
            policy_config.access_rules.default = default;
            policy_config.access_rules.allow = allow.iter().map(|rule| rule.to_string()).collect();
            policy_config.access_rules.deny = deny.iter().map(|rule| rule.to_string()).collect();
            // One reservation takes the whole gas balance.
            policy_config.simulation_gas_limit = Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 100,
            });
            let controller = TrafficController::init_for_test(policy_config);
            controller.set_max_simulation_computation(100);

            let checked = check_case_request(&controller, request);
            let outcome = match &checked {
                Err(_) => Refused,
                Ok(client) if client.is_allowed() => Allowed,
                Ok(_) => Limited,
            };
            assert_eq!(outcome, expected, "{context}");
            let Ok(client) = checked else {
                continue;
            };
            let reservation = client.reserve_simulation_gas().unwrap();
            assert_eq!(reservation.is_some(), expected == Limited, "{context}");
            // The spam policy blocks on the first tally.
            let log = capture_plain(|| client.tally(Weight::one(), None));
            assert_eq!(
                check_case_request(&controller, request).is_err(),
                expected == Limited,
                "{context}"
            );
            // Only a client that connects to the node and is no forwarder gets
            // a block line.
            let block_lines =
                usize::from(expected == Limited && matches!(request, Own(Some("203.0.113.9"))));
            assert_eq!(log.block_lines().len(), block_lines, "{context}");
        }
    }

    /// Dry run counts the requests that the default action, a rule or a block
    /// would refuse, as before. The own requests of a listed forwarder and the
    /// users that it names are not refused under `default: deny`, so dry run
    /// counts nothing for them.
    #[tokio::test]
    async fn dry_run_counts_no_default_deny_for_a_listed_forwarder_and_its_users() {
        let mut policy_config = policy_config_with_a_forwarder(true);
        policy_config.access_rules.default = DefaultAction::Deny;
        policy_config.access_rules.deny = vec!["198.51.100.8".to_string()];
        let controller = TrafficController::init_for_test(policy_config);
        let metrics = &controller.metrics;
        for request in [
            CaseRequest::Own(Some("10.0.0.5")),
            CaseRequest::NamedBy("198.51.100.7"),
        ] {
            assert!(check_case_request(&controller, request).is_ok());
        }
        assert_eq!(metrics.num_dry_run_default_deny_requests.get(), 0);
        assert!(check_case_request(&controller, CaseRequest::Own(Some("203.0.113.9"))).is_ok());
        assert_eq!(metrics.num_dry_run_default_deny_requests.get(), 1);
        assert!(check_case_request(&controller, CaseRequest::NamedBy("198.51.100.8")).is_ok());
        assert_eq!(metrics.num_dry_run_deny_rule_requests.get(), 1);
        assert_eq!(metrics.num_dry_run_default_deny_requests.get(), 1);
    }

    /// A manual block of a forwarder stops the requests in which it names a
    /// user for the time that the operator set, and no longer. A breach of
    /// the own requests of the forwarder refuses those longer, in both orders:
    /// a breach after the manual block, through a request checked before it,
    /// and a manual block on top of a longer breach. The block gets no block
    /// line, since its key holds a forwarder.
    #[tokio::test]
    async fn a_breach_does_not_make_a_manual_block_of_a_forwarder_last_longer_for_its_users() {
        let own_request = |controller: &TrafficController| {
            controller.resolve_forwarded_client_and_check(Some(FORWARDER), &http::HeaderMap::new())
        };
        for breach_first in [false, true] {
            // The spam policy blocks on every tally, for 120 seconds.
            let controller =
                TrafficController::init_for_test(policy_config_with_a_forwarder(false));
            let log = capture_plain(|| {
                let in_flight = own_request(&controller).unwrap();
                if breach_first {
                    in_flight.tally(Weight::one(), None);
                }
                let block = controller
                    .block_client_manually(&FORWARDER.to_string(), 1)
                    .unwrap();
                if breach_first {
                    assert_eq!(block.reason, BlockReason::Spam);
                    assert!((119..=120).contains(&block.seconds_left), "{block:?}");
                    assert_eq!(block.manual_seconds_left, Some(1));
                } else {
                    assert_eq!(block.reason, BlockReason::Manual);
                    assert_eq!(block.seconds_left, 1);
                    assert_eq!(block.manual_seconds_left, Some(1));
                    in_flight.tally(Weight::one(), None);
                }
            });
            assert_eq!(log.block_lines(), Vec::<String>::new());
            let [block] = controller.blocklist(10).clients.try_into().unwrap();
            assert_eq!(block.reason, BlockReason::Manual, "{block:?}");
            assert!(check_request_forwarded_for_client(&controller).is_err());
            assert!(own_request(&controller).is_err());

            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            let user = check_request_forwarded_for_client(&controller)
                .expect("the manual block ended, so the user is served");
            assert_eq!(user.ip(), Some(CLIENT));
            assert!(
                own_request(&controller).is_err(),
                "the breach still refuses the own requests of the forwarder"
            );
            let [block] = controller.blocklist(10).clients.try_into().unwrap();
            assert_eq!(block.reason, BlockReason::Spam, "{block:?}");
            assert_eq!(block.manual_seconds_left, None, "{block:?}");
        }
    }

    /// A forwarder's request with no client IP header is decided as the
    /// request of any client, except that the default action does not apply:
    /// it is tallied and its gas is limited, also under the default action
    /// `deny`, and an allow rule of the forwarder frees it. The users that the
    /// forwarder names are still decided on their own.
    #[tokio::test]
    async fn the_own_requests_of_a_forwarder_are_decided_as_for_any_client() {
        // The spam policy blocks on every tally, and one reservation takes the
        // whole gas balance.
        let controller_with = |default, allow: &[IpAddr]| {
            let mut policy_config = policy_config_with_a_forwarder(false);
            policy_config.access_rules.default = default;
            policy_config.access_rules.allow = allow.iter().map(IpAddr::to_string).collect();
            policy_config.simulation_gas_limit = Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 100,
            });
            let controller = TrafficController::init_for_test(policy_config);
            controller.set_max_simulation_computation(100);
            controller
        };
        let own_request = |controller: &TrafficController| {
            controller.resolve_forwarded_client_and_check(Some(FORWARDER), &http::HeaderMap::new())
        };

        let controller = controller_with(DefaultAction::Limit, &[]);
        let forwarder = own_request(&controller).expect("the forwarder is served");
        assert!(!forwarder.is_allowed());
        let _held = forwarder
            .reserve_simulation_gas()
            .unwrap()
            .expect("the limit is on");
        assert!(forwarder.reserve_simulation_gas().is_err());
        forwarder.tally(Weight::one(), None);
        assert!(own_request(&controller).is_err());

        let controller = controller_with(DefaultAction::Deny, &[]);
        let forwarder = own_request(&controller).expect("the default action does not apply");
        assert!(!forwarder.is_allowed());

        let controller = controller_with(DefaultAction::Deny, &[FORWARDER]);
        let forwarder = own_request(&controller).expect("an allow rule serves the forwarder");
        assert!(forwarder.is_allowed());
        assert!(matches!(forwarder.reserve_simulation_gas(), Ok(None)));
        // The allow rule of the forwarder does not free the user it names.
        let user = check_request_forwarded_for_client(&controller)
            .expect("the default action does not apply to the user");
        assert!(!user.is_allowed());
    }

    /// A forwarder request whose client IP header names no usable user is the
    /// forwarder's own request, as a request with no header, also under dry
    /// run: the rules decide it for the forwarder, and it is tallied on the
    /// key of the forwarder, not on the address that the header names. So a
    /// breach blocks the own requests of the forwarder, while a user that it
    /// names is still served. A loopback address is no usable user from a
    /// forwarder that does not connect over loopback itself.
    #[tokio::test]
    async fn a_forwarder_request_whose_header_names_no_usable_user_is_its_own() {
        let request_naming = |value: &'static str| {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                FORWARDED_CLIENT_IP_HEADER,
                http::HeaderValue::from_static(value),
            );
            headers
        };
        let headers = [
            "not-an-address",
            "198.51.100.7, 198.51.100.8",
            "10.0.1.7",
            "0.0.0.0",
            "::",
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
        ];
        for value in headers {
            for dry_run in [false, true] {
                let context = format!("{value}, dry run {dry_run}");
                // The spam policy blocks on every tally. A deny rule for the
                // loopback address shows that the rules decide for the
                // forwarder, not for the address in the header.
                let mut policy_config = policy_config(dry_run, PolicyKind::Spam);
                policy_config.access_rules.forwarders =
                    vec![FORWARDER.to_string(), "10.0.1.0/24".to_string()];
                policy_config.access_rules.deny = vec!["127.0.0.1".to_string()];
                let controller = TrafficController::init_for_test(policy_config);
                let log = capture_plain(|| {
                    let request = controller
                        .resolve_forwarded_client_and_check(Some(FORWARDER), &request_naming(value))
                        .unwrap_or_else(|_| panic!("{context}: the request is served"));
                    assert_eq!(request.ip(), Some(FORWARDER), "{context}");
                    assert!(!request.is_allowed(), "{context}");
                    request.tally(Weight::one(), None);
                });
                assert_eq!(
                    controller.metrics.forwarder_requests_naming_no_user.get(),
                    1,
                    "{context}"
                );
                assert_eq!(controller.metrics.forwarded_requests.get(), 0, "{context}");
                let warnings = log
                    .lines()
                    .into_iter()
                    .filter(|line| line.contains("WARN"))
                    .collect::<Vec<_>>();
                assert_eq!(warnings.len(), 1, "{context}: {warnings:#?}");
                assert!(
                    warnings[0].contains("The node takes the request as the forwarder's own"),
                    "{context}: {warnings:#?}"
                );
                // The key of the forwarder breached, and gets no block line.
                assert_eq!(log.block_lines(), Vec::<String>::new(), "{context}");
                let own = controller
                    .resolve_forwarded_client_and_check(Some(FORWARDER), &http::HeaderMap::new());
                assert_eq!(own.is_err(), !dry_run, "{context}");
                let user = check_request_forwarded_for_client(&controller)
                    .unwrap_or_else(|_| panic!("{context}: a user that it names is served"));
                assert_eq!(user.ip(), Some(CLIENT), "{context}");
                // The address in the header is not charged.
                let blocked = controller
                    .blocklist(10)
                    .clients
                    .into_iter()
                    .map(|block| block.client)
                    .collect::<Vec<_>>();
                assert_eq!(blocked, ["10.0.0.5"], "{context}");
            }
        }
    }

    /// A deny rule or a manual block of the forwarder refuses its request
    /// whose header names no usable user, as it refuses its own requests.
    #[tokio::test]
    async fn a_deny_rule_or_a_manual_block_of_a_forwarder_refuses_its_request_naming_no_user() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            FORWARDED_CLIENT_IP_HEADER,
            http::HeaderValue::from_static("127.0.0.1"),
        );
        let mut policy_config = policy_config_with_a_forwarder(false);
        policy_config.access_rules.deny = vec![FORWARDER.to_string()];
        let controller = TrafficController::init_for_test(policy_config);
        assert!(
            controller
                .resolve_forwarded_client_and_check(Some(FORWARDER), &headers)
                .is_err()
        );

        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        controller
            .block_client_manually(&FORWARDER.to_string(), 300)
            .unwrap();
        assert!(
            controller
                .resolve_forwarded_client_and_check(Some(FORWARDER), &headers)
                .is_err()
        );
    }

    /// The spam policy blocks the forwarder for its own requests. That block
    /// refuses its own requests, but not the users that it names. A manual
    /// block refuses both.
    #[tokio::test]
    async fn a_policy_block_of_a_forwarder_refuses_only_its_own_requests() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        let own_request = || {
            controller.resolve_forwarded_client_and_check(Some(FORWARDER), &http::HeaderMap::new())
        };
        own_request()
            .expect("the forwarder is served")
            .tally(Weight::one(), None);
        assert!(own_request().is_err());
        let user =
            check_request_forwarded_for_client(&controller).expect("the user of the forwarder");
        assert_eq!(user.ip(), Some(CLIENT));

        controller
            .block_client_manually(&FORWARDER.to_string(), 300)
            .unwrap();
        assert!(check_request_forwarded_for_client(&controller).is_err());
    }

    /// A request with the client IP header from a client that is no forwarder
    /// is the client's own, and is counted. The header name is written as a
    /// client may send it.
    #[tokio::test]
    async fn a_request_with_the_client_ip_header_from_a_client_that_is_no_forwarder_is_counted() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::HeaderName::from_bytes(b"X-Iota-Client-Ip").unwrap(),
            http::HeaderValue::from_static("198.51.100.7"),
        );
        let client = controller
            .resolve_forwarded_client_and_check(Some(CLIENT), &headers)
            .unwrap();
        assert_eq!(client.ip(), Some(CLIENT));
        assert_eq!(
            controller
                .metrics
                .client_ip_header_requests_from_non_forwarders
                .get(),
            1
        );
        let client = controller
            .resolve_forwarded_client_and_check(Some(FORWARDER), &http::HeaderMap::new())
            .unwrap();
        assert_eq!(client.ip(), Some(FORWARDER));
        check_request_forwarded_for_client(&controller).unwrap();
        assert_eq!(
            controller
                .metrics
                .client_ip_header_requests_from_non_forwarders
                .get(),
            1
        );
    }

    #[tokio::test]
    async fn the_unblock_of_a_logged_block_is_logged_also_after_a_forwarder_named_the_client() {
        let controller = TrafficController::init_for_test(policy_config_with_a_forwarder(false));
        let client = check_request_forwarded_for_client(&controller).unwrap();
        let log = capture_plain(|| {
            controller.tally(breach(PolicyKind::Spam));
            client.tally(Weight::one(), None);
            assert!(controller.unblock_client("10.0.0.1").unwrap().outcome);
        });
        assert_eq!(log.block_lines().len(), 1);
        assert!(
            log.lines()
                .iter()
                .any(|line| line.ends_with("client_unblocked client=10.0.0.1")),
            "{:?}",
            log.lines()
        );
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

    fn gas_limited(dry_run: bool, allow: Vec<String>) -> TrafficController {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                allow,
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
        assert!(checked_client.is_allowed());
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
        assert!(!checked_client.is_allowed());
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

    #[tokio::test]
    async fn a_manual_block_refuses_the_client_and_logs_it() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let mut block = None;
        let log = capture_plain(|| {
            block = Some(controller.block_client_manually("10.0.0.1", 300).unwrap())
        });
        let block = block.unwrap();
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=10.0.0.1 reason=manual ttl_secs=300"),
            "{line}"
        );
        assert!(controller.check(&Some(CLIENT), &None).is_err());
        assert_eq!(
            (block.client.as_str(), block.proxied, block.reason),
            ("10.0.0.1", false, BlockReason::Manual)
        );
        assert!((299..=300).contains(&block.seconds_left), "{block:?}");
        let [listed] = controller.blocklist(10).clients.try_into().unwrap();
        assert_eq!(
            (listed.client.as_str(), listed.proxied, listed.reason),
            ("10.0.0.1", false, BlockReason::Manual)
        );
        assert!((299..=300).contains(&listed.seconds_left), "{listed:?}");
    }

    #[tokio::test]
    async fn the_admin_api_rejects_an_invalid_manual_block() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        for (client, ttl_sec) in [
            ("10.0.0.1", 0),
            ("10.0.0.1", MAX_BLOCKLIST_TTL_SEC + 1),
            ("not-an-address", 60),
            ("10.0.0.0/24", 60),
            // The blocklist names this client 2001:db8:1:2::/64.
            ("2001:db8:1:2::/48", 60),
        ] {
            assert!(matches!(
                controller.block_client_manually(client, ttl_sec),
                Err(IotaError::InvalidAdminRequest(_))
            ));
        }
        assert_eq!(controller.blocklist(10).clients, vec![]);
    }

    /// The node rejects a manual block only where an allow rule decides for
    /// the address or the prefix as written: a longer deny rule that holds it
    /// takes it out of an allowed network, and a rule inside a prefix does not
    /// decide for the prefix.
    #[tokio::test]
    async fn a_manual_block_is_rejected_only_where_an_allow_rule_decides() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                allow: vec![
                    "10.0.0.0/24".to_string(),
                    "2001:db8:1::/48".to_string(),
                    "2001:db8:1:2::7".to_string(),
                ],
                deny: vec![
                    "10.0.0.7".to_string(),
                    "2001:db8:1:2::/64".to_string(),
                    "2001:db8:1:3::/64".to_string(),
                    "2001:db8:1:5::/80".to_string(),
                ],
                ..Default::default()
            },
            ..policy_config(false, PolicyKind::Spam)
        });
        for (client, deciding_allow_rule) in [
            // The longer deny rule decides for the address.
            ("10.0.0.7", None),
            ("10.0.0.8", Some("10.0.0.0/24")),
            // The deny rule of the /64 is longer than the allow rule of the /48.
            ("2001:db8:1:3::5", None),
            // The allowed address in the /64 decides only for itself.
            ("2001:db8:1:2::5", None),
            ("2001:db8:1:2::/64", None),
            ("2001:db8:1:2::7", Some("2001:db8:1:2::7/128")),
            ("2001:db8:1:4::5", Some("2001:db8:1::/48")),
            ("2001:db8:1:4::/64", Some("2001:db8:1::/48")),
            // The deny rule inside the /64 does not hold the whole /64.
            ("2001:db8:1:5::/64", Some("2001:db8:1::/48")),
        ] {
            match (
                controller.block_client_manually(client, 60),
                deciding_allow_rule,
            ) {
                (Ok(_), None) => {}
                (Err(IotaError::InvalidAdminRequest(message)), Some(rule))
                    if message.contains(&format!("The allow rule {rule} serves")) => {}
                (result, _) => panic!("{client}: {result:?}"),
            }
        }
        let blocked = controller
            .blocklist(10)
            .clients
            .into_iter()
            .map(|block| block.client)
            .collect::<Vec<_>>();
        assert_eq!(
            blocked,
            ["10.0.0.7", "2001:db8:1:2::/64", "2001:db8:1:3::/64"]
        );
    }

    #[tokio::test]
    async fn a_manual_block_of_a_client_an_allow_rule_serves_is_rejected() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                allow: vec!["10.0.0.0/24".to_string(), "2001:db8:1:2::7".to_string()],
                ..Default::default()
            },
            ..policy_config(false, PolicyKind::Spam)
        });
        let log = capture_plain(|| {
            for client in ["10.0.0.1", "2001:db8:1:2::7"] {
                let Err(IotaError::InvalidAdminRequest(message)) =
                    controller.block_client_manually(client, 60)
                else {
                    panic!("the block of {client} was not rejected");
                };
                assert!(message.contains("remove the rule first"), "{message}");
            }
        });
        assert_eq!(log.block_lines(), Vec::<String>::new());
        assert_eq!(controller.blocklist(10).clients, vec![]);
        controller.block_client_manually("10.0.1.1", 60).unwrap();
    }

    #[tokio::test]
    async fn a_manual_block_that_outlasts_a_logged_block_is_logged_again() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let log = capture_plain(|| {
            controller.tally(breach(PolicyKind::Spam));
            let shorter = controller.block_client_manually("10.0.0.1", 60).unwrap();
            // The block of the breach stays in force, with its reason, and the
            // manual block ends earlier.
            assert_eq!(shorter.reason, BlockReason::Spam);
            assert!((119..=120).contains(&shorter.seconds_left), "{shorter:?}");
            assert_eq!(shorter.manual_seconds_left, Some(60));
            let longer = controller.block_client_manually("10.0.0.1", 3600).unwrap();
            assert_eq!(longer.reason, BlockReason::Manual);
            assert!((3599..=3600).contains(&longer.seconds_left), "{longer:?}");
        });
        let lines = log.block_lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].ends_with("reason=spam ttl_secs=120"), "{lines:?}");
        assert!(
            lines[1].ends_with("reason=manual ttl_secs=3600"),
            "{lines:?}"
        );
    }

    /// A breach that extends a manual block keeps it a manual block, so the
    /// listing shows the reason manual, and the breach logs no second line.
    /// After an unblock, a breach is listed with its own reason.
    #[tokio::test]
    async fn a_manual_block_that_a_breach_extends_is_listed_as_manual() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let log = capture_plain(|| {
            controller.block_client_manually("10.0.0.1", 60).unwrap();
            // The breach blocks for the connection TTL, 120 seconds.
            controller.tally(breach(PolicyKind::Spam));
        });
        let [listed] = controller.blocklist(10).clients.try_into().unwrap();
        assert_eq!(
            (listed.client.as_str(), listed.reason),
            ("10.0.0.1", BlockReason::Manual)
        );
        assert!((119..=120).contains(&listed.seconds_left), "{listed:?}");
        let [line] = log.block_lines().try_into().unwrap();
        assert!(line.ends_with("reason=manual ttl_secs=60"), "{line}");

        controller.unblock_client("10.0.0.1").unwrap();
        controller.tally(breach(PolicyKind::Spam));
        let [listed] = controller.blocklist(10).clients.try_into().unwrap();
        assert_eq!(listed.reason, BlockReason::Spam);
    }

    /// The block line that dry run going off logs gives the reason that the
    /// listing gives: `manual` for a manual block that a breach extended
    /// under dry run.
    #[tokio::test]
    async fn dry_run_going_off_logs_a_manual_block_that_a_breach_extended_as_manual() {
        for (manual_target, breaching, key) in [
            ("10.0.0.1", CLIENT, "10.0.0.1"),
            (
                "2001:db8:1:2::5",
                address("2001:db8:1:2::9"),
                "2001:db8:1:2::/64",
            ),
        ] {
            let controller =
                TrafficController::init_for_test(policy_config(true, PolicyKind::Spam));
            let log = capture_plain(|| {
                controller.block_client_manually(manual_target, 60).unwrap();
                // The breach extends the block to the connection TTL, 120 seconds.
                breach_of(&controller, breaching);
                set_dry_run(&controller, false);
            });
            let [listed] = controller.blocklist(10).clients.try_into().unwrap();
            assert_eq!(
                (listed.client.as_str(), listed.reason),
                (key, BlockReason::Manual)
            );
            assert!((119..=120).contains(&listed.seconds_left), "{listed:?}");
            let [line] = log.block_lines().try_into().unwrap();
            let (_, ttl_secs) = line
                .split_once(&format!(
                    "client_blocked client={key} reason=manual ttl_secs="
                ))
                .unwrap_or_else(|| panic!("{line}"));
            assert!(["119", "120"].contains(&ttl_secs), "{line}");
            assert!(controller.check(&Some(breaching), &None).is_err());
        }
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

    #[tokio::test]
    async fn a_longer_manual_block_under_dry_run_is_logged_when_dry_run_goes_off() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let log = capture_plain(|| {
            controller.tally(breach(PolicyKind::Spam));
            set_dry_run(&controller, true);
            controller.block_client_manually("10.0.0.1", 3600).unwrap();
            set_dry_run(&controller, false);
        });
        let lines = log.block_lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].ends_with("reason=spam ttl_secs=120"), "{lines:?}");
        let (_, ttl_secs) = lines[1]
            .split_once("client_blocked client=10.0.0.1 reason=manual ttl_secs=")
            .expect("the second line logs the manual block");
        assert!(["3599", "3600"].contains(&ttl_secs), "{lines:?}");
    }

    #[tokio::test]
    async fn an_unblock_under_dry_run_lifts_the_logged_ban_that_a_longer_manual_block_outlasts() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let log = capture_plain(|| {
            controller.tally(breach(PolicyKind::Spam));
            set_dry_run(&controller, true);
            controller.block_client_manually("10.0.0.1", 3600).unwrap();
            assert!(controller.unblock_client("10.0.0.1").unwrap().outcome);
        });
        assert!(
            log.lines()
                .iter()
                .any(|line| line.ends_with("client_unblocked client=10.0.0.1")),
            "{:?}",
            log.lines()
        );
    }

    /// An unblock notes a deny rule that still refuses the address as the
    /// operator wrote it, also when the rule does not hold the whole IPv6
    /// prefix that the blocklist holds, as a manual block checks the address
    /// as written.
    #[tokio::test]
    async fn an_unblock_notes_a_deny_rule_of_the_address_as_written() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                deny: vec!["2001:db8:1:2::5".to_string()],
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
    /// manual block of a denied address inside an allowed IPv6 prefix logs its
    /// line for the whole prefix, and an allow rule holds that prefix.
    #[tokio::test]
    async fn only_a_change_of_the_allow_or_deny_rules_lifts_a_block() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                allow: vec!["2001:db8::/32".to_string()],
                deny: vec!["2001:db8:1:2::5".to_string()],
                ..Default::default()
            },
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
            controller
                .block_client_manually("2001:db8:1:2::5", 600)
                .unwrap();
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
            assert!(
                !controller
                    .add_access_rule(AccessRuleList::Deny, "2001:db8:1:2::5")
                    .unwrap()
                    .outcome
            );
            assert!(
                controller
                    .add_access_rule(AccessRuleList::Deny, "2001:db8::/32")
                    .is_err()
            );
            assert!(
                !controller
                    .remove_access_rule(AccessRuleList::Allow, "2001:db8:1::/48")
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
            lines[0].contains("client_blocked client=2001:db8:1:2::/64 reason=manual ttl_secs="),
            "{lines:#?}"
        );

        let log = capture_plain(|| {
            assert!(
                controller
                    .remove_access_rule(AccessRuleList::Deny, "2001:db8:1:2::5")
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
        let block = controller
            .block_client_manually("2001:db8:1:2::5", 60)
            .unwrap();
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
        controller.block_client_manually("10.0.0.1", 60).unwrap();
        assert_eq!(controller.blocklist(10).clients.len(), 2);
        assert_eq!(controller.status().blocked_clients, 1);
    }

    #[tokio::test]
    async fn a_manual_block_under_dry_run_is_kept_and_logs_no_block_line() {
        let controller = TrafficController::init_for_test(policy_config(true, PolicyKind::Spam));
        let log = capture_plain(|| {
            controller.block_client_manually("10.0.0.1", 300).unwrap();
            assert!(controller.dry_run());
            assert!(controller.check(&Some(CLIENT), &None).is_ok());
            assert_eq!(controller.blocklist(10).clients.len(), 1);
            assert!(controller.unblock_client("10.0.0.1").unwrap().outcome);
        });
        // Only the unblock line, which the node logs for every unblock.
        let [line] = log.lines().try_into().unwrap();
        assert!(line.ends_with("client_unblocked client=10.0.0.1"), "{line}");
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
        let warned = |log: &block_log::tests::CapturedLog| {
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
            controller
                .block_client_manually(&format!("10.0.0.{last}"), 60)
                .unwrap();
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
            .add_access_rule(AccessRuleList::Allow, "::ffff:198.51.100.0/120")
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
                allow: vec!["198.51.100.0/24".to_string()],
                deny: vec![],
                default: DefaultAction::Deny,
                forwarders: vec![],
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
        assert_eq!(decisions, [ClientAccess::Limited]);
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
                allow: vec![CLIENT.to_string()],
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
            .add_access_rule(AccessRuleList::Allow, &CLIENT.to_string())
            .unwrap();
        assert!(controller.check(&Some(CLIENT), &None).unwrap().is_allowed());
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
                .add_access_rule(AccessRuleList::Allow, "10.0.0.0/24")
                .unwrap()
                .outcome
        );
        assert!(
            controller
                .check(&Some(stranger), &None)
                .unwrap()
                .is_allowed()
        );
        assert!(
            controller
                .remove_access_rule(AccessRuleList::Allow, "::ffff:10.0.0.0/120")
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
            .add_access_rule(AccessRuleList::Allow, "10.0.0.5/24")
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
            .add_access_rule(AccessRuleList::Allow, "10.0.0.0/24")
            .unwrap();
        let error = controller
            .remove_access_rule(AccessRuleList::Allow, "10.0.0.7/24")
            .unwrap_err();
        assert!(matches!(error, IotaError::InvalidAdminRequest(_)));
        assert_eq!(
            error.to_string(),
            "Invalid admin request: \"10.0.0.7/24\": 10.0.0.7/24 has host bits set: write \
             10.0.0.0/24 for the network, or 10.0.0.7 for the address"
        );
        assert!(
            controller
                .check(&Some(stranger), &None)
                .unwrap()
                .is_allowed()
        );
    }

    #[tokio::test]
    async fn the_admin_api_rejects_an_invalid_access_rule() {
        let controller = denying_by_default();
        assert!(matches!(
            controller.add_access_rule(AccessRuleList::Deny, "10.0.0.0/40"),
            Err(IotaError::InvalidAdminRequest(_))
        ));
    }

    /// A network cannot be both allowed and denied, however the request
    /// writes it. The refusal names the list to remove the network from first,
    /// and changes no rule.
    #[tokio::test]
    async fn the_admin_api_rejects_a_network_that_the_other_list_holds() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                allow: vec!["10.0.0.0/24".to_string()],
                deny: vec!["192.0.2.7".to_string()],
                ..Default::default()
            },
            dry_run: false,
            ..Default::default()
        });
        let refusal_to_deny = "Cannot add 10.0.0.0/24 to the deny rules: the allow rules hold it. \
                               Remove it from the allow rules first.";
        let refusal_to_allow = "Cannot add 192.0.2.7/32 to the allow rules: the deny rules hold \
                                it. Remove it from the deny rules first.";
        for (list, rule, refusal) in [
            (AccessRuleList::Deny, "10.0.0.0/24", refusal_to_deny),
            (AccessRuleList::Deny, "::ffff:10.0.0.0/120", refusal_to_deny),
            (AccessRuleList::Allow, "192.0.2.7/32", refusal_to_allow),
            (AccessRuleList::Allow, "::ffff:192.0.2.7", refusal_to_allow),
        ] {
            let Err(IotaError::InvalidAdminRequest(message)) =
                controller.add_access_rule(list, rule)
            else {
                panic!("{list:?} {rule} must be rejected");
            };
            assert_eq!(message, format!("{rule:?}: {refusal}"));
        }
        assert_eq!(
            controller.access_rules(),
            AccessRules {
                allow: vec!["10.0.0.0/24".to_string()],
                deny: vec!["192.0.2.7/32".to_string()],
                ..Default::default()
            }
        );
        assert!(controller.check(&Some(CLIENT), &None).unwrap().is_allowed());
        assert_eq!(
            controller
                .check(&Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))), &None)
                .unwrap_err(),
            ClientRefused
        );
        assert_eq!(controller.metrics.allow_rules.get(), 1);
        assert_eq!(controller.metrics.deny_rules.get(), 1);

        // A network inside a network of the other list is not the same
        // network.
        assert!(
            controller
                .add_access_rule(AccessRuleList::Deny, "10.0.0.7")
                .unwrap()
                .outcome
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
                    allow: vec![CLIENT.to_string()],
                    ..Default::default()
                },
                ..policy_config(false, kind)
            });
            let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
            assert!(checked_client.is_allowed());

            // The decision of the check holds for its tallies, also after the
            // rule is gone.
            controller
                .remove_access_rule(AccessRuleList::Allow, &CLIENT.to_string())
                .unwrap();
            for _ in 0..3 {
                tally_breaching(&checked_client, kind);
            }
            assert_eq!(controller.metrics.tallies.get(), 0);
            assert!(!controller.check(&Some(CLIENT), &None).unwrap().is_allowed());
        }
    }

    #[tokio::test]
    async fn a_client_that_no_allow_rule_serves_is_tallied() {
        for kind in ALL_KINDS {
            let controller = TrafficController::init_for_test(policy_config(false, kind));
            let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
            assert!(!checked_client.is_allowed());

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
                    deny: vec![CLIENT.to_string()],
                    ..Default::default()
                },
                ..policy_config(dry_run, PolicyKind::Spam)
            });
            let checked_client = controller.check(&Some(CLIENT), &None);
            if dry_run {
                let checked_client = checked_client.expect("dry run serves a denied client");
                assert!(!checked_client.is_allowed());
                tally_breaching(&checked_client, PolicyKind::Spam);
                assert_eq!(controller.metrics.tallies.get(), 1);
            } else {
                assert_eq!(checked_client.unwrap_err(), ClientRefused);
            }
        }
    }

    #[tokio::test]
    async fn a_checked_client_keeps_the_decision_of_its_check() {
        let controller = TrafficController::init_for_test(policy_config(false, PolicyKind::Spam));
        let checked_client = controller.check(&Some(CLIENT), &None).unwrap();
        assert!(!checked_client.is_allowed());

        // A rule added after the check does not spare the tally.
        controller
            .add_access_rule(AccessRuleList::Allow, &CLIENT.to_string())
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
                .add_access_rule(AccessRuleList::Allow, &CLIENT.to_string())
                .unwrap();
        });
        assert_eq!(controller.blocklist(10), BlockedClients::default());
        assert_eq!(unblock_lines_of_the_client(&log), 1, "{:#?}", log.lines());
    }

    #[tokio::test]
    async fn removing_a_longer_deny_rule_inside_an_allowed_network_lifts_the_block_inside() {
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                allow: vec!["10.0.0.0/24".to_string()],
                deny: vec![CLIENT.to_string()],
                default: DefaultAction::Limit,
                forwarders: vec![],
            },
            ..policy_config(false, PolicyKind::Spam)
        });
        controller
            .block_client_manually(&CLIENT.to_string(), 60)
            .unwrap();

        let log = capture_plain(|| {
            controller
                .remove_access_rule(AccessRuleList::Deny, &CLIENT.to_string())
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
            .add_access_rule(AccessRuleList::Allow, &CLIENT.to_string())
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
            .add_access_rule(AccessRuleList::Allow, &CLIENT.to_string())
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
            access_rules: AccessRules {
                allow: with_allow_rule
                    .then(|| row.allow_rule.to_string())
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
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
    }

    const NOT_BLOCKED: Expected = Expected {
        blocked: false,
        neighbour_refused: false,
        banned: false,
    };

    const BLOCKED_AND_BANNED: Expected = Expected {
        blocked: true,
        neighbour_refused: true,
        banned: true,
    };

    const BLOCKED_WITH_NO_LINE: Expected = Expected {
        blocked: true,
        neighbour_refused: true,
        banned: false,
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
    /// - the node logged no warning.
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
        let allow_rule_in_force = controller
            .access_rules()
            .allow
            .contains(&allow_rule.to_string());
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
                    .is_ok_and(|client| client.is_allowed()),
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
            !lines.iter().any(|line| line.contains(" WARN ")),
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
                        .add_access_rule(AccessRuleList::Allow, row.allow_rule)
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
    /// address that a longer deny rule decides for, checked before the rules
    /// go in and tallied after. A manual block of that address still blocks
    /// the key, as it decides on the address as written.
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
                    .add_access_rule(AccessRuleList::Allow, row.allow_rule)
                    .unwrap();
                controller
                    .add_access_rule(AccessRuleList::Deny, "2001:db8:1:2::5")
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

            let block = controller
                .block_client_manually("2001:db8:1:2::5", 60)
                .unwrap();
            assert_eq!(
                (block.client.as_str(), block.reason),
                (row.key, BlockReason::Manual),
                "{context}"
            );
        }
    }

    /// A manual block is rejected only where an allow rule decides for the
    /// address or the prefix as written: for an address, that address; for a
    /// prefix, the prefix as a whole. Otherwise it blocks the key with its
    /// block line, outside dry run, and under dry run once dry run goes off.
    #[tokio::test]
    async fn a_manual_block_is_rejected_only_where_an_allow_rule_decides_for_the_target_as_written()
    {
        let cases = [
            (
                ipv4_key(),
                "10.0.0.1",
                Some("The allow rule 10.0.0.1/32 serves 10.0.0.1; remove the rule first"),
            ),
            (
                ipv4_key(),
                "::ffff:10.0.0.1",
                Some("The allow rule 10.0.0.1/32 serves 10.0.0.1; remove the rule first"),
            ),
            (
                ipv6_key_that_an_allow_rule_serves_whole(),
                "2001:db8:1:2::5",
                Some(
                    "The allow rule 2001:db8:1::/48 serves 2001:db8:1:2::5; remove the rule first",
                ),
            ),
            (
                ipv6_key_that_an_allow_rule_serves_whole(),
                "2001:db8:1:2::/64",
                Some(
                    "The allow rule 2001:db8:1::/48 serves 2001:db8:1:2::/64; remove the rule \
                     first",
                ),
            ),
            (
                ipv6_key_with_an_allowed_address_inside(),
                "2001:db8:1:2::5",
                None,
            ),
            (
                ipv6_key_with_an_allowed_address_inside(),
                "2001:db8:1:2::/64",
                None,
            ),
            (
                ipv6_key_with_an_allowed_address_inside(),
                "2001:db8:1:2::7",
                Some(
                    "The allow rule 2001:db8:1:2::7/128 serves 2001:db8:1:2::7; remove the rule \
                     first",
                ),
            ),
            (
                ipv6_56_key_with_an_allowed_60_inside(),
                "2001:db8:1:5::1",
                None,
            ),
            (
                ipv6_56_key_with_an_allowed_60_inside(),
                "2001:db8:1::/56",
                None,
            ),
            (
                ipv6_56_key_with_an_allowed_60_inside(),
                "2001:db8:1:27::1",
                Some(
                    "The allow rule 2001:db8:1:20::/60 serves 2001:db8:1:27::1; remove the rule \
                     first",
                ),
            ),
        ];
        for (row, target, rejection) in cases {
            for dry_run in [false, true] {
                let context = format!("{target}, dry run {dry_run}");
                let controller = controller_for(&row, dry_run, true);
                let log = CapturedLog::default();
                let mut block = None;
                capture_plain_into(&log, || {
                    block = Some(controller.block_client_manually(target, 300));
                });
                let expected = match (block.unwrap(), rejection) {
                    (Ok(block), None) => {
                        assert_eq!(
                            (block.client.as_str(), block.reason),
                            (row.key, BlockReason::Manual),
                            "{context}"
                        );
                        BLOCKED_AND_BANNED
                    }
                    (Err(err), Some(rejection)) => {
                        assert_eq!(
                            err.to_string(),
                            format!("Invalid admin request: {rejection}"),
                            "{context}"
                        );
                        NOT_BLOCKED
                    }
                    (block, _) => panic!("{context}: {block:?}"),
                };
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
                        .add_access_rule(AccessRuleList::Allow, row.allow_rule)
                        .unwrap();
                });
                let after_the_rule = if lifted { NOT_BLOCKED } else { blocked };
                assert_the_block_line_goals(&controller, &row, &log.lines(), after_the_rule);

                if dry_run {
                    capture_plain_into(&log, || set_dry_run(&controller, false));
                }
                capture_plain_into(&log, || {
                    controller
                        .add_access_rule(AccessRuleList::Deny, "192.0.2.1")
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
        let rules = AccessRules {
            allow: vec!["203.0.113.7".to_string(), "::ffff:10.0.0.0/104".to_string()],
            deny: vec![
                "2001:db8::1".to_string(),
                "::ffff:198.51.100.0/120".to_string(),
            ],
            default: DefaultAction::Deny,
            forwarders: vec!["::ffff:10.0.0.0/120".to_string()],
        };
        let controller = TrafficController::init_for_test(PolicyConfig {
            access_rules: rules.clone(),
            ..Default::default()
        });
        let canonical = canonical_access_rules(&rules).unwrap();
        assert_eq!(canonical, controller.access_rules());
        assert_eq!(canonical.allow, ["203.0.113.7/32", "10.0.0.0/8"]);
        assert_eq!(canonical.forwarders, ["10.0.0.0/24"]);
        let error = canonical_access_rules(&AccessRules {
            deny: vec!["10.0.0.300".to_string()],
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

    /// The key of the listed IPv4 forwarder [`FORWARDER`] itself.
    fn ipv4_key_of_a_forwarder() -> (KeyRow, IpAddr) {
        let row = KeyRow {
            ipv6_prefix_len: 64,
            key: "10.0.0.5",
            allow_rule: "10.0.0.5",
            neighbour: FORWARDER,
            allowed: FORWARDER,
        };
        (row, FORWARDER)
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
        policy_config.access_rules.forwarders = vec![forwarder.to_string()];
        TrafficController::init_for_test(policy_config)
    }

    /// The user that the forwarders of the block line tests name.
    const USER_OF_THE_FORWARDER: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));

    /// Checks a request in which `forwarder` names [`USER_OF_THE_FORWARDER`].
    fn check_request_of_the_user_of(
        controller: &TrafficController,
        forwarder: IpAddr,
    ) -> Result<CheckedClient, ClientRefused> {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            FORWARDED_CLIENT_IP_HEADER,
            USER_OF_THE_FORWARDER.to_string().parse().unwrap(),
        );
        controller.resolve_forwarded_client_and_check(Some(forwarder), &headers)
    }

    /// Asserts the goals of [`assert_the_block_line_goals`] for the key of
    /// `row`, which holds the listed forwarder `forwarder`, and these:
    /// - the node decides the own requests of the forwarder as those of the neighbour, since for
    ///   them it is a client like any other;
    /// - the node refuses the requests in which the forwarder names a user exactly when
    ///   `users_refused`;
    /// - a firewall bans no key that holds a forwarder, since that would cut off the users that it
    ///   names.
    fn assert_the_block_line_goals_with_a_forwarder(
        controller: &TrafficController,
        row: &KeyRow,
        forwarder: IpAddr,
        lines: &[String],
        expected: Expected,
        users_refused: bool,
    ) {
        assert_the_block_line_goals(controller, row, lines, expected);
        let context = format!("{}, {expected:?}, lines: {lines:#?}", row.key);
        let own_request =
            controller.resolve_forwarded_client_and_check(Some(forwarder), &http::HeaderMap::new());
        assert_eq!(
            own_request.is_err(),
            expected.neighbour_refused,
            "{context}"
        );
        assert_eq!(
            check_request_of_the_user_of(controller, forwarder).is_err(),
            users_refused,
            "{context}"
        );
        assert!(
            !banned_by_the_block_lines(lines).contains(row.key),
            "a firewall bans a forwarder: {context}"
        );
    }

    /// A breach of the neighbour, or of the forwarder in its own requests,
    /// blocks the key with no block line. The block refuses the own requests
    /// of the forwarder, but not the users that it names. A breach of a key
    /// that holds no forwarder still logs its line.
    #[tokio::test]
    async fn a_breach_inside_the_key_of_a_forwarder_blocks_it_with_no_block_line() {
        for ((row, forwarder), other_client, line_of_the_other_client) in [
            (
                ipv4_key_of_a_forwarder(),
                CLIENT,
                "client_blocked client=10.0.0.1 reason=spam ttl_secs=120",
            ),
            (
                ipv6_key_with_a_forwarder_inside(),
                address("2001:db8:1:3::9"),
                "client_blocked client=2001:db8:1:3::/64 reason=spam ttl_secs=120",
            ),
        ] {
            for breaching in [row.neighbour, forwarder] {
                let controller = controller_with_a_forwarder_for(&row, forwarder, false, false);
                let log = capture_plain(|| {
                    let own_request = controller
                        .resolve_forwarded_client_and_check(
                            Some(breaching),
                            &http::HeaderMap::new(),
                        )
                        .unwrap();
                    own_request.tally(Weight::one(), None);
                });
                assert_the_block_line_goals_with_a_forwarder(
                    &controller,
                    &row,
                    forwarder,
                    &log.lines(),
                    BLOCKED_WITH_NO_LINE,
                    false,
                );

                let log = capture_plain(|| breach_of(&controller, other_client));
                let [line] = log.block_lines().try_into().unwrap();
                assert!(line.ends_with(line_of_the_other_client), "{line}");
            }
        }
    }

    /// A manual block of the key of a forwarder is accepted, also when an
    /// allow rule serves another address of the key, and logs no block line.
    /// It refuses the users that the forwarder names too.
    #[tokio::test]
    async fn a_manual_block_of_the_key_of_a_forwarder_logs_no_block_line() {
        for (row, forwarder, with_allow_rule) in [
            (ipv6_key_with_a_forwarder_inside(), false),
            (ipv6_key_with_a_forwarder_inside(), true),
            (ipv4_key_of_a_forwarder(), false),
        ]
        .map(|((row, forwarder), with_allow_rule)| (row, forwarder, with_allow_rule))
        {
            let controller =
                controller_with_a_forwarder_for(&row, forwarder, false, with_allow_rule);
            let mut block = None;
            let log = capture_plain(|| {
                block = Some(controller.block_client_manually(&row.neighbour.to_string(), 300));
            });
            let block = block.unwrap().expect("the block is accepted");
            assert_eq!(
                (block.client.as_str(), block.reason),
                (row.key, BlockReason::Manual)
            );
            assert_the_block_line_goals_with_a_forwarder(
                &controller,
                &row,
                forwarder,
                &log.lines(),
                BLOCKED_WITH_NO_LINE,
                true,
            );
        }
    }

    /// A block of the key of a forwarder under dry run gets no block line when
    /// dry run goes off, also when an allow rule for another address of the
    /// key went in meanwhile. An unblock still logs its unblock line, as every
    /// unblock does, so that a firewall can lift a ban from before the
    /// forwarder was listed.
    #[tokio::test]
    async fn dry_run_going_off_logs_no_line_for_the_key_of_a_forwarder_and_an_unblock_logs_one() {
        for (row, forwarder, add_allow_rule) in [
            (ipv6_key_with_a_forwarder_inside(), false),
            (ipv6_key_with_a_forwarder_inside(), true),
            (ipv4_key_of_a_forwarder(), false),
        ]
        .map(|((row, forwarder), add_allow_rule)| (row, forwarder, add_allow_rule))
        {
            let controller = controller_with_a_forwarder_for(&row, forwarder, true, false);
            let log = CapturedLog::default();
            capture_plain_into(&log, || {
                breach_of(&controller, row.neighbour);
                if add_allow_rule {
                    controller
                        .add_access_rule(AccessRuleList::Allow, row.allow_rule)
                        .unwrap();
                }
            });
            let under_dry_run = Expected {
                neighbour_refused: false,
                ..BLOCKED_WITH_NO_LINE
            };
            assert_the_block_line_goals_with_a_forwarder(
                &controller,
                &row,
                forwarder,
                &log.lines(),
                under_dry_run,
                false,
            );

            capture_plain_into(&log, || set_dry_run(&controller, false));
            assert_the_block_line_goals_with_a_forwarder(
                &controller,
                &row,
                forwarder,
                &log.lines(),
                BLOCKED_WITH_NO_LINE,
                false,
            );

            capture_plain_into(&log, || {
                assert!(controller.unblock_client(row.key).unwrap().outcome);
            });
            assert_the_block_line_goals_with_a_forwarder(
                &controller,
                &row,
                forwarder,
                &log.lines(),
                NOT_BLOCKED,
                false,
            );
            assert_eq!(unblock_lines_of(row.key, &log.lines()), 1, "{}", row.key);
        }
    }

    /// A manual block in the key of a forwarder stops the requests in which
    /// the forwarder names a user, whoever the operator named: the forwarder,
    /// another address of its IPv6 prefix, or the whole prefix, since the
    /// policies count the prefix as one client. A block after a breach stops
    /// only the own requests of the forwarder, also after a manual block
    /// ended.
    #[tokio::test]
    async fn a_manual_block_in_the_key_of_a_forwarder_stops_its_users_and_a_breach_does_not() {
        let (ipv6_row, ipv6_forwarder) = ipv6_key_with_a_forwarder_inside();
        let (ipv4_row, ipv4_forwarder) = ipv4_key_of_a_forwarder();
        let cases = [
            (&ipv6_row, ipv6_forwarder, "2001:db8:1:2::9"),
            (&ipv6_row, ipv6_forwarder, "2001:db8:1:2::5"),
            (&ipv6_row, ipv6_forwarder, "2001:db8:1:2::/64"),
            (&ipv4_row, ipv4_forwarder, "10.0.0.5"),
            (&ipv4_row, ipv4_forwarder, "::ffff:10.0.0.5"),
        ];
        for (row, forwarder, target) in cases {
            let controller = controller_with_a_forwarder_for(row, forwarder, false, false);
            let log = capture_plain(|| {
                controller.block_client_manually(target, 300).unwrap();
            });
            assert!(
                check_request_of_the_user_of(&controller, forwarder).is_err(),
                "{target}"
            );
            assert_the_block_line_goals_with_a_forwarder(
                &controller,
                row,
                forwarder,
                &log.lines(),
                BLOCKED_WITH_NO_LINE,
                true,
            );
        }

        for (row, forwarder) in [(&ipv6_row, ipv6_forwarder), (&ipv4_row, ipv4_forwarder)] {
            for breaching in [row.neighbour, forwarder] {
                let controller = controller_with_a_forwarder_for(row, forwarder, false, false);
                let log = capture_plain(|| {
                    controller
                        .resolve_forwarded_client_and_check(
                            Some(breaching),
                            &http::HeaderMap::new(),
                        )
                        .unwrap()
                        .tally(Weight::one(), None);
                });
                assert_the_block_line_goals_with_a_forwarder(
                    &controller,
                    row,
                    forwarder,
                    &log.lines(),
                    BLOCKED_WITH_NO_LINE,
                    false,
                );

                // A breach after a manual block ended is not manual.
                let controller = controller_with_a_forwarder_for(row, forwarder, false, false);
                controller
                    .block_client_manually(&forwarder.to_string(), 300)
                    .unwrap();
                controller.client_access.expire_client_blocks();
                let log = capture_plain(|| breach_of(&controller, breaching));
                assert_the_block_line_goals_with_a_forwarder(
                    &controller,
                    row,
                    forwarder,
                    &log.lines(),
                    BLOCKED_WITH_NO_LINE,
                    false,
                );
            }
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
    /// the user with no block line, and leaves the forwarder and its other
    /// users served. The own requests of the forwarder are charged to the key
    /// of the forwarder, and a breach there blocks the key with no block
    /// line, but leaves the users of the forwarder served.
    #[tokio::test]
    async fn a_count_limit_charges_a_user_that_a_forwarder_names_as_the_user() {
        let other_user = || {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                FORWARDED_CLIENT_IP_HEADER,
                http::HeaderValue::from_static("198.51.100.8"),
            );
            headers
        };
        for limit in CountLimit::ALL {
            let (response_items, rendered_fields) = counts_for(limit, 101);
            for (row, forwarder) in [
                ipv6_key_with_a_forwarder_inside(),
                ipv4_key_of_a_forwarder(),
            ] {
                let controller_with_a_forwarder = || {
                    let mut policy_config = PolicyConfig {
                        spam_policy_type: count_limited(limit, 10),
                        ..policy_config_for(&row, false, false)
                    };
                    policy_config.access_rules.forwarders = vec![forwarder.to_string()];
                    TrafficController::init_for_test(policy_config)
                };
                let context = format!("{}, {limit:?}", row.key);

                let controller = controller_with_a_forwarder();
                let log = capture_plain(|| {
                    check_request_of_the_user_of(&controller, forwarder)
                        .expect("the user is served")
                        .tally_with_response_counts(
                            Weight::one(),
                            None,
                            response_items,
                            rendered_fields,
                        );
                });
                let lines = log.lines();
                assert_the_block_line_goals_with_a_forwarder(
                    &controller,
                    &row,
                    forwarder,
                    &lines,
                    NOT_BLOCKED,
                    true,
                );
                assert_eq!(log.block_lines(), Vec::<String>::new(), "{context}");
                assert!(
                    controller
                        .check(&Some(USER_OF_THE_FORWARDER), &None)
                        .is_err(),
                    "{context}"
                );
                let [blocked] = controller.blocklist(10).clients.try_into().unwrap();
                assert_eq!(
                    (blocked.client, blocked.reason),
                    (USER_OF_THE_FORWARDER.to_string(), count_limit_reason(limit)),
                    "{context}"
                );
                assert!(
                    controller
                        .resolve_forwarded_client_and_check(Some(forwarder), &other_user())
                        .is_ok(),
                    "{context}"
                );

                let controller = controller_with_a_forwarder();
                let log = capture_plain(|| {
                    controller
                        .resolve_forwarded_client_and_check(
                            Some(forwarder),
                            &http::HeaderMap::new(),
                        )
                        .expect("the forwarder is served")
                        .tally_with_response_counts(
                            Weight::one(),
                            None,
                            response_items,
                            rendered_fields,
                        );
                });
                assert_the_block_line_goals_with_a_forwarder(
                    &controller,
                    &row,
                    forwarder,
                    &log.lines(),
                    BLOCKED_WITH_NO_LINE,
                    false,
                );
                assert_the_count_limit_goals(
                    &controller,
                    &row,
                    &log.lines(),
                    BLOCKED_WITH_NO_LINE,
                    limit,
                );
            }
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
            policy_config.access_rules.forwarders = vec![FORWARDER.to_string()];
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
                    ..Default::default()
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

    /// Every tally in production carries counts of 0 yet. They charge no
    /// count limit, also at a threshold of 0, which breaches on any charge.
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
