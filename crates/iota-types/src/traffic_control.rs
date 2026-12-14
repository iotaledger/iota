// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use rand::distr::Distribution;
use serde::{Deserialize, Serialize, de::Deserializer};
use serde_with::serde_as;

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
    /// refuses every client that no allow rule names, also each user that a
    /// forwarder names, and each request of a forwarder that names no usable
    /// user, unless an allow rule names the forwarder. On a validator, the
    /// other nodes that send it requests need allow rules too.
    pub default_action: Option<DefaultAction>,
    /// Sets `response-items-threshold` of the spam policy. Also turns the
    /// limit on, unless `response_items_enabled` is `false`. Refused for a
    /// spam policy other than `freq-threshold`, and on a validator. In an
    /// answer, the threshold, also while the limit is off.
    pub response_items_threshold: Option<u64>,
    /// Turns the response-item limit of the spam policy on or off. Off keeps
    /// the threshold. Refused for a spam policy other than `freq-threshold`,
    /// whether `true` or `false`, and when the limit has no threshold to turn
    /// on. `true` is refused on a validator. In an answer, whether the limit is
    /// on; `None` for a spam policy other than `freq-threshold`, and on a
    /// validator.
    pub response_items_enabled: Option<bool>,
    /// As `response_items_threshold`, for `rendered-fields-threshold`.
    pub rendered_fields_threshold: Option<u64>,
    /// As `response_items_enabled`, for the rendered-field limit.
    pub rendered_fields_enabled: Option<bool>,
}

/// What the default action `deny`, set at runtime, refuses. The admin API
/// answer and the node log give it.
pub const DEFAULT_DENY_WARNING: &str = "Outside dry run, the default action deny refuses every \
    client that no allow rule names, also each user that a forwarder names. A request of a \
    forwarder that names no usable user is a request of the forwarder, and the node refuses it \
    too, unless an allow rule names the forwarder. On a validator, the other nodes that send it \
    requests need allow rules too.";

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
    /// `ListOwnedObjects`, `ListDynamicFields` and `ListSmartAccountsByKey`
    /// charge one for each item that they return. `GetObjects` and
    /// `GetTransactions` charge one request to `client-threshold` for each
    /// item, and the list reads charge one request for the call. Absent, the
    /// limit is off. Only `spam-policy-type` takes it: the node does not start with it under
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
    /// the events of a transaction 1 (and `json` 1, `display` 2 of its
    /// `input_objects` and `output_objects`). One item that charges more than the whole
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
    #[serde(default, deserialize_with = "set_threshold")]
    client_threshold: Option<u64>,
    #[serde(default, deserialize_with = "set_threshold")]
    proxied_client_threshold: Option<u64>,
    #[serde(
        default,
        deserialize_with = "set_threshold",
        alias = "window-size-secs"
    )]
    burst_secs: Option<u64>,
    response_items_threshold: Option<u64>,
    rendered_fields_threshold: Option<u64>,
}

