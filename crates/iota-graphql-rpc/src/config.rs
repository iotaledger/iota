// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeSet, fmt::Display, num::NonZeroU32};

use async_graphql::*;
use iota_graphql_config::GraphQLConfig;
use iota_indexer::db::DbUrl;
use iota_names::config::IotaNamesConfig;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{functional_group::FunctionalGroup, types::int::try_into_int};

const DEFAULT_DB_URL: &str = "postgres://postgres:postgrespw@localhost:5432/iota_indexer";

pub(crate) const DEFAULT_PAGE_SIZE: u32 = 20;
pub(crate) const MAX_PAGE_SIZE: u32 = 50;

/// The combination of all configurations for the GraphQL service.
#[GraphQLConfig]
#[derive(Default)]
pub struct ServerConfig {
    pub service: ServiceConfig,
    pub connection: ConnectionConfig,
    pub internal_features: InternalFeatureConfig,
    pub tx_exec_full_node: TxExecFullNodeConfig,
    pub ide: Ide,
    pub historic_fallback: HistoricFallbackOptions,
}

/// Configuration for connections for the RPC, passed in as command-line
/// arguments. This configures specific connections between this service and
/// other services, and might differ from instance to instance of the GraphQL
/// service.
#[GraphQLConfig]
#[derive(clap::Args, Clone, Eq, PartialEq)]
pub struct ConnectionConfig {
    /// Port to bind the server to
    #[arg(short, long, default_value_t = ConnectionConfig::default().port)]
    pub port: u16,
    /// Host to bind the server to
    #[arg(long, default_value_t = ConnectionConfig::default().host)]
    pub host: String,
    /// DB URL for data fetching
    #[arg(short, long, default_value = DEFAULT_DB_URL)]
    pub db_url: DbUrl,
    /// Pool size for DB connections
    #[arg(long, default_value_t = ConnectionConfig::default().db_pool_size)]
    pub db_pool_size: u32,
    /// Host to bind the prom server to
    #[arg(long, default_value_t = ConnectionConfig::default().prom_host)]
    pub prom_host: String,
    /// Port to bind the prom server to
    #[arg(long, default_value_t = ConnectionConfig::default().prom_port)]
    pub prom_port: u16,
    /// Skip checking whether the service is compatible with the DB it is about
    /// to connect to, on start-up.
    #[arg(long, default_value_t = ConnectionConfig::default().skip_migration_consistency_check)]
    pub skip_migration_consistency_check: bool,
    /// Maximum number of checkpoints to look back for consistent view queries.
    /// Directly influences the `availableRange` size. Larger values let
    /// pagination cursors stay valid for longer, downside is that older cursors
    /// have higher DB cost.
    #[arg(
        long,
        default_value_t = ConnectionConfig::default().max_available_range,
        env = "MAX_AVAILABLE_RANGE",
    )]
    pub max_available_range: u64,
}

/// CLI options that control the archival fallback used when Postgres data has
/// been pruned.
#[GraphQLConfig]
#[derive(clap::Args, Debug, Clone)]
pub struct HistoricFallbackOptions {
    #[arg(
        long,
        help = "Experimental: REST KV store URL for historic fallback. Depends on the iota-rest-kv API which is still being finalized."
    )]
    pub fallback_kv_url: Option<Url>,

    #[arg(
        long,
        default_value_t = HistoricFallbackOptions::DEFAULT_MULTI_FETCH_BATCH_SIZE,
        env = "FALLBACK_KV_MULTI_FETCH_BATCH_SIZE",
        help = "Experimental: Maximum number of keys per batch request to fallback KV store."
    )]
    pub fallback_kv_multi_fetch_batch_size: usize,

    #[arg(
        long,
        default_value_t = HistoricFallbackOptions::DEFAULT_CONCURRENT_FETCHES,
        env = "FALLBACK_KV_CONCURRENT_FETCHES",
        help = "Experimental: Maximum number of concurrent batch requests to fallback KV store."
    )]
    pub fallback_kv_concurrent_fetches: usize,

    #[arg(
        long,
        default_value_t = HistoricFallbackOptions::DEFAULT_CACHE_SIZE,
        env = "FALLBACK_KV_CACHE_SIZE",
        help = "Experimental: Cache size for historic fallback."
    )]
    pub fallback_kv_cache_size: u64,

    #[arg(
        long,
        default_value_t = HistoricFallbackOptions::DEFAULT_MAX_RESPONSE_SIZE_BYTES,
        env = "FALLBACK_KV_MAX_RESPONSE_SIZE_BYTES",
        help = "Experimental: Maximum size in bytes of a single response body accepted from the fallback KV store. Larger responses are rejected."
    )]
    pub fallback_kv_max_response_size_bytes: usize,
}

