// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use rand::distr::Distribution;
use serde::{Deserialize, Serialize, de::Deserializer};
use serde_with::serde_as;

/// The source that should be used to identify the client's
/// IP address. To be used to configure cases where a node has
/// infra running in front of the node that is separate from the
/// protocol, such as a load balancer. Note that this is not the
/// same as the client type (e.g a direct client vs a proxy client,
/// as in the case of a fullnode driving requests from many clients).
///
/// For x-forwarded-for, the usize parameter is the number of forwarding
/// hops between the client and the node for requests going your infra
/// or infra provider. Example:
///
/// ```ignore
///     (client) -> { (global proxy) -> (regional proxy) -> (node) }
/// ```
///
/// where
///
/// ```ignore
///     { <server>, ... }
/// ```
///
/// are controlled by the Node operator / their cloud provider.
/// In this case, we set:
///
/// ```ignore
/// policy-config:
///    client-id-source:
///      x-forwarded-for: 2
///    ...
/// ```
///
/// NOTE: x-forwarded-for: 0 is a special case value that can be used by Node
/// operators to discover the number of hops that should be configured. To use:
///
/// 1. Set `x-forwarded-for: 0` for the `client-id-source` in the config.
/// 2. Run the node and query any endpoint (AuthorityServer for validator, or json rpc for rpc node)
///    from a known IP address.
/// 3. Search for lines containing `x-forwarded-for` in the logs. The log lines should contain the
///    contents of the `x-forwarded-for` header, if present, or a corresponding error if not.
/// 4. The value for number of hops is derived from any such log line that contains your known IP
///    address, and is defined as 1 + the number of IP addresses in the `x-forwarded-for` that occur
///    **after** the known client IP address. Example:
///
/// ```ignore
///     [<known client IP>] <--- number of hops is 1
///     ["1.2.3.4", <known client IP>, "5.6.7.8", "9.10.11.12"] <--- number of hops is 3
/// ```
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ClientIdSource {
    #[default]
    SocketAddr,
    XForwardedFor(usize),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TrafficControlReconfigParams {
    pub error_threshold: Option<u64>,
    pub spam_threshold: Option<u64>,
    pub dry_run: Option<bool>,
    pub connection_blocklist_ttl_sec: Option<u64>,
    pub proxy_blocklist_ttl_sec: Option<u64>,
    /// Sets `gas-per-sec` of the simulation gas limit. Turning the limit on
    /// takes this and `simulation_burst_gas` together. Refused on a
    /// validator, which serves no simulations.
    pub simulation_gas_per_sec: Option<u64>,
    /// Sets `burst-gas` of the simulation gas limit. Refused when it is below
    /// the computation limit of one transaction in force, and on a validator.
    /// In an answer, the `burst-gas` in force: the computation limit of one
    /// transaction when the configured value is lower.
    pub simulation_burst_gas: Option<u64>,
    /// Sets the default action of the access rules. Outside dry run, `deny`
    /// refuses every client that no allow rule names, except the listed
    /// forwarders and the users that they name. On a validator, the other
    /// nodes that send it requests need allow rules too.
    pub default_action: Option<DefaultAction>,
    /// Sets `response-items-threshold` of the spam policy. Also turns the
    /// limit on, unless `response_items_enabled` is `false`. Refused for a
    /// spam policy other than `freq-threshold`, and on a validator. In an
    /// answer, the threshold, also while the limit is off.
    pub response_items_threshold: Option<u64>,
    /// Turns the response-item limit of the spam policy on or off. Off keeps
    /// the threshold. Refused when the limit has no threshold to turn on.
    /// `true` is refused on a validator. In an answer, whether the limit is
    /// on; `None` for a spam policy other than `freq-threshold`.
    pub response_items_enabled: Option<bool>,
    /// As `response_items_threshold`, for `rendered-fields-threshold`.
    pub rendered_fields_threshold: Option<u64>,
    /// As `response_items_enabled`, for the rendered-field limit.
    pub rendered_fields_enabled: Option<bool>,
}

/// What the default action `deny`, set at runtime, refuses. The admin API
/// answer and the node log give it.
pub const DEFAULT_DENY_WARNING: &str = "Outside dry run, the default action deny refuses every \
    client that no allow rule names, except the listed forwarders and the users that they name. \
    On a validator, the other nodes that send it requests need allow rules too. With \
    `x-forwarded-for`, a request without that header matches no allow rule.";

/// The query of the admin API routes `POST` and `DELETE
/// /traffic-control/access-rules`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRuleChangeQuery {
    pub action: AccessRuleAction,
    pub network: String,
}

/// The query of the admin API route `GET /traffic-control/blocklist`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BlocklistQuery {
    pub limit: Option<usize>,
}

/// The query of the admin API route `DELETE /traffic-control/blocklist`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UnblockQuery {
    pub client: String,
}

/// The query of the admin API route `GET
/// /traffic-control/simulation-gas-balances`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SimulationGasBalancesQuery {
    pub top: Option<usize>,
}