/// Reads a key that the config sets. A key that is not there is `None`, and a
/// null value is an error.
fn set_threshold<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(deserializer).map(Some)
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
    /// spam policy other than `freq-threshold`, on a validator, and from a node
    /// of an older version.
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
/// 3. `default`: what the node does with every other client, also a user that a forwarder names,
///    and a forwarder that is the client of its own request.
///
/// A rule is an IP address, or a network in CIDR notation such as
/// `198.51.100.0/24`. It matches the full address of the client that connects
/// to the node, or of the user that a forwarder names. The node
/// matches an IPv4 client by its IPv4 address, also when the client connects
/// as an IPv4-mapped IPv6 address. IPv4 rules match such a client, and IPv6
/// rules do not. The one exception is an IPv4-mapped rule of `/96` or longer,
/// which the node reads as the IPv4 rule. Under dry run the node serves the
/// clients that a deny rule, the blocklist or the default `deny` refuse,
/// counts them, and charges nothing for them.
///
/// The node does not start with a list that holds the same network twice, or
/// that holds a rule after a rule that matches all of its addresses, because
/// such a rule can never decide. So a narrower network comes before a wider
/// network that holds it. A network with host bits set, such as
/// `198.51.100.7/24`, stops the node too, because it can mean the network or
/// the address.
///
/// `forwarders` names the services, such as GraphQL and the indexer, and the
/// proxies that call a node for their own users. The node reads the header of
/// a forwarder only from a request that connects from the address of the
/// forwarder. The header names the user. Otherwise the node takes the user as
/// the client of the request, for the rules and every policy, and does not
/// count the forwarder. A deny rule that decides for the forwarder refuses
/// every request of the forwarder; an allow rule that decides for it does
/// not. The header is ignored from any other client.
///
/// The node follows the chain of forwarders. The client starts as the address
/// that connects. While the client is a listed forwarder, and the node took
/// fewer than `max-hops` steps, the node takes the next value from the header
/// of that forwarder: the last entry that no earlier step used, one position
/// for each header name. The first address that is no listed forwarder is the
/// client. When the node took `max-hops` steps, the client is the address that
/// the last step reached. Each listed forwarder must set or append to its own
/// header on every request that passes it, and every forwarder must trust the
/// one before it. A header that holds one value serves one forwarder only.
/// When a listed forwarder has no value left, or its value is not an IP
/// address, an unspecified address, or a loopback address while the forwarder
/// does not connect over loopback, the client is that forwarder. So a
/// forwarder that sends no usable header puts all its requests into the limits
/// of one client, itself. The policies, the blocklist, the rules, the default
/// action and the simulation gas limit apply to it as to any client. The
/// default action decides for it: `limit` serves it, `deny` refuses it unless
/// an allow rule names the forwarder. A node does not start with a forwarder of prefix length 0,
/// since every client could then name any user. Nor does it start with a forwarder whose host bits
/// are set, such as `10.0.0.5/24`, since it could mean the network or the address, or
/// with two forwarders that share an address.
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
///     - network: "10.0.0.5"
///       header:
///         name: x-forwarded-for
///   max-hops: 5
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct AccessRules {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<AccessRule>,
    #[serde(default)]
    pub default: DefaultAction,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwarders: Vec<Forwarder>,
    /// The most listed forwarders that the node passes to find the client of
    /// a request, counting the forwarder that connects. At least 1. The
    /// answers of the admin API leave it out when it is the default, 5.
    #[serde(
        default = "default_max_hops",
        deserialize_with = "deserialize_max_hops",
        skip_serializing_if = "is_default_max_hops"
    )]
    pub max_hops: usize,
}

impl Default for AccessRules {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            default: DefaultAction::default(),
            forwarders: Vec::new(),
            max_hops: default_max_hops(),
        }
    }
}

pub fn default_max_hops() -> usize {
    5
}

fn is_default_max_hops(max_hops: &usize) -> bool {
    *max_hops == default_max_hops()
}

fn deserialize_max_hops<'de, D: Deserializer<'de>>(deserializer: D) -> Result<usize, D::Error> {
    let max_hops = usize::deserialize(deserializer)?;
    if max_hops == 0 {
        return Err(serde::de::Error::custom(
            "access-rules.max-hops must be at least 1: it counts the forwarder that connects",
        ));
    }
    Ok(max_hops)
}

/// A forwarder: a service or a proxy that names the user of a request in a
/// request header.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct Forwarder {
    /// An IP address, or a network in CIDR notation such as `10.0.0.0/24`,
    /// from which the forwarder connects to the node.
    pub network: String,
    /// The header in which the forwarder names the user. Left out, it is
    /// [`ForwarderHeader::default`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<ForwarderHeader>,
}

/// The header in which a [`Forwarder`] names the user.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ForwarderHeader {
    /// The name of the header. The node holds it in lower case. A header
    /// holds the comma separated entries of all its fields in order.
    #[serde(default = "default_forwarder_header_name")]
    pub name: String,
}

impl Default for ForwarderHeader {
    fn default() -> Self {
        Self {
            name: default_forwarder_header_name(),
        }
    }
}

pub fn default_forwarder_header_name() -> String {
    "x-forwarded-for".to_string()
}

impl Forwarder {
    /// A forwarder that connects from `network` and names its users in the
    /// default header.
    pub fn new(network: impl Into<String>) -> Self {
        Self {
            network: network.into(),
            header: None,
        }
    }

    /// The header of the forwarder: the one written, or the default.
    pub fn header_or_default(&self) -> ForwarderHeader {
        self.header.clone().unwrap_or_default()
    }
}