impl HistoricFallbackOptions {
    pub const DEFAULT_MULTI_FETCH_BATCH_SIZE: usize = 100;
    pub const DEFAULT_CONCURRENT_FETCHES: usize = 10;
    pub const DEFAULT_CACHE_SIZE: u64 = 100_000;
    pub const DEFAULT_MAX_RESPONSE_SIZE_BYTES: usize = 128 * 1024 * 1024;
}

impl Default for HistoricFallbackOptions {
    fn default() -> Self {
        Self {
            fallback_kv_url: None,
            fallback_kv_multi_fetch_batch_size: Self::DEFAULT_MULTI_FETCH_BATCH_SIZE,
            fallback_kv_concurrent_fetches: Self::DEFAULT_CONCURRENT_FETCHES,
            fallback_kv_cache_size: Self::DEFAULT_CACHE_SIZE,
            fallback_kv_max_response_size_bytes: Self::DEFAULT_MAX_RESPONSE_SIZE_BYTES,
        }
    }
}

/// Configuration on features supported by the GraphQL service, passed in a
/// TOML-based file. These configurations are shared across fleets of the
/// service, i.e. all testnet services will have the same `ServiceConfig`.
#[GraphQLConfig]
#[derive(Default)]
pub struct ServiceConfig {
    pub versions: Versions,
    pub limits: Limits,
    pub disabled_features: BTreeSet<FunctionalGroup>,
    pub experiments: Experiments,
    pub iota_names: IotaNamesConfig,
    pub background_tasks: BackgroundTasksConfig,
}

#[GraphQLConfig]
pub struct Versions {
    versions: Vec<String>,
}

#[GraphQLConfig]
pub struct Limits {
    /// Maximum depth of nodes in the requests.
    pub max_query_depth: u32,
    /// Maximum number of nodes in the requests.
    pub max_query_nodes: u32,
    /// Maximum number of output nodes allowed in the response.
    pub max_output_nodes: u32,
    /// Maximum number of introspection fields and list items allowed in the
    /// response.
    pub max_introspection_output_nodes: u32,
    /// Maximum size in bytes allowed for the `txBytes` and `signatures` fields
    /// of a GraphQL mutation request in the `executeTransactionBlock` node,
    /// and for the `txBytes` of a `dryRunTransactionBlock` node.
    pub max_tx_payload_size: u32,
    /// Maximum size in bytes of the JSON payload of a GraphQL read request
    /// (excluding `max_tx_payload_size`).
    pub max_query_payload_size: u32,
    /// Queries whose EXPLAIN cost are more than this will be logged. Given in
    /// the units used by the database (where 1.0 is roughly the cost of a
    /// sequential page access).
    pub max_db_query_cost: u32,
    /// Paginated queries will return this many elements if a page size is not
    /// provided.
    pub default_page_size: u32,
    /// Paginated queries can return at most this many elements.
    pub max_page_size: u32,
    /// Time (in milliseconds) to wait for a transaction to be executed and the
    /// results returned from GraphQL. If the transaction takes longer than
    /// this time to execute, the request will return a timeout error, but
    /// the transaction may continue executing.
    pub mutation_timeout_ms: u32,
    /// Time (in milliseconds) to wait for a read request from the GraphQL
    /// service. Requests that take longer than this time to return a result
    /// will return a timeout error.
    pub request_timeout_ms: u32,
    /// Maximum amount of nesting among type arguments (type arguments nest when
    /// a type argument is itself generic and has arguments).
    pub max_type_argument_depth: u32,
    /// Maximum number of type parameters a type can have.
    pub max_type_argument_width: u32,
    /// Maximum number of datatypes processed and nodes in each type tag during resolution.
    pub max_type_nodes: u32,
    /// Maximum deph of a move value.
    pub max_move_value_depth: u32,
    /// Maximum cumulative number of layout and type-tag nodes constructed or
    /// copied.
    pub max_type_resolution_work: u32,
    /// Maximum number of transaction ids that can be passed to a
    /// `TransactionBlockFilter` or to `transactions_by_digests`.
    pub max_transaction_ids: u32,
    /// Maximum number of checkpoints a subscription may replay from the
    /// database when resuming from `startAfter`, measured as the difference
    /// between the sequence number of the latest indexed checkpoint and that
    /// of the checkpoint containing the `startAfter` digest. A digest further
    /// behind is rejected.
    pub max_subscription_recovery_checkpoints: NonZeroU32,
    /// Maximum number of subscriptions that may be active at the same time
    /// across all connections.
    pub max_active_subscriptions: NonZeroU32,
}