/// The admin API route of the traffic control settings: `GET` reads them,
/// `POST` changes them with a [`TrafficControlReconfigParams`] query.
pub const TRAFFIC_CONTROL_ROUTE: &str = "/traffic-control";
/// The admin API route that reads the settings in force in the shape of
/// `policy-config`, with `GET`.
pub const TRAFFIC_CONTROL_CONFIG_ROUTE: &str = "/traffic-control/config";
/// The admin API route of the access rules: `GET` reads them, `POST` adds a
/// rule and `DELETE` removes one, with an [`AccessRuleChangeQuery`].
pub const TRAFFIC_CONTROL_ACCESS_RULES_ROUTE: &str = "/traffic-control/access-rules";
/// The admin API route of the blocklist: `GET` reads it with a
/// [`BlocklistQuery`], and `DELETE` unblocks a client with an
/// [`UnblockQuery`].
pub const TRAFFIC_CONTROL_BLOCKLIST_ROUTE: &str = "/traffic-control/blocklist";
/// The admin API route that reads the lowest simulation gas balances, with
/// `GET` and a [`SimulationGasBalancesQuery`].
pub const TRAFFIC_CONTROL_SIMULATION_GAS_BALANCES_ROUTE: &str =
    "/traffic-control/simulation-gas-balances";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Weight(f32);

impl Weight {
    pub fn new(value: f32) -> Result<Self, &'static str> {
        if (0.0..=1.0).contains(&value) {
            Ok(Self(value))
        } else {
            Err("Weight must be between 0.0 and 1.0")
        }
    }

    pub fn one() -> Self {
        Self(1.0)
    }

    pub fn zero() -> Self {
        Self(0.0)
    }

    pub fn value(&self) -> f32 {
        self.0
    }

    pub fn is_sampled(&self) -> bool {
        let mut rng = rand::rng();
        // `Uniform::new` excludes the upper bound, so a weight of 1.0 accepts every
        // sample.
        let sample = rand::distr::Uniform::new(0.0, 1.0)
            .unwrap()
            .sample(&mut rng);
        self.accepts(sample)
    }

    fn accepts(&self, sample: f32) -> bool {
        sample < self.value()
    }
}

fn validate_sample_rate<'de, D>(deserializer: D) -> Result<Weight, D::Error>
where
    D: Deserializer<'de>,
{
    let value = f32::deserialize(deserializer)?;
    Weight::new(value)
        .map_err(|_| serde::de::Error::custom("spam-sample-rate must be between 0.0 and 1.0"))
}

impl PartialEq for Weight {
    fn eq(&self, other: &Self) -> bool {
        self.value() == other.value()
    }
}

/// A `freq-threshold` policy. A `policy-config` gives each key of the policy
/// that it does not set the value of the default DoS protection policy for the
/// role of the policy: see [`PolicyConfig::default_dos_protection_policy`].
#[serde_as]
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct FreqThresholdConfig {
    /// Sustained tallies per second allowed from a single direct client. Zero
    /// blocks every client; values above 10^9 are clamped.
    pub client_threshold: u64,
    /// Sustained tallies per second allowed from a single proxied client.
    pub proxied_client_threshold: u64,
    /// The burst allowance, in seconds of the sustained rate. A client can
    /// send `threshold * burst_secs` tallies back to back before the node
    /// blocks it. The node limits the burst to `u32::MAX` tallies. A value of
    /// zero stops the node at startup. The former name `window-size-secs` is
    /// deprecated, but the node continues to accept it.
    pub burst_secs: u64,
    /// Sustained response items per second allowed from a single direct
    /// client: the items, such as objects or transactions, that the node
    /// returns to it. The gRPC reads `GetObjects`, `GetTransactions`,
    /// `ListOwnedObjects` and `ListDynamicFields` charge one for each item
    /// that they return, and one request for the call to `client-threshold`. Absent, the limit is
    /// off. Only `spam-policy-type` takes it: the node does not start with it under
    /// `error-policy-type`. The node charges only the items that `spam-sample-rate` samples,
    /// as for `client-threshold`. The burst is `burst-secs` of this rate. Zero blocks
    /// every client that gets an item; values above 10^9 are clamped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_items_threshold: Option<u64>,
    /// Sustained rendered fields per second allowed from a single direct
    /// client: the fields that the node renders for it, such as the JSON or
    /// the Display of an object. The reads of `response-items-threshold` charge
    /// for each item the rendered fields that their read mask names: `json` of
    /// an object 1, `display` 2, `json_name` of a dynamic field 1 (and `json` 1,
    /// `display` 2 of its `field_object` and `child_object`), `json_contents` of
    /// the events of a transaction 1. One item that charges more than the whole
    /// burst blocks the client at once. Otherwise as `response-items-threshold`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rendered_fields_threshold: Option<u64>,
}

impl Default for FreqThresholdConfig {
    fn default() -> Self {
        Self {
            client_threshold: default_client_threshold(),
            proxied_client_threshold: default_proxied_client_threshold(),
            burst_secs: default_burst_secs(),
            response_items_threshold: None,
            rendered_fields_threshold: None,
        }
    }
}

/// A `freq-threshold` policy as a `policy-config` writes it: a key that the
/// config does not set is `None`.
#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct FreqThresholdInConfig {
    client_threshold: Option<u64>,
    proxied_client_threshold: Option<u64>,
    #[serde(alias = "window-size-secs")]
    burst_secs: Option<u64>,
    response_items_threshold: Option<u64>,
    rendered_fields_threshold: Option<u64>,
}

impl FreqThresholdInConfig {
    /// The policy, with each key that the config does not set taken from the
    /// default DoS protection policy for `role`.
    fn with_defaults_of(self, role: PolicyRole) -> FreqThresholdConfig {
        let default = role.default_freq_threshold();
        FreqThresholdConfig {
            client_threshold: self.client_threshold.unwrap_or(default.client_threshold),
            proxied_client_threshold: self
                .proxied_client_threshold
                .unwrap_or(default.proxied_client_threshold),
            burst_secs: self.burst_secs.unwrap_or(default.burst_secs),
            response_items_threshold: self.response_items_threshold,
            rendered_fields_threshold: self.rendered_fields_threshold,
        }
    }
}