impl AccessRules {
    /// Whether these rules do the same as no `access-rules` in the config.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The error a config that sets `allow-list` fails to load with. A sentence
/// follows the YAML block, as a parser appends the position of the error.
const ALLOW_LIST_REMOVED: &str = "`allow-list` is no longer supported. To serve only the \
    listed clients, use `access-rules` instead:\n\n  access-rules:\n    rules:\n      \
    - action: allow\n        network: <IP address or CIDR network>\n    default: deny\n\n\
    Remove `allow-list` from the config";

/// The `client-id-source` values that older versions wrote.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RemovedClientIdSource {
    SocketAddr,
    XForwardedFor(usize),
}

/// The error a config that sets `client-id-source` to `x-forwarded-for` fails
/// to load with. `hops` is the value of the old setting: the number of proxies
/// that append to the header.
fn client_id_source_removed(hops: usize) -> String {
    let proxies = hops.max(1);
    let max_hops = if proxies > default_max_hops() {
        format!("    max-hops: {proxies}\n")
    } else {
        String::new()
    };
    let entries = if proxies == 1 {
        "      - network: <IP address or CIDR network from which the proxy connects>\n".to_string()
    } else {
        (1..=proxies)
            .map(|proxy| {
                format!(
                    "      - network: <IP address or CIDR network from which proxy {proxy} \
                     connects>\n"
                )
            })
            .collect()
    };
    format!(
        "`client-id-source: x-forwarded-for` is no longer supported. To read the client from the \
         header of a proxy, list the proxy as a forwarder:\n\n  access-rules:\n{max_hops}    \
         forwarders:\n{entries}\nList every proxy that appends to `x-forwarded-for`. In the proxy \
         mode, a request that reached the node with no header had no limit. Now each such caller \
         is limited by its own address, and a breach blocks it. List your own services as \
         forwarders, and give each listed service an allow rule for its own requests, which carry \
         no header. Test the change with `dry-run: true` first. The clients of a validator pin \
         its network key, so only a proxy that terminates TLS with that key can write the \
         header: a validator lists no layer 4 load balancer. A node where no proxy writes the \
         header removes `client-id-source` and lists no forwarder."
    )
}