#[GraphQLConfig]
#[derive(Copy)]
pub struct BackgroundTasksConfig {
    /// How often the watermark task checks the indexer database to update the
    /// checkpoint and epoch watermarks.
    pub watermark_update_ms: u64,
}

/// The Version of the service. `year.month` represents the major release.
/// New `patch` versions represent backwards compatible fixes for their major
/// release. The `full` version is `year.month.patch-sha`.
#[derive(Copy, Clone, Debug)]
pub struct Version {
    /// The year of this release.
    pub year: &'static str,
    /// The month of this release.
    pub month: &'static str,
    /// The patch is a positive number incremented for every compatible release
    /// on top of the major.month release.
    pub patch: &'static str,
    /// The commit sha for this release.
    pub sha: &'static str,
    /// The full version string.
    /// Note that this extra field is used only for the uptime_metric function
    /// which requires a &'static str.
    pub full: &'static str,
}

impl Version {
    /// Use for testing when you need the Version obj and a year.month &str
    pub fn for_testing() -> Self {
        Self {
            year: env!("CARGO_PKG_VERSION_MAJOR"),
            month: env!("CARGO_PKG_VERSION_MINOR"),
            patch: env!("CARGO_PKG_VERSION_PATCH"),
            sha: "testing-no-sha",
            // note that this full field is needed for metrics but not for testing
            full: const_str::concat!(
                env!("CARGO_PKG_VERSION_MAJOR"),
                ".",
                env!("CARGO_PKG_VERSION_MINOR"),
                ".",
                env!("CARGO_PKG_VERSION_PATCH"),
                "-testing-no-sha"
            ),
        }
    }
}

#[GraphQLConfig]
#[derive(clap::Args)]
pub struct Ide {
    /// The title to display at the top of the web-based GraphiQL IDE.
    #[arg(short, long, default_value_t = Ide::default().ide_title)]
    pub(crate) ide_title: String,
}

#[GraphQLConfig]
#[derive(Default)]
pub struct Experiments {
    // Add experimental flags here, to provide access to them through-out the GraphQL
    // implementation.
    #[cfg(test)]
    test_flag: bool,
}

#[GraphQLConfig]
pub struct InternalFeatureConfig {
    pub(crate) query_limits_checker: bool,
    pub(crate) directive_checker: bool,
    pub(crate) feature_gate: bool,
    pub(crate) logger: bool,
    pub(crate) query_timeout: bool,
    pub(crate) metrics: bool,
    pub(crate) tracing: bool,
    pub(crate) apollo_tracing: bool,
    pub(crate) open_telemetry: bool,
}

#[GraphQLConfig]
#[derive(clap::Args, Default)]
pub struct TxExecFullNodeConfig {
    /// RPC URL for the fullnode to send transactions to execute and dry-run.
    #[arg(long)]
    pub(crate) node_rpc_url: Option<String>,
}

/// The enabled features and service limits configured by the server.
#[Object]
impl ServiceConfig {
    /// Check whether `feature` is enabled on this GraphQL service.
    async fn is_enabled(&self, feature: FunctionalGroup) -> bool {
        !self.disabled_features.contains(&feature)
    }

    /// List the available versions for this GraphQL service.
    async fn available_versions(&self) -> Vec<String> {
        self.versions.versions.clone()
    }

    /// List of all features that are enabled on this GraphQL service.
    async fn enabled_features(&self) -> Vec<FunctionalGroup> {
        FunctionalGroup::all()
            .iter()
            .filter(|g| !self.disabled_features.contains(g))
            .copied()
            .collect()
    }

    /// The maximum depth a GraphQL query can be to be accepted by this service.
    pub async fn max_query_depth(&self) -> Result<i32> {
        try_into_int(self.limits.max_query_depth).extend()
    }