fn default_client_threshold() -> u64 {
    // By default only block clients with an unreasonably high sustained rate,
    // as a client could be a single fullnode proxying the traffic of many
    // behaving clients. In practice this should always be set.
    1_000_000
}

fn default_proxied_client_threshold() -> u64 {
    10
}

fn default_burst_secs() -> u64 {
    30
}

// Serializable representation of policy types, used in config
// in order to easily change in tests or to killswitch. A `policy-config` reads
// it through `PolicyTypeInConfig`.
#[derive(Clone, Serialize, Debug, Default)]
pub enum PolicyType {
    /// Does nothing
    #[default]
    NoOp,

    /// Rate limits each client IP to `threshold` tallies per second, tolerating
    /// a burst of `threshold * burst_secs` tallies.
    #[serde(rename = "freq-threshold")]
    FreqThreshold(FreqThresholdConfig),

    // Below this point are test policies, and thus should not be used in production
    /// Simple policy that adds connection_ip to blocklist when the same
    /// connection_ip is encountered in tally N times. If used in an error
    /// policy, this would trigger after N errors
    TestNConnIP(u64),
    /// Test policy that panics when invoked. To be used as an error policy in
    /// tests that do not expect request errors in order to verify that the
    /// error policy is not invoked
    TestPanicOnInvocation,
}

/// A `spam-policy-type` or `error-policy-type` as a `policy-config` writes
/// it. `freq-threshold` with no keys, or with an empty value, is the policy of
/// the role in the default DoS protection policy.
#[derive(Deserialize)]
enum PolicyTypeInConfig {
    NoOp,
    #[serde(rename = "freq-threshold", alias = "FreqThreshold")]
    FreqThreshold(Option<FreqThresholdInConfig>),
    TestNConnIP(u64),
    TestPanicOnInvocation,
}

impl PolicyTypeInConfig {
    /// The policy, with each key that the config does not set taken from the
    /// default DoS protection policy for `role`.
    fn with_defaults_of(self, role: PolicyRole) -> PolicyType {
        match self {
            Self::NoOp => PolicyType::NoOp,
            Self::FreqThreshold(config) => {
                PolicyType::FreqThreshold(config.unwrap_or_default().with_defaults_of(role))
            }
            Self::TestNConnIP(threshold) => PolicyType::TestNConnIP(threshold),
            Self::TestPanicOnInvocation => PolicyType::TestPanicOnInvocation,
        }
    }
}

/// What a policy of `policy-config` counts. The role decides the values of the
/// default DoS protection policy.
enum PolicyRole {
    /// `spam-policy-type`: the requests of each client.
    Spam,
    /// `error-policy-type`: the errors of each client.
    Error,
}

impl PolicyRole {
    /// The `freq-threshold` policy of this role in the default DoS protection
    /// policy.
    fn default_freq_threshold(self) -> FreqThresholdConfig {
        FreqThresholdConfig {
            client_threshold: match self {
                Self::Spam => 1000,
                Self::Error => 50,
            },
            burst_secs: 5,
            ..FreqThresholdConfig::default()
        }
    }

    /// The policy of this role in the default DoS protection policy.
    fn default_policy_type(self) -> PolicyType {
        PolicyType::FreqThreshold(self.default_freq_threshold())
    }
}

fn default_spam_policy_type() -> PolicyType {
    PolicyRole::Spam.default_policy_type()
}

fn default_error_policy_type() -> PolicyType {
    PolicyRole::Error.default_policy_type()
}

fn deserialize_spam_policy_type<'de, D>(deserializer: D) -> Result<PolicyType, D::Error>
where
    D: Deserializer<'de>,
{
    PolicyTypeInConfig::deserialize(deserializer)
        .map(|policy_type| policy_type.with_defaults_of(PolicyRole::Spam))
}

fn deserialize_error_policy_type<'de, D>(deserializer: D) -> Result<PolicyType, D::Error>
where
    D: Deserializer<'de>,
{
    PolicyTypeInConfig::deserialize(deserializer)
        .map(|policy_type| policy_type.with_defaults_of(PolicyRole::Error))
}

/// Why the node refuses a client on its blocklist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlockReason {
    /// The client exceeded the request limit of the spam policy.
    Spam,
    /// The client exceeded the limit of the error policy.
    Error,
    /// The client exceeded the response-item limit of the spam policy.
    ResponseItems,
    /// The client exceeded the rendered-field limit of the spam policy.
    RenderedFields,
    /// A reason that a later version of the node gives, which this version
    /// does not know. The node never gives it.
    #[serde(other)]
    Unknown,
}

impl std::fmt::Display for BlockReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Spam => "spam",
            Self::Error => "error",
            Self::ResponseItems => "response-items",
            Self::RenderedFields => "rendered-fields",
            Self::Unknown => "unknown",
        })
    }
}

/// The traffic control settings in force, as the admin API reports them.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct TrafficControlStatus {
    pub error_threshold: Option<u64>,
    pub spam_threshold: Option<u64>,
    pub dry_run: bool,
    pub connection_blocklist_ttl_sec: u64,
    pub proxy_blocklist_ttl_sec: u64,
    pub default_action: DefaultAction,
    pub allow_rules: usize,
    pub deny_rules: usize,
    /// The clients with a block in force, as direct clients, as clients that
    /// reached the node through a fullnode, or as both.
    pub blocked_clients: usize,
    pub simulation_gas_limit: Option<SimulationGasLimitStatus>,
    /// The threshold of the response-item limit of the spam policy, also
    /// while the limit is off.
    pub response_items_threshold: Option<u64>,
    /// Whether the response-item limit of the spam policy is on. `None` for a
    /// spam policy other than `freq-threshold`, and from a node of an older
    /// version.
    pub response_items_enabled: Option<bool>,
    /// As `response_items_threshold`, for the rendered-field limit.
    pub rendered_fields_threshold: Option<u64>,
    /// As `response_items_enabled`, for the rendered-field limit.
    pub rendered_fields_enabled: Option<bool>,
}