/// Accepts `client-id-source` only when it is absent, `null` or `socket-addr`,
/// which is the behavior of a node with no forwarder. The value is never
/// kept. `x-forwarded-for` fails, since the node would otherwise take every
/// request as the request of the proxy.
fn reject_client_id_source<'de, D>(
    deserializer: D,
) -> Result<Option<std::convert::Infallible>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<RemovedClientIdSource>::deserialize(deserializer)? {
        None | Some(RemovedClientIdSource::SocketAddr) => Ok(None),
        Some(RemovedClientIdSource::XForwardedFor(hops)) => {
            Err(serde::de::Error::custom(client_id_source_removed(hops)))
        }
    }
}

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
    /// No longer accepted: a config that sets `client-id-source` to
    /// `x-forwarded-for` fails to load, with an error that shows the forwarder
    /// that replaces it. `socket-addr` loads and is never written.
    #[serde(
        default,
        deserialize_with = "reject_client_id_source",
        skip_serializing
    )]
    pub client_id_source: Option<std::convert::Infallible>,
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
            client_id_source: None,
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
            spam_policy_type: default_spam_policy_type(),
            error_policy_type: default_error_policy_type(),
            spam_sample_rate: dos_protection_spam_sample_rate(),
            dry_run: true,
            ..Self::default()
        }
    }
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

    fn forwarders_of(json: &str) -> Result<Vec<super::Forwarder>, serde_json::Error> {
        serde_json::from_str::<super::PolicyConfig>(json)
            .map(|config| config.access_rules.forwarders)
    }

    /// The names that the operator docs use for the trusted forwarders.
    #[test]
    fn forwarders_load_from_their_config_names() {
        let forwarders = forwarders_of(
            r#"{"access-rules": {"forwarders": [
                {"network": "10.0.0.5"},
                {"network": "2001:db8::/64", "header": {}},
                {"network": "10.0.0.6", "header": {"name": "X-Iota-Client-Ip"}},
                {"network": "10.0.0.8", "header": {"name": "x-real-ip"}}]}}"#,
        )
        .unwrap();
        let header = |name: &str| {
            Some(super::ForwarderHeader {
                name: name.to_string(),
            })
        };
        assert_eq!(
            forwarders,
            [
                super::Forwarder::new("10.0.0.5"),
                super::Forwarder {
                    network: "2001:db8::/64".to_string(),
                    header: header("x-forwarded-for"),
                },
                super::Forwarder {
                    network: "10.0.0.6".to_string(),
                    header: header("X-Iota-Client-Ip"),
                },
                super::Forwarder {
                    network: "10.0.0.8".to_string(),
                    header: header("x-real-ip"),
                },
            ]
        );
    }

    /// A key that a forwarder entry does not know loads and changes nothing,
    /// as in the rest of the node config: a misspelled `name` gives the
    /// default header.
    #[test]
    fn a_forwarder_with_an_unknown_key_loads_and_changes_nothing() {
        for json in [
            r#"{"network": "10.0.0.5", "hop": 2}"#,
            r#"{"network": "10.0.0.5", "header": {"hops": 2}}"#,
            r#"{"network": "10.0.0.5", "proxy-protocol": {}}"#,
        ] {
            let forwarders = forwarders_of(&format!(
                r#"{{"access-rules": {{"forwarders": [{json}]}}}}"#
            ))
            .unwrap();
            assert_eq!(forwarders[0].network, "10.0.0.5", "{json}");
            assert_eq!(
                forwarders[0].header_or_default(),
                super::ForwarderHeader::default(),
                "{json}"
            );
        }
    }

    /// `max-hops` counts the forwarder that connects, so 0 fails to load. It
    /// is left out of an answer when it is the default.
    #[test]
    fn max_hops_defaults_to_5_refuses_0_and_is_left_out_at_its_default() {
        let load = |json: &str| serde_json::from_str::<super::PolicyConfig>(json);
        assert_eq!(load("{}").unwrap().access_rules.max_hops, 5);
        assert_eq!(
            load(r#"{"access-rules": {"max-hops": 3}}"#)
                .unwrap()
                .access_rules
                .max_hops,
            3
        );
        let error = load(r#"{"access-rules": {"max-hops": 0}}"#)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "access-rules.max-hops must be at least 1: it counts the forwarder that connects"
            ),
            "{error}"
        );
        let rules = |max_hops| super::AccessRules {
            max_hops,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(rules(5)).unwrap(),
            serde_json::json!({"default": "limit"})
        );
        assert_eq!(
            serde_json::to_value(rules(2)).unwrap(),
            serde_json::json!({"default": "limit", "max-hops": 2})
        );
    }

    /// A forwarder is a map: the string form never shipped, and a missing
    /// `network` fails.
    #[test]
    fn a_forwarder_needs_a_network() {
        assert!(forwarders_of(r#"{"access-rules": {"forwarders": ["10.0.0.5"]}}"#).is_err());
        let error = forwarders_of(r#"{"access-rules": {"forwarders": [{"header": {}}]}}"#)
            .unwrap_err()
            .to_string();
        assert!(error.contains("missing field `network`"), "{error}");
    }

    /// The forwarders in the shape in which a config is written: a header with
    /// the default values is left out.
    #[test]
    fn a_forwarder_without_a_header_serializes_without_one() {
        let json = serde_json::to_value(super::Forwarder::new("10.0.0.5")).unwrap();
        assert_eq!(json, serde_json::json!({"network": "10.0.0.5"}));
        let json = serde_json::to_value(super::Forwarder {
            network: "10.0.0.5".to_string(),
            header: Some(super::ForwarderHeader {
                name: "x-real-ip".to_string(),
            }),
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({"network": "10.0.0.5", "header": {"name": "x-real-ip"}})
        );
    }

    /// An unknown key of `access-rules` loads and changes nothing, as in the
    /// rest of the node config.
    #[test]
    fn an_unknown_access_rules_key_loads_and_changes_nothing() {
        let config = serde_json::from_str::<super::PolicyConfig>(
            r#"{"access-rules": {"default-action": "deny"}}"#,
        )
        .unwrap();
        assert_eq!(config.access_rules, super::AccessRules::default());
        // The keys that a valid entry holds are still read next to it.
        let config = serde_json::from_str::<super::PolicyConfig>(
            r#"{"access-rules": {"default-action": "deny", "default": "deny"}}"#,
        )
        .unwrap();
        assert_eq!(config.access_rules.default, super::DefaultAction::Deny);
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
            max_hops: 5,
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
                r#"{"action": "permit", "network": "10.0.0.1"}"#,
                "unknown variant `permit`, expected `allow` or `deny`",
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

    /// The keys `allow` and `deny` of `access-rules` load and add no rule.
    #[test]
    fn the_allow_and_deny_keys_of_access_rules_load_and_add_no_rule() {
        for key in ["allow", "deny"] {
            let config = serde_json::from_str::<super::PolicyConfig>(&format!(
                r#"{{"access-rules": {{"{key}": ["198.51.100.0/24"]}}}}"#
            ))
            .unwrap();
            assert_eq!(config.access_rules, super::AccessRules::default(), "{key}");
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

    const PROXY_MODE_ENDING: &str = "List every proxy that appends to `x-forwarded-for`. In the \
        proxy mode, a request that reached the node with no header had no limit. Now each such \
        caller is limited by its own address, and a breach blocks it. List your own services as \
        forwarders, and give each listed service an allow rule for its own requests, which carry \
        no header. Test the change with `dry-run: true` first. The clients of a validator pin \
        its network key, so only a proxy that terminates TLS with that key can write the \
        header: a validator lists no layer 4 load balancer. A node where no proxy writes the \
        header removes `client-id-source` and lists no forwarder.";

    /// A config with `client-id-source: x-forwarded-for` would make every
    /// request the proxy's, so all clients would share one limit. It stops the
    /// node with the forwarders that replace it: one entry for each proxy, and
    /// `max-hops` for more proxies than its default.
    #[test]
    fn a_config_with_the_proxy_mode_fails_to_load_and_shows_the_forwarders() {
        let head = "`client-id-source: x-forwarded-for` is no longer supported. To read the \
            client from the header of a proxy, list the proxy as a forwarder:\n\n  \
            access-rules:\n";
        let one = format!(
            "{head}    forwarders:\n      - network: <IP address or CIDR network from which the \
             proxy connects>\n\n{PROXY_MODE_ENDING}"
        );
        let three = format!(
            "{head}    forwarders:\n      - network: <IP address or CIDR network \
             from which proxy 1 connects>\n      - network: <IP address or CIDR network from \
             which proxy 2 connects>\n      - network: <IP address or CIDR network from which \
             proxy 3 connects>\n\n{PROXY_MODE_ENDING}"
        );
        let six = format!(
            "{head}    max-hops: 6\n    forwarders:\n{entries}\n{PROXY_MODE_ENDING}",
            entries = (1..=6)
                .map(|proxy| format!(
                    "      - network: <IP address or CIDR network from which proxy {proxy} \
                     connects>\n"
                ))
                .collect::<String>()
        );
        for (hops, expected) in [(1, &one), (3, &three), (6, &six), (0, &one)] {
            let error = serde_json::from_str::<super::PolicyConfig>(&format!(
                r#"{{"client-id-source": {{"x-forwarded-for": {hops}}}}}"#
            ))
            .unwrap_err()
            .to_string();
            assert!(error.contains(expected.as_str()), "{hops}: {error}");
        }
    }

    /// `socket-addr` is the behavior with no forwarder. It loads and is never
    /// written, so a config with it and a config without the key give the same
    /// saved form. A rejection that also caught `socket-addr` fails this test.
    #[test]
    fn a_config_with_socket_addr_loads_and_saves_as_a_config_without_the_key() {
        let with_key: super::PolicyConfig =
            serde_json::from_str(r#"{"client-id-source": "socket-addr", "dry-run": false}"#)
                .unwrap();
        let with_null: super::PolicyConfig =
            serde_json::from_str(r#"{"client-id-source": null, "dry-run": false}"#).unwrap();
        let without_key: super::PolicyConfig =
            serde_json::from_str(r#"{"dry-run": false}"#).unwrap();
        let saved = serde_json::to_value(&without_key).unwrap();
        assert_eq!(serde_json::to_value(&with_key).unwrap(), saved);
        assert_eq!(serde_json::to_value(&with_null).unwrap(), saved);
        assert!(saved.get("client-id-source").is_none(), "{saved}");
        assert!(
            serde_json::to_value(super::PolicyConfig::default_dos_protection_policy())
                .unwrap()
                .get("client-id-source")
                .is_none()
        );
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
                    "forwarders": [{"network": "10.0.0.2"}]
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
        assert_eq!(
            config.access_rules.forwarders,
            [super::Forwarder::new("10.0.0.2")]
        );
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