    /// The maximum number of nodes (field names) the service will accept in a
    /// single query.
    pub async fn max_query_nodes(&self) -> Result<i32> {
        try_into_int(self.limits.max_query_nodes).extend()
    }

    /// The maximum number of output nodes in a GraphQL response.
    ///
    /// Non-connection nodes have a count of 1, while connection nodes are
    /// counted as the specified 'first' or 'last' number of items, or the
    /// default_page_size as set by the server if those arguments are not
    /// set.
    ///
    /// Counts accumulate multiplicatively down the query tree. For example, if
    /// a query starts with a connection of first: 10 and has a field to a
    /// connection with last: 20, the count at the second level would be 200
    /// nodes. This is then summed to the count of 10 nodes at the first
    /// level, for a total of 210 nodes.
    pub async fn max_output_nodes(&self) -> Result<i32> {
        try_into_int(self.limits.max_output_nodes).extend()
    }

    /// The maximum number of introspection fields and list items in a GraphQL
    /// response.
    ///
    /// The service counts each field and each list item of `__schema` and
    /// `__type` as it resolves them, and fails the request above this limit.
    pub async fn max_introspection_output_nodes(&self) -> Result<i32> {
        try_into_int(self.limits.max_introspection_output_nodes).extend()
    }

    /// Maximum estimated cost of a database query used to serve a GraphQL
    /// request.  This is measured in the same units that the database uses
    /// in EXPLAIN queries.
    async fn max_db_query_cost(&self) -> Result<i32> {
        try_into_int(self.limits.max_db_query_cost).extend()
    }

    /// Default number of elements allowed on a single page of a connection.
    async fn default_page_size(&self) -> Result<i32> {
        try_into_int(self.limits.default_page_size).extend()
    }

    /// Maximum number of elements allowed on a single page of a connection.
    async fn max_page_size(&self) -> Result<i32> {
        try_into_int(self.limits.max_page_size).extend()
    }

    /// Maximum time in milliseconds spent waiting for a response from fullnode
    /// after issuing a transaction to execute. Note that the transaction
    /// may still succeed even in the case of a timeout. Transactions are
    /// idempotent, so a transaction that times out should be resubmitted
    /// until the network returns a definite response (success or failure, not
    /// timeout).
    async fn mutation_timeout_ms(&self) -> Result<i32> {
        try_into_int(self.limits.mutation_timeout_ms).extend()
    }

    /// Maximum time in milliseconds that will be spent to serve one query
    /// request.
    async fn request_timeout_ms(&self) -> Result<i32> {
        try_into_int(self.limits.request_timeout_ms).extend()
    }

    /// The maximum bytes allowed for transactions in queries.
    ///
    /// This corresponds to the `txBytes` and `signatures` fields of the GraphQL
    /// mutation `executeTransactionBlock` node, or the `txBytes` of a
    /// `dryRunTransactionBlock`.
    ///
    /// By default, this is set to the value of the maximum transaction bytes
    /// (including the signatures) allowed by the protocol, plus the Base64
    /// overhead (roughly 1/3 of the original string).
    async fn max_transaction_payload_size(&self) -> Result<i32> {
        try_into_int(self.limits.max_tx_payload_size).extend()
    }

    /// The maximum bytes allowed for the read part of GraphQL queries.
    ///
    /// In case of mutations or `dryRunTransactionBlocks` the `txBytes` and
    /// `signatures` are not included in this limit.
    async fn max_query_payload_size(&self) -> Result<i32> {
        try_into_int(self.limits.max_query_payload_size).extend()
    }

    /// Maximum nesting allowed in type arguments in Move Types resolved by this
    /// service.
    async fn max_type_argument_depth(&self) -> Result<i32> {
        try_into_int(self.limits.max_type_argument_depth).extend()
    }

    /// Maximum number of type arguments passed into a generic instantiation of
    /// a Move Type resolved by this service.
    async fn max_type_argument_width(&self) -> Result<i32> {
        try_into_int(self.limits.max_type_argument_width).extend()
    }

    /// Maximum number of datatypes processed and nodes in each type tag during
    /// resolution.
    async fn max_type_nodes(&self) -> Result<i32> {
        try_into_int(self.limits.max_type_nodes).extend()
    }

    /// Maximum nesting allowed in struct fields when calculating the layout of
    /// a single Move Type.
    async fn max_move_value_depth(&self) -> Result<i32> {
        try_into_int(self.limits.max_move_value_depth).extend()
    }