/// The simulation gas limit in force, as the admin API reports it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct SimulationGasLimitStatus {
    /// How much gas a client's balance refills by each second.
    pub gas_per_sec: u64,
    /// The largest balance a client can save up: the computation limit of one
    /// transaction when the configured `burst-gas` is lower.
    pub burst_gas: u64,
}

/// A client on the blocklist. `client` is an IP address, or an IPv6 prefix
/// such as `2001:db8:1:2::/64`, as the block log line names it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct BlockedClient {
    pub client: String,
    /// Whether the client reached the node through a fullnode.
    pub proxied: bool,
    pub reason: BlockReason,
    pub seconds_left: u64,
}

/// What a change of traffic control through the admin API did, and notes on
/// what the change leaves in force that the operator may not expect. Each
/// note is one or more sentences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrafficControlChange<T> {
    pub outcome: T,
    pub notes: Vec<String>,
}

/// Part of the blocklist: `omitted` clients were left out to keep the list
/// within its limit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct BlockedClients {
    pub clients: Vec<BlockedClient>,
    pub omitted: usize,
}

/// The simulation gas balance of a client that has not got all of its
/// `burst-gas`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ClientGasBalance {
    pub client: String,
    pub gas: u64,
}

/// The clients with the lowest simulation gas balances, lowest first.
/// `omitted` clients were left out to keep the list within its limit. A
/// client with a full balance is not listed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct SimulationGasBalances {
    pub balances: Vec<ClientGasBalance>,
    pub omitted: usize,
}

/// The gas each client may spend on simulations, which run transactions for
/// free: gRPC `SimulateTransactions` and `ViewFunctionCalls`, and JSON-RPC
/// `iota_dryRunTransactionBlock`, `iota_devInspectTransactionBlock` and
/// `iota_view`. Each client has a gas balance that refills by `gas-per-sec` up
/// to `burst-gas`. A simulation reserves the computation limit of one
/// transaction (`max_gas_computation_bucket` of the protocol in force). It is
/// refused while the balance of its client is below that amount. The client's
/// other requests are still served. Both values are in gas units and must be
/// above 0. `burst-gas` must be at least the computation limit of one
/// transaction. If it is lower at node start or after an epoch change, the
/// node uses the limit as `burst-gas` and logs an error. The admin API refuses
/// a lower `burst-gas`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct SimulationGasLimitConfig {
    /// How much gas a client's balance refills by each second.
    pub gas_per_sec: u64,
    /// The largest balance a client can save up.
    pub burst_gas: u64,
}

/// What an access rule does with the clients it matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccessRuleAction {
    /// Serve the client, and let no policy count or block it.
    Allow,
    /// Refuse the client.
    Deny,
}

impl std::fmt::Display for AccessRuleAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        })
    }
}

/// One access rule: what to do with the clients of a network.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct AccessRule {
    pub action: AccessRuleAction,
    /// An IP address, or a network in CIDR notation such as `198.51.100.0/24`.
    pub network: String,
}

/// Where the node put an access rule that an operator added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccessRuleAdded {
    /// The rules held the rule already, and nothing changed.
    AlreadyHeld,
    /// The node put the rule directly before the first rule that holds its
    /// network, which is this rule, in its canonical form.
    Before(AccessRule),
    /// No rule holds the network of the rule, so the node put it at the end.
    AtEnd,
}

/// What the node does with a client that no access rule names and the
/// blocklist does not hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DefaultAction {
    /// Serve the client, and let the policies count it and block it.
    #[default]
    Limit,
    /// Refuse the client.
    Deny,
}