    /// Maximum cumulative number of layout and type-tag nodes constructed or
    /// copied.
    async fn max_type_resolution_work(&self) -> Result<i32> {
        try_into_int(self.limits.max_type_resolution_work).extend()
    }

    /// Maximum number of transaction ids that can be passed to a
    /// `TransactionBlockFilter`.
    async fn max_transaction_ids(&self) -> Result<i32> {
        try_into_int(self.limits.max_transaction_ids).extend()
    }
}

impl ConnectionConfig {
    pub fn new(
        port: Option<u16>,
        host: Option<String>,
        db_url: Option<String>,
        db_pool_size: Option<u32>,
        prom_host: Option<String>,
        prom_port: Option<u16>,
        skip_migration_consistency_check: Option<bool>,
        max_available_range: Option<u64>,
    ) -> Self {
        let default = Self::default();
        Self {
            port: port.unwrap_or(default.port),
            host: host.unwrap_or(default.host),
            db_url: db_url.map_or(default.db_url, DbUrl::from),
            db_pool_size: db_pool_size.unwrap_or(default.db_pool_size),
            prom_host: prom_host.unwrap_or(default.prom_host),
            prom_port: prom_port.unwrap_or(default.prom_port),
            skip_migration_consistency_check: skip_migration_consistency_check
                .unwrap_or(default.skip_migration_consistency_check),
            max_available_range: max_available_range.unwrap_or(default.max_available_range),
        }
    }

    pub fn ci_integration_test_cfg() -> Self {
        Self {
            db_url: "postgres://postgres:postgrespw@localhost:5432/iota_graphql_rpc_e2e_tests"
                .to_string()
                .into(),
            ..Default::default()
        }
    }

    pub fn ci_integration_test_cfg_with_db_name(
        db_name: String,
        port: u16,
        prom_port: u16,
    ) -> Self {
        Self {
            db_url: format!("postgres://postgres:postgrespw@localhost:5432/{db_name}").into(),
            port,
            prom_port,
            ..Default::default()
        }
    }

    pub fn db_name(&self) -> String {
        self.db_url
            .as_str()
            .split('/')
            .next_back()
            .unwrap()
            .to_string()
    }

    pub fn db_url(&self) -> String {
        self.db_url.as_str().to_string()
    }

    pub fn db_pool_size(&self) -> u32 {
        self.db_pool_size
    }

    pub fn server_address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

impl ServiceConfig {
    pub fn read(contents: &str) -> Result<Self, toml::de::Error> {
        toml::de::from_str::<Self>(contents)
    }