/// The access rules of a node. The node decides for a client in this order:
///
/// 1. The rules: the first rule in `rules` that matches the client decides. With the action `allow`
///    the node serves the client, and no policy counts or blocks it. With the action `deny` the
///    node refuses the client.
/// 2. The blocklist: when no rule matches, the node refuses a client that a policy blocked, until
///    the block expires.
/// 3. `default`: what the node does with every other client. It does not apply to a listed
///    forwarder or to a user that a forwarder names: the node limits them, also under `deny`.
///
/// A rule is an IP address, or a network in CIDR notation such as
/// `198.51.100.0/24`. It matches the full address of the client that connects
/// to the node, or of the client that `client-id-source` names. The node
/// matches an IPv4 client by its IPv4 address, also when the client connects
/// as an IPv4-mapped IPv6 address. IPv4 rules match such a client, and IPv6
/// rules do not. The one exception is an IPv4-mapped rule of `/96` or longer,
/// which the node reads as the IPv4 rule. Under dry run the node serves the
/// clients that a deny rule, the blocklist or the default `deny` refuse, and
/// counts them.
///
/// The node does not start with a list that holds the same network twice, or
/// that holds a rule after a rule that matches all of its addresses, because
/// such a rule can never decide. So a narrower network comes before a wider
/// network that holds it. A network with host bits set, such as
/// `198.51.100.7/24`, stops the node too, because it can mean the network or
/// the address.
///
/// `forwarders` names the services, such as GraphQL and the indexer, that
/// call a fullnode for their own users. They name each user in the
/// [`FORWARDED_CLIENT_IP_HEADER`] header. A deny rule that decides for the
/// forwarder refuses such a request; an allow rule that decides for it, and a
/// block that a policy gave the forwarder, do not. Otherwise
/// the fullnode takes the user as the client of the request, for the rules
/// and every policy, and does not count the forwarder. The default action
/// does not apply to the user: a user that no rule decides for is limited.
/// The header is ignored from any other client. A forwarder's request with no
/// such header is the forwarder's own, and the fullnode checks it as the
/// request of any client, except that the default action does not apply. So
/// is a forwarder's request whose header does not hold exactly one IP
/// address, or names a forwarder, an unspecified address, or a loopback
/// address while the forwarder does not connect over loopback.
/// Validators do not apply `forwarders`, and a validator does not start with
/// them set. A node does not start with a forwarder of prefix length 0, since
/// every client could then name any user. Nor does it start with a forwarder
/// whose host bits are set, such as `10.0.0.5/24`, since it could mean the
/// network or the address.
///
/// ```yaml
/// access-rules:
///   rules:
///     - action: allow
///       network: "203.0.113.7"
///     - action: deny
///       network: "192.0.2.0/24"
///   default: limit
///   forwarders:
///     - 10.0.0.5
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct AccessRules {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<AccessRule>,
    #[serde(default)]
    pub default: DefaultAction,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwarders: Vec<String>,
}

impl AccessRules {
    /// Whether these rules do the same as no `access-rules` in the config.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The header in which a forwarder (see [`AccessRules`]) names the user it
/// calls the node for, as an IP address.
pub const FORWARDED_CLIENT_IP_HEADER: &str = "x-iota-client-ip";

/// The error a config that sets `allow-list` fails to load with.
const ALLOW_LIST_REMOVED: &str = "`allow-list` is no longer supported. To serve only the \
    listed clients, use `access-rules` instead:\n\n  access-rules:\n    rules:\n      \
    - action: allow\n        network: <IP address or CIDR network>\n    default: deny";

/// Accepts `allow-list` only when it is `null`, which older versions wrote
/// for a config without an allowlist.
fn reject_allow_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<Vec<String>>::deserialize(deserializer)? {
        None => Ok(None),
        Some(_) => Err(serde::de::Error::custom(ALLOW_LIST_REMOVED)),
    }
}

#[serde_as]
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct PolicyConfig {
    #[serde(default = "default_client_id_source")]
    pub client_id_source: ClientIdSource,
    #[serde(default = "default_blocklist_ttl_sec")]
    pub connection_blocklist_ttl_sec: u64,
    #[serde(default = "default_blocklist_ttl_sec")]
    pub proxy_blocklist_ttl_sec: u64,
    #[serde(
        default = "default_spam_policy_type",
        deserialize_with = "deserialize_spam_policy_type"
    )]
    pub spam_policy_type: PolicyType,
    #[serde(
        default = "default_error_policy_type",
        deserialize_with = "deserialize_error_policy_type"
    )]
    pub error_policy_type: PolicyType,
    #[serde(
        default = "dos_protection_spam_sample_rate",
        deserialize_with = "validate_sample_rate"
    )]
    /// Note that this sample policy is applied on top of the
    /// endpoint-specific sample policy (not configurable) which
    /// weighs endpoints by the relative effort required to serve
    /// them. Therefore a sample rate of N will yield an actual
    /// sample rate <= N.
    pub spam_sample_rate: Weight,
    #[serde(default = "default_dry_run")]
    pub dry_run: bool,
    /// No longer accepted: a config that sets `allow-list` to a list fails to
    /// load, with an error that shows the `access-rules` that replace it.
    #[serde(
        default,
        deserialize_with = "reject_allow_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub allow_list: Option<Vec<String>>,
    /// Which clients the node serves without counting them, which it refuses,
    /// and what it does with every other client.
    #[serde(default, skip_serializing_if = "AccessRules::is_default")]
    pub access_rules: AccessRules,
    /// The gas each client may spend on simulations. Absent, simulations have
    /// no gas limit. A validator serves no simulations, so a validator config
    /// that sets it fails to load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulation_gas_limit: Option<SimulationGasLimitConfig>,
    /// How many leading bits of an IPv6 address identify a client, from 32 to
    /// 128. The node cannot see how long a client's own network prefix is, so
    /// it assumes this length for every IPv6 client: the policies count, and
    /// the node blocks, the addresses that share these bits as one client.
    /// One subscriber usually holds a whole /64 and can switch addresses
    /// within it. 128 treats every address as a client of its own. An IPv4
    /// client is always its full address.
    #[serde(default = "default_ipv6_prefix_len")]
    pub ipv6_prefix_len: u8,
}

/// No spam or error policy, and a sample rate of 0.2. This is not what a
/// config loads when it does not set these keys: it gets the values of
/// [`PolicyConfig::default_dos_protection_policy`].
impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            client_id_source: default_client_id_source(),
            connection_blocklist_ttl_sec: default_blocklist_ttl_sec(),
            proxy_blocklist_ttl_sec: default_blocklist_ttl_sec(),
            spam_policy_type: PolicyType::NoOp,
            error_policy_type: PolicyType::NoOp,
            spam_sample_rate: default_spam_sample_rate(),
            dry_run: default_dry_run(),
            allow_list: None,
            access_rules: AccessRules::default(),
            simulation_gas_limit: None,
            ipv6_prefix_len: default_ipv6_prefix_len(),
        }
    }
}

impl PolicyConfig {
    /// The policy of a node whose config has no `policy-config`. A key that a
    /// `policy-config` does not set takes its value here, so a config without
    /// any key loads this policy too.
    pub fn default_dos_protection_policy() -> Self {
        Self {
            client_id_source: ClientIdSource::SocketAddr,
            spam_policy_type: default_spam_policy_type(),
            error_policy_type: default_error_policy_type(),
            spam_sample_rate: dos_protection_spam_sample_rate(),
            dry_run: true,
            ..Self::default()
        }
    }
}

pub fn default_client_id_source() -> ClientIdSource {
    ClientIdSource::SocketAddr
}

pub fn default_blocklist_ttl_sec() -> u64 {
    60
}
pub fn default_ipv6_prefix_len() -> u8 {
    64
}

pub fn default_dry_run() -> bool {
    true
}

pub fn default_spam_sample_rate() -> Weight {
    Weight::new(0.2).unwrap()
}

fn dos_protection_spam_sample_rate() -> Weight {
    Weight::one()
}

#[cfg(test)]
mod tests {
    use super::Weight;

    #[test]
    fn zero_weight_rejects_the_lowest_sample() {
        assert!(!Weight::zero().accepts(0.0));
    }

    #[test]
    fn full_weight_accepts_the_highest_sample() {
        assert!(Weight::one().accepts(1.0 - f32::EPSILON));
    }

    #[test]
    fn the_default_dos_protection_policy_blocks_for_a_nonzero_time() {
        // A TTL of zero would expire every block at once, thus the policy would
        // never keep a client out even with dry run off.
        let policy = super::PolicyConfig::default_dos_protection_policy();
        assert!(policy.connection_blocklist_ttl_sec > 0);
        assert!(policy.proxy_blocklist_ttl_sec > 0);
    }

    #[test]
    fn a_config_with_an_allow_list_fails_to_load_and_names_the_replacement() {
        let error = serde_json::from_str::<super::PolicyConfig>(r#"{"allow-list": ["10.0.0.1"]}"#)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("`allow-list` is no longer supported"),
            "{error}"
        );
        assert!(error.contains("access-rules"), "{error}");
        assert!(error.contains("default: deny"), "{error}");
        assert!(
            error.contains(
                "  access-rules:\n    rules:\n      - action: allow\n        network: <IP \
                 address or CIDR network>\n    default: deny"
            ),
            "{error}"
        );
    }

    /// Older versions wrote `allow-list: null` for every config without an
    /// allowlist, and such a config still loads.
    #[test]
    fn a_config_with_a_null_allow_list_loads() {
        let config: super::PolicyConfig = serde_json::from_str(r#"{"allow-list": null}"#).unwrap();
        assert_eq!(config.allow_list, None);
        assert!(config.access_rules.is_default());
    }

    /// The names that the operator docs use for the simulation gas limit.
    #[test]
    fn a_simulation_gas_limit_loads_from_its_config_names() {
        let config: super::PolicyConfig = serde_json::from_str(
            r#"{"simulation-gas-limit": {"gas-per-sec": 1000000, "burst-gas": 20000000}}"#,
        )
        .unwrap();
        assert_eq!(
            config.simulation_gas_limit,
            Some(super::SimulationGasLimitConfig {
                gas_per_sec: 1_000_000,
                burst_gas: 20_000_000,
            })
        );
        let config: super::PolicyConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.simulation_gas_limit, None);
    }