    pub fn test_defaults() -> Self {
        Self {
            background_tasks: BackgroundTasksConfig::test_defaults(),
            ..Default::default()
        }
    }
}

impl Limits {
    /// Extract limits for the package resolver.
    pub fn package_resolver_limits(&self) -> iota_package_resolver::Limits {
        iota_package_resolver::Limits {
            max_type_argument_depth: self.max_type_argument_depth as usize,
            max_type_argument_width: self.max_type_argument_width as usize,
            max_type_nodes: self.max_type_nodes as usize,
            max_move_value_depth: self.max_move_value_depth as usize,
            max_type_resolution_work: self.max_type_resolution_work as usize,
        }
    }
}

impl BackgroundTasksConfig {
    pub fn test_defaults() -> Self {
        Self {
            watermark_update_ms: 100, // Set to 100ms for testing
        }
    }
}

impl Default for Versions {
    fn default() -> Self {
        Self {
            versions: vec![format!(
                "{}.{}",
                env!("CARGO_PKG_VERSION_MAJOR"),
                env!("CARGO_PKG_VERSION_MINOR")
            )],
        }
    }
}

impl Default for Ide {
    fn default() -> Self {
        Self {
            ide_title: "IOTA GraphQL IDE".to_string(),
        }
    }
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            port: 8000,
            host: "127.0.0.1".to_string(),
            db_url: DEFAULT_DB_URL.to_string().into(),
            db_pool_size: 10,
            prom_host: "0.0.0.0".to_string(),
            prom_port: 9184,
            skip_migration_consistency_check: false,
            max_available_range: 9_000,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        // Picked so that TS SDK shim layer queries all pass limit.
        // TODO: calculate proper cost limits
        Self {
            max_query_depth: 20,
            max_query_nodes: 300,
            max_output_nodes: 100_000,
            max_introspection_output_nodes: 25_000,
            max_query_payload_size: 5_000,
            max_db_query_cost: 20_000,
            default_page_size: DEFAULT_PAGE_SIZE,
            max_page_size: MAX_PAGE_SIZE,
            // This default was picked as the sum of pre- and post- quorum timeouts from
            // [`iota_core::authority_aggregator::TimeoutConfig`], with a 10% buffer.
            //
            // <https://github.com/iotaledger/iota/blob/eaf05fe5d293c06e3a2dfc22c87ba2aef419d8ea/crates/iota-core/src/authority_aggregator.rs#L84-L85>
            mutation_timeout_ms: 74_000,
            request_timeout_ms: 40_000,
            // The following limits reflect the max values set in ProtocolConfig, at time of
            // writing. <https://github.com/iotaledger/iota/blob/333f87061f0656607b1928aba423fa14ca16899e/crates/iota-protocol-config/src/lib.rs#L1580>
            max_type_argument_depth: 16,
            // <https://github.com/iotaledger/iota/blob/4b934f87acae862cecbcbefb3da34cabb79805aa/crates/iota-protocol-config/src/lib.rs#L1618>
            max_type_argument_width: 32,
            // <https://github.com/iotaledger/iota/blob/4b934f87acae862cecbcbefb3da34cabb79805aa/crates/iota-protocol-config/src/lib.rs#L1622>
            max_type_nodes: 256,
            // <https://github.com/iotaledger/iota/blob/4b934f87acae862cecbcbefb3da34cabb79805aa/crates/iota-protocol-config/src/lib.rs#L1988>
            max_move_value_depth: 128,
            max_type_resolution_work: iota_package_resolver::DEFAULT_MAX_TYPE_RESOLUTION_WORK
                as u32,
            // Filter-specific limits, such as the number of transaction ids that can be specified
            // for the `TransactionBlockFilter`.
            max_transaction_ids: 1000,
            // Protocol limit for max transaction bytes allowed + base64
            // overhead (roughly 1/3 of the original string). This is rounded up.
            //
            // <https://github.com/iotaledger/iota/blob/29c410ac809dd7c71dbf0237a96f08d72b406e52/crates/iota-protocol-config/src/lib.rs#L1566>
            max_tx_payload_size: (128u32 * 1024u32 * 4u32).div_ceil(3),
            max_subscription_recovery_checkpoints: NonZeroU32::new(20_000)
                .expect("value must be non zero"),
            max_active_subscriptions: NonZeroU32::new(1000).expect("value must be non zero"),
        }
    }
}

impl Default for InternalFeatureConfig {
    fn default() -> Self {
        Self {
            query_limits_checker: true,
            directive_checker: true,
            feature_gate: true,
            logger: true,
            query_timeout: true,
            metrics: true,
            tracing: false,
            apollo_tracing: false,
            open_telemetry: false,
        }
    }
}

impl Default for BackgroundTasksConfig {
    fn default() -> Self {
        Self {
            watermark_update_ms: 500,
        }
    }
}