    /// A key of `simulation-gas-limit` that the node does not know loads and
    /// changes nothing, as in the rest of the node config.
    #[test]
    fn an_unknown_simulation_gas_limit_key_loads_and_changes_nothing() {
        let config: super::PolicyConfig = serde_json::from_str(
            r#"{"simulation-gas-limit": {
                "gas-per-sec": 1000000, "burst-gas": 20000000, "max-simulations": 4
            }}"#,
        )
        .unwrap();
        assert_eq!(
            config.simulation_gas_limit,
            Some(super::SimulationGasLimitConfig {
                gas_per_sec: 1_000_000,
                burst_gas: 20_000_000,
            })
        );
    }

    /// The names that the operator docs use for the trusted forwarders.
    #[test]
    fn forwarders_load_from_their_config_names() {
        let config: super::PolicyConfig = serde_json::from_str(
            r#"{"access-rules": {"forwarders": ["10.0.0.5", "2001:db8::/64"]}}"#,
        )
        .unwrap();
        assert_eq!(
            config.access_rules.forwarders,
            ["10.0.0.5", "2001:db8::/64"]
        );
    }

    /// Unlike any other key of `policy-config`, an unknown key of
    /// `access-rules` stops the node: a misspelled `rules` would drop every rule.
    #[test]
    fn an_unknown_access_rules_key_fails_to_load() {
        let error = serde_json::from_str::<super::PolicyConfig>(
            r#"{"access-rules": {"default-action": "deny"}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown field `default-action`"), "{error}");
    }

    fn rule(action: super::AccessRuleAction, network: &str) -> super::AccessRule {
        super::AccessRule {
            action,
            network: network.to_string(),
        }
    }

    #[test]
    fn access_rules_parse_in_order_with_a_default_of_limit() {
        use super::AccessRuleAction::{Allow, Deny};
        let config: super::PolicyConfig = serde_json::from_str(
            r#"{"access-rules": {"rules": [
                {"action": "deny", "network": "198.51.100.7"},
                {"action": "allow", "network": "198.51.100.0/24"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            config.access_rules.rules,
            [rule(Deny, "198.51.100.7"), rule(Allow, "198.51.100.0/24")]
        );
        assert_eq!(config.access_rules.default, super::DefaultAction::Limit);

        let config: super::PolicyConfig =
            serde_json::from_str(r#"{"access-rules": {"default": "deny"}}"#).unwrap();
        assert_eq!(config.access_rules.default, super::DefaultAction::Deny);
        assert!(config.access_rules.rules.is_empty());
    }

    #[test]
    fn access_rules_are_saved_in_the_order_they_are_held() {
        use super::AccessRuleAction::{Allow, Deny};
        let access_rules = super::AccessRules {
            rules: vec![
                rule(Allow, "192.0.2.7"),
                rule(Deny, "192.0.2.0/24"),
                rule(Allow, "10.0.0.0/8"),
            ],
            default: super::DefaultAction::Deny,
            forwarders: vec![],
        };
        let saved = serde_json::to_string(&access_rules).unwrap();
        assert_eq!(
            saved,
            r#"{"rules":[{"action":"allow","network":"192.0.2.7"},{"action":"deny","network":"192.0.2.0/24"},{"action":"allow","network":"10.0.0.0/8"}],"default":"deny"}"#
        );
        assert_eq!(
            serde_json::from_str::<super::AccessRules>(&saved).unwrap(),
            access_rules
        );
    }

    /// A rule needs both keys, and the action must be one the node knows.
    #[test]
    fn a_rule_without_an_action_or_a_network_or_with_another_action_fails_to_load() {
        for (rule, error) in [
            (r#"{"network": "10.0.0.1"}"#, "missing field `action`"),
            (r#"{"action": "allow"}"#, "missing field `network`"),
            (
                r#"{"action": "alow", "network": "10.0.0.1"}"#,
                "unknown variant `alow`, expected `allow` or `deny`",
            ),
        ] {
            let error_text = serde_json::from_str::<super::PolicyConfig>(&format!(
                r#"{{"access-rules": {{"rules": [{rule}]}}}}"#
            ))
            .unwrap_err()
            .to_string();
            assert!(error_text.contains(error), "{rule}: {error_text}");
        }
    }

    /// The two lists of an earlier form are a key that the node does not know.
    #[test]
    fn the_two_lists_of_an_earlier_form_fail_to_load() {
        for key in ["allow", "deny"] {
            let error = serde_json::from_str::<super::PolicyConfig>(&format!(
                r#"{{"access-rules": {{"{key}": ["198.51.100.0/24"]}}}}"#
            ))
            .unwrap_err()
            .to_string();
            assert!(error.contains(&format!("unknown field `{key}`")), "{error}");
        }
    }

    /// A key that `policy-config` does not know loads and changes nothing,
    /// at each level, as in the rest of the node config.
    #[test]
    fn an_unknown_policy_config_key_loads_and_changes_nothing() {
        let known = r#"{
            "client-id-source": "socket-addr",
            "spam-policy-type": {"freq-threshold": {"client-threshold": 7}},
            "error-policy-type": {"freq-threshold": {"client-threshold": 3}},
            "dry-run": false
        }"#;
        let with_unknown = r#"{
            "client-id-source": "socket-addr",
            "spam-policy-type": {"freq-threshold": {"client-threshold": 7, "unknown-key": 1}},
            "error-policy-type": {"freq-threshold": {"client-threshold": 3, "unknown-key": 1}},
            "dry-run": false,
            "unknown-key": 1
        }"#;
        let known: super::PolicyConfig = serde_json::from_str(known).unwrap();
        let loaded: super::PolicyConfig = serde_json::from_str(with_unknown).unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&known).unwrap()
        );
    }

    /// The keys that earlier versions read load like any unknown key, and a
    /// saved config does not hold them.
    #[test]
    fn the_keys_that_earlier_versions_read_load_and_are_not_saved() {
        let with_old_keys = r#"{
            "spam-policy-type": {"freq-threshold": {
                "client-threshold": 7,
                "update-interval-secs": 1,
                "sketch-capacity": 50000,
                "sketch-probability": 0.999,
                "sketch-tolerance": 0.2
            }},
            "channel-capacity": 6000
        }"#;
        let config: super::PolicyConfig = serde_json::from_str(with_old_keys).unwrap();
        let super::PolicyType::FreqThreshold(spam) = &config.spam_policy_type else {
            panic!("the spam policy is freq-threshold");
        };
        assert_eq!(spam.client_threshold, 7);
        let saved = serde_json::to_string(&config).unwrap();
        for key in [
            "channel-capacity",
            "update-interval-secs",
            "sketch-capacity",
            "sketch-probability",
            "sketch-tolerance",
        ] {
            assert!(!saved.contains(key), "{saved}");
        }
    }

    /// The names that the operator docs use for the limits on response items
    /// and rendered fields.
    #[test]
    fn the_response_item_and_rendered_field_limits_load_from_their_config_names() {
        let config: super::PolicyConfig = serde_json::from_str(
            r#"{"spam-policy-type": {"freq-threshold": {
                "response-items-threshold": 100,
                "rendered-fields-threshold": 200
            }}}"#,
        )
        .unwrap();
        let super::PolicyType::FreqThreshold(spam) = config.spam_policy_type else {
            panic!("the spam policy rate limits");
        };
        assert_eq!(spam.response_items_threshold, Some(100));
        assert_eq!(spam.rendered_fields_threshold, Some(200));

        let config: super::PolicyConfig = serde_json::from_str(
            r#"{"spam-policy-type": {"freq-threshold": {"client-threshold": 5}}}"#,
        )
        .unwrap();
        let super::PolicyType::FreqThreshold(spam) = config.spam_policy_type else {
            panic!("the spam policy rate limits");
        };
        assert_eq!(spam.response_items_threshold, None);
        assert_eq!(spam.rendered_fields_threshold, None);
    }

    /// A limit that is off has no key in a saved config, so that the node
    /// loads the config with the limit off, and an older node loads it too.
    #[test]
    fn a_saved_config_names_only_the_limits_that_are_on() {
        let saved = |config: &super::FreqThresholdConfig| serde_json::to_value(config).unwrap();
        let off = saved(&super::FreqThresholdConfig::default());
        assert_eq!(off.get("response-items-threshold"), None, "{off}");
        assert_eq!(off.get("rendered-fields-threshold"), None, "{off}");

        let on = super::FreqThresholdConfig {
            response_items_threshold: Some(100),
            rendered_fields_threshold: Some(200),
            ..Default::default()
        };
        let loaded: super::PolicyConfig = serde_json::from_value(
            serde_json::json!({"spam-policy-type": {"freq-threshold": saved(&on)}}),
        )
        .unwrap();
        let super::PolicyType::FreqThreshold(loaded) = loaded.spam_policy_type else {
            panic!("the spam policy rate limits");
        };
        assert_eq!(loaded.response_items_threshold, Some(100));
        assert_eq!(loaded.rendered_fields_threshold, Some(200));
    }

    /// The block line names a reason as the admin API lists it.
    #[test]
    fn each_block_reason_has_one_name_in_the_block_line_and_in_the_listing() {
        use super::BlockReason;
        for (reason, name) in [
            (BlockReason::Spam, "spam"),
            (BlockReason::Error, "error"),
            (BlockReason::ResponseItems, "response-items"),
            (BlockReason::RenderedFields, "rendered-fields"),
        ] {
            assert_eq!(reason.to_string(), name);
            assert_eq!(serde_json::to_value(reason).unwrap(), name);
            assert_eq!(
                serde_json::from_value::<BlockReason>(name.into()).unwrap(),
                reason
            );
        }
        // The node gives no reason `manual`, so a listing that names one reads as unknown.
        assert_eq!(
            serde_json::from_value::<BlockReason>("manual".into()).unwrap(),
            BlockReason::Unknown
        );
    }

    #[test]
    fn the_former_burst_key_still_parses() {
        let config: super::PolicyConfig = serde_json::from_str(
            r#"{"error-policy-type": {"freq-threshold": {"window-size-secs": 7}}}"#,
        )
        .unwrap();
        let super::PolicyType::FreqThreshold(error) = config.error_policy_type else {
            panic!("the error policy rate limits");
        };
        assert_eq!(error.burst_secs, 7);
    }

    /// A blocklist answer of a later node can hold a reason that this version
    /// does not know. It still reads, and the reason shows as `unknown`.
    #[test]
    fn a_blocklist_with_a_reason_of_a_later_version_reads() {
        let blocklist: super::BlockedClients = serde_json::from_str(
            r#"{"clients": [
                {"client": "203.0.113.9", "proxied": false, "reason": "spam", "seconds_left": 60},
                {"client": "203.0.113.10", "proxied": false, "reason": "a-later-reason", "seconds_left": 30}
            ], "omitted": 0}"#,
        )
        .unwrap();
        let reasons = blocklist
            .clients
            .iter()
            .map(|block| block.reason)
            .collect::<Vec<_>>();
        assert_eq!(
            reasons,
            [super::BlockReason::Spam, super::BlockReason::Unknown]
        );
        assert_eq!(super::BlockReason::Unknown.to_string(), "unknown");
    }

    #[test]
    fn a_config_with_every_key_loads() {
        let config: super::PolicyConfig = serde_json::from_str(
            r#"{
                "client-id-source": "socket-addr",
                "connection-blocklist-ttl-sec": 60,
                "proxy-blocklist-ttl-sec": 60,
                "spam-policy-type": {"freq-threshold": {
                    "client-threshold": 100,
                    "proxied-client-threshold": 10,
                    "burst-secs": 30,
                    "response-items-threshold": 1000,
                    "rendered-fields-threshold": 2000
                }},
                "error-policy-type": "NoOp",
                "spam-sample-rate": 0.2,
                "dry-run": false,
                "allow-list": null,
                "access-rules": {
                    "rules": [{"action": "allow", "network": "10.0.0.1"}],
                    "default": "limit",
                    "forwarders": ["10.0.0.2"]
                },
                "ipv6-prefix-len": 64,
                "simulation-gas-limit": {"gas-per-sec": 1000000, "burst-gas": 20000000}
            }"#,
        )
        .unwrap();
        let super::PolicyType::FreqThreshold(spam) = &config.spam_policy_type else {
            panic!("the spam policy rate limits");
        };
        assert_eq!(spam.response_items_threshold, Some(1000));
        assert_eq!(spam.rendered_fields_threshold, Some(2000));
        assert_eq!(
            config.access_rules.rules,
            [super::AccessRule {
                action: super::AccessRuleAction::Allow,
                network: "10.0.0.1".to_string(),
            }]
        );
        assert_eq!(config.access_rules.forwarders, ["10.0.0.2"]);
        assert_eq!(config.ipv6_prefix_len, 64);
        assert_eq!(
            config.simulation_gas_limit,
            Some(super::SimulationGasLimitConfig {
                gas_per_sec: 1_000_000,
                burst_gas: 20_000_000,
            })
        );
    }
}