impl Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_empty_service_config() {
        let actual = ServiceConfig::read("").unwrap();
        let expect = ServiceConfig::default();
        assert_eq!(actual, expect);
    }

    #[test]
    fn test_read_limits_in_service_config() {
        let actual = ServiceConfig::read(
            r#" [limits]
                max-query-depth = 100
                max-query-nodes = 300
                max-output-nodes = 200000
                max-introspection-output-nodes = 50000
                max-tx-payload-size = 174763
                max-query-payload-size = 2000
                max-db-query-cost = 50
                default-page-size = 20
                max-page-size = 50
                mutation-timeout-ms = 74000
                request-timeout-ms = 27000
                max-type-argument-depth = 32
                max-type-argument-width = 64
                max-type-nodes = 128
                max-move-value-depth = 256
                max-type-resolution-work = 5000
                max-transaction-ids = 11
                max-subscription-recovery-checkpoints = 500
                max-active-subscriptions = 20
            "#,
        )
        .unwrap();

        let expect = ServiceConfig {
            limits: Limits {
                max_query_depth: 100,
                max_query_nodes: 300,
                max_output_nodes: 200000,
                max_introspection_output_nodes: 50000,
                max_tx_payload_size: 174763,
                max_query_payload_size: 2000,
                max_db_query_cost: 50,
                default_page_size: 20,
                max_page_size: 50,
                mutation_timeout_ms: 74_000,
                request_timeout_ms: 27_000,
                max_type_argument_depth: 32,
                max_type_argument_width: 64,
                max_type_nodes: 128,
                max_move_value_depth: 256,
                max_type_resolution_work: 5000,
                max_transaction_ids: 11,
                max_subscription_recovery_checkpoints: NonZeroU32::new(500).unwrap(),
                max_active_subscriptions: NonZeroU32::new(20).unwrap(),
            },
            ..Default::default()
        };

        assert_eq!(actual, expect)
    }

    #[test]
    fn test_read_enabled_features_in_service_config() {
        let actual = ServiceConfig::read(
            r#" disabled-features = [
                  "coins",
                ]
            "#,
        )
        .unwrap();

        use FunctionalGroup as G;
        let expect = ServiceConfig {
            disabled_features: BTreeSet::from([G::Coins]),
            ..Default::default()
        };

        assert_eq!(actual, expect)
    }

    #[test]
    fn test_read_experiments_in_service_config() {
        let actual = ServiceConfig::read(
            r#" [experiments]
                test-flag = true
            "#,
        )
        .unwrap();

        let expect = ServiceConfig {
            experiments: Experiments { test_flag: true },
            ..Default::default()
        };

        assert_eq!(actual, expect)
    }

    #[test]
    fn test_read_everything_in_service_config() {
        let actual = ServiceConfig::read(
            r#" disabled-features = ["analytics"]

                [limits]
                max-query-depth = 42
                max-query-nodes = 320
                max-output-nodes = 200000
                max-introspection-output-nodes = 40000
                max-tx-payload-size = 181017
                max-query-payload-size = 200
                max-db-query-cost = 20
                default-page-size = 10
                max-page-size = 20
                mutation-timeout-ms = 74000
                request-timeout-ms = 30000
                max-type-argument-depth = 32
                max-type-argument-width = 64
                max-type-nodes = 128
                max-move-value-depth = 256
                max-type-resolution-work = 4200
                max-transaction-ids = 42
                max-subscription-recovery-checkpoints = 4200
                max-active-subscriptions = 42

                [experiments]
                test-flag = true
            "#,
        )
        .unwrap();

        let expect = ServiceConfig {
            limits: Limits {
                max_query_depth: 42,
                max_query_nodes: 320,
                max_output_nodes: 200000,
                max_introspection_output_nodes: 40000,
                max_tx_payload_size: 181017,
                max_query_payload_size: 200,
                max_db_query_cost: 20,
                default_page_size: 10,
                max_page_size: 20,
                mutation_timeout_ms: 74_000,
                request_timeout_ms: 30_000,
                max_type_argument_depth: 32,
                max_type_argument_width: 64,
                max_type_nodes: 128,
                max_move_value_depth: 256,
                max_type_resolution_work: 4200,
                max_transaction_ids: 42,
                max_subscription_recovery_checkpoints: NonZeroU32::new(4200).unwrap(),
                max_active_subscriptions: NonZeroU32::new(42).unwrap(),
            },
            disabled_features: BTreeSet::from([FunctionalGroup::Analytics]),
            experiments: Experiments { test_flag: true },
            ..Default::default()
        };

        assert_eq!(actual, expect);
    }

    #[test]
    fn test_read_partial_in_service_config() {
        let actual = ServiceConfig::read(
            r#" disabled-features = ["analytics"]

                [limits]
                max-query-depth = 42
                max-query-nodes = 320
            "#,
        )
        .unwrap();

        // When reading partially, the other parts will come from the default
        // implementation.
        let expect = ServiceConfig {
            limits: Limits {
                max_query_depth: 42,
                max_query_nodes: 320,
                ..Default::default()
            },
            disabled_features: BTreeSet::from([FunctionalGroup::Analytics]),
            ..Default::default()
        };

        assert_eq!(actual, expect);
    }

    #[test]
    fn test_server_config_debug_hides_db_password() {
        let config = ServerConfig {
            connection: ConnectionConfig {
                db_url: "postgres://user:hunter2@localhost:5432/iota_indexer"
                    .to_string()
                    .into(),
                ..Default::default()
            },
            ..Default::default()
        };

        let printed = format!("{config:#?}");
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(printed.contains("****"), "{printed}");
    }
}
