// Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

pub mod backward_history;
pub mod object_versions;

use std::{
    fmt,
    future::Future,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use iota_sdk_crypto::{Signer, simple::SimpleKeypair};
use iota_sdk_types::{Address, ObjectId, ObjectReference, Version};

/// How long a test waits for the indexer or its reader to reach a state.
///
/// Each wait returns as soon as its condition holds, so this only bounds a
/// wait that never ends. CI runs these tests unoptimized (cargo's test
/// profile) and next to other tests, where the indexer can take several times
/// longer than in a local run.
pub const INDEXER_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

/// How long to wait for a reported watermark to catch up with the pruner.
///
/// The reader refreshes its watermarks from the database periodically, so after
/// pruning it can still report the old checkpoint for up to one refresh
/// interval.
pub const WATERMARK_REFRESH_TIMEOUT: Duration = INDEXER_WAIT_TIMEOUT;

use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, RunQueryDsl};
use iota_config::local_ip_utils::{get_available_port, new_local_tcp_socket_for_testing};
use iota_grpc_server::GrpcServerHandle;
use iota_indexer::{
    config::{IotaNamesOptions, JsonRpcConfig, RetentionConfig},
    db::{ConnectionPoolConfig, DbUrl, new_connection_pool},
    errors::IndexerError,
    indexer::Indexer,
    ingestion::OperationalLevel,
    metrics::IndexerMetrics,
    models::checkpoints::StoredCheckpoint,
    read_only_blocking,
    schema::{checkpoints, optimistic_transactions},
    store::{PgIndexerStore, diesel_macro::spawn_blocking_task, indexer_store::IndexerStore},
    test_utils::{
        DBInitHook, IndexerTypeConfig, create_pg_store, db_url, start_test_indexer,
        start_test_indexer_on_level,
    },
};
use iota_json_rpc_api::{
    CoinReadApiClient, ExtendedApiClient, QUERY_MAX_RESULT_LIMIT, ReadApiClient,
    TransactionBuilderClient, WriteApiClient,
};
use iota_json_rpc_types::{
    DataPrunedErrorData, IotaTransactionBlockResponse, IotaTransactionBlockResponseOptions,
    ObjectChange, TransactionBlockBytes,
};
use iota_metrics::init_metrics;
use iota_move_build::BuildConfig;
use iota_sdk_types::{TransactionDigest, crypto::SimpleSignature};
use iota_types::{
    effects::TransactionEffectsAPI, quorum_driver_types::ExecuteTransactionRequestType,
    utils::to_sender_signed_transaction,
};
use jsonrpsee::{
    core::ClientError,
    http_client::{HttpClient, HttpClientBuilder},
    types::{ErrorObject, ErrorObjectOwned},
};
use simulacrum::Simulacrum;
use simulacrum_server::start_simulacrum_grpc_server;
use test_cluster::{TestCluster, TestClusterBuilder};
use tokio::{
    net::TcpStream,
    runtime::Runtime,
    sync::{Mutex, OnceCell},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const DEFAULT_DB: &str = "iota_indexer";
const DEFAULT_INDEXER_IP: &str = "127.0.0.1";
const DEFAULT_INDEXER_PORT: u16 = 9005;
const DEFAULT_SERVER_PORT: u16 = 3000;
pub const FIXTURES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");

static GLOBAL_API_TEST_SETUP: OnceLock<ApiTestSetup> = OnceLock::new();
static PACKAGE_PUBLISH_LOCK: OnceCell<Arc<Mutex<i64>>> = OnceCell::const_new();

pub struct ApiTestSetup {
    pub runtime: Runtime,
    pub cluster: TestCluster,
    pub store: PgIndexerStore,
    /// Indexer RPC Client
    pub client: HttpClient,
}

impl ApiTestSetup {
    pub fn get_or_init() -> &'static ApiTestSetup {
        GLOBAL_API_TEST_SETUP.get_or_init(|| {
            let runtime = tokio::runtime::Runtime::new().unwrap();

            // disable full node pruning: tests read `balance_changes` / `object_changes` in
            // which needs historical data.
            let (cluster, store, client) =
                runtime.block_on(start_test_cluster_with_read_write_indexer(
                    Some("shared_test_indexer_db"),
                    Some(Box::new(|builder| builder.disable_fullnode_pruning())),
                    None,
                ));

            Self {
                runtime,
                cluster,
                store,
                client,
            }
        })
    }
}

pub struct SimulacrumTestSetup {
    pub runtime: Runtime,
    pub sim: Arc<Simulacrum>,
    pub store: PgIndexerStore,
    /// Indexer RPC Client
    pub client: HttpClient,
}

impl SimulacrumTestSetup {
    pub fn get_or_init<'a>(
        unique_env_name: &str,
        env_initializer: impl Fn(PathBuf) -> Simulacrum,
        initialized_env_container: &'a OnceLock<SimulacrumTestSetup>,
    ) -> &'a SimulacrumTestSetup {
        initialized_env_container.get_or_init(|| {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let data_ingestion_path = iota_common::tempdir().keep();

            let sim = env_initializer(data_ingestion_path.clone());
            let sim = Arc::new(sim);

            let db_name = format!("simulacrum_env_db_{unique_env_name}");
            let (_, store, _, client) =
                runtime.block_on(start_simulacrum_grpc_with_read_write_indexer(
                    sim.clone(),
                    data_ingestion_path,
                    Some(&db_name),
                ));

            SimulacrumTestSetup {
                runtime,
                sim,
                store,
                client,
            }
        })
    }
}

/// Start a [`TestCluster`][`test_cluster::TestCluster`] with a `Read` &
/// `Write` indexer. Pass a `retention_config` to enable indexer pruning.
pub async fn start_test_cluster_with_read_write_indexer(
    database_name: impl Into<Option<&str>>,
    builder_modifier: Option<Box<dyn FnOnce(TestClusterBuilder) -> TestClusterBuilder>>,
    retention_config: Option<RetentionConfig>,
) -> (TestCluster, PgIndexerStore, HttpClient) {
    let database_name = database_name.into();
    let mut builder = TestClusterBuilder::new().disable_fullnode_pruning();

    if let Some(builder_modifier) = builder_modifier {
        builder = builder_modifier(builder);
    };

    let cluster = builder.build().await;

    // start indexer in write mode
    let (pg_store, _pg_store_handle, _) = start_test_indexer(
        db_url(database_name.unwrap_or(DEFAULT_DB)),
        // reset the existing db
        true,
        None,
        cluster.grpc_url(),
        IndexerTypeConfig::writer_mode_with_retention(retention_config),
        None,
    )
    .await;

    // start indexer in read mode
    let indexer_port = start_indexer_reader(cluster.grpc_url(), database_name).await;

    // create an RPC client by using the indexer url
    let rpc_client = HttpClientBuilder::default()
        .build(format!("http://{DEFAULT_INDEXER_IP}:{indexer_port}"))
        .unwrap();

    (cluster, pg_store, rpc_client)
}

/// Error returned by [`retry_with_timeout`] when the timeout expires.
///
/// Its message also says that a slow build can cause the timeout, so a test
/// that panics on it shows that too.
pub struct RetryTimedOut {
    timeout: Duration,
}

impl fmt::Display for RetryTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "gave up after {:?}; CI builds the tests unoptimized (cargo's test profile, see \
             scripts/ci_tests/rust_tests.py), so raise the timeout if the awaited condition \
             was still progressing",
            self.timeout
        )
    }
}

// `expect` prints the error with `Debug`, so it shows the same message.
impl fmt::Debug for RetryTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for RetryTimedOut {}

/// Calls `f` every 100 ms until it returns `Some`, returning an error if
/// the given `timeout` is reached first.
///
/// Returns `Ok(value)` upon success, or `Err(RetryTimedOut)` if the timeout
/// expires.
///
/// # Example
///
/// ```ignore
/// let first_row = retry_with_timeout(Duration::from_secs(60), || async move {
///     read_first_row(store).await
/// })
/// .await
/// .expect("timeout waiting for the first row");
/// ```
pub async fn retry_with_timeout<T, F, Fut>(timeout: Duration, mut f: F) -> Result<T, RetryTimedOut>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(value) = f().await {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| RetryTimedOut { timeout })
}

/// Wait for the indexer to catch up to the given checkpoint sequence number
///
/// Indexer starts storing data after checkpoint 0
pub async fn indexer_wait_for_checkpoint(
    pg_store: &PgIndexerStore,
    checkpoint_sequence_number: u64,
) {
    retry_with_timeout(INDEXER_WAIT_TIMEOUT, || async move {
        pg_store
            .get_latest_checkpoint_sequence_number()
            .await
            .unwrap()
            .filter(|latest| *latest >= checkpoint_sequence_number)
    })
    .await
    .expect("timeout waiting for indexer to catchup to checkpoint");
}

/// Wait for the indexer to catch up to the latest node checkpoint sequence
/// number. Indexer starts storing data after checkpoint 0
pub async fn indexer_wait_for_latest_checkpoint(pg_store: &PgIndexerStore, cluster: &TestCluster) {
    let latest_checkpoint = cluster
        .iota_client()
        .read_api()
        .get_latest_checkpoint_sequence_number()
        .await
        .unwrap();

    indexer_wait_for_checkpoint(pg_store, latest_checkpoint).await;
}

/// Wait for the indexer to index a checkpoint from the specified epoch or later
pub async fn indexer_wait_for_epoch(pg_store: &PgIndexerStore, expected_epoch: u64) {
    retry_with_timeout(INDEXER_WAIT_TIMEOUT, || async move {
        let blocking_cp = pg_store.blocking_cp();
        spawn_blocking_task(move || {
            read_only_blocking!(&blocking_cp, |conn| {
                checkpoints::table
                    .order(checkpoints::sequence_number.desc())
                    .first::<StoredCheckpoint>(conn)
                    .optional()
            })
        })
        .await
        .expect("task join failed")
        .expect("failed to get latest checkpoint")
        .filter(|checkpoint| checkpoint.epoch as u64 >= expected_epoch)
    })
    .await
    .expect("timeout waiting for indexer to index epoch");
}

/// Force a new epoch and wait for the indexer to index it
pub async fn force_new_epoch_and_wait(pg_store: &PgIndexerStore, cluster: &TestCluster) {
    // Get the current epoch before forcing a new one
    let (_, current_epoch) = pg_store
        .get_available_epoch_range()
        .await
        .expect("failed to get current epoch");

    cluster.force_new_epoch().await;

    let expected_epoch = current_epoch + 1;
    indexer_wait_for_epoch(pg_store, expected_epoch).await;
}

async fn wait_for_object(
    client: &HttpClient,
    object_id: ObjectId,
    version: Version,
) -> anyhow::Result<()> {
    retry_with_timeout(INDEXER_WAIT_TIMEOUT, || async move {
        client
            .get_object(object_id, None)
            .await
            .ok()?
            .data
            .filter(|obj| obj.version == version)
    })
    .await
    .map_err(Into::into)
    .map(|_| ())
}

/// Wait for the indexer to catch up to the given object sequence number
pub async fn indexer_wait_for_object(client: &HttpClient, object_id: ObjectId, version: Version) {
    wait_for_object(client, object_id, version)
        .await
        .expect("timeout waiting for indexer to catchup to given object's sequence number");
}

pub async fn node_wait_for_object(cluster: &TestCluster, object_id: ObjectId, version: Version) {
    wait_for_object(cluster.rpc_client(), object_id, version)
        .await
        .expect("timeout waiting for node to catchup to given object's sequence number");
}

pub async fn get_optimistic_transactions_count(pg_store: &PgIndexerStore) -> u64 {
    let blocking_cp = pg_store.blocking_cp();
    spawn_blocking_task(move || {
        read_only_blocking!(&blocking_cp, |conn| {
            optimistic_transactions::table
                .count()
                .get_result::<i64>(conn)
        })
    })
    .await
    .unwrap()
    .unwrap() as u64
}

pub async fn indexer_wait_for_optimistic_transactions_count(
    pg_store: &PgIndexerStore,
    expected_transactions_count: u64,
) {
    if retry_with_timeout(INDEXER_WAIT_TIMEOUT, || async move {
        (get_optimistic_transactions_count(pg_store).await == expected_transactions_count)
            .then_some(())
    })
    .await
    .is_err()
    {
        let actual = get_optimistic_transactions_count(pg_store).await;
        assert_eq!(
            actual, expected_transactions_count,
            "timed out waiting for optimistic transactions count"
        );
    }

    tokio::time::sleep(Duration::from_millis(500)).await;

    // check once again, to ensure match was not accidental
    let actual = get_optimistic_transactions_count(pg_store).await;
    assert_eq!(actual, expected_transactions_count);
}

/// Wait for the indexer to prune the given checkpoint number
pub async fn indexer_wait_for_checkpoint_pruned(
    pg_store: &PgIndexerStore,
    checkpoint_sequence_number: u64,
) {
    retry_with_timeout(INDEXER_WAIT_TIMEOUT, || async move {
        let (min, _max) = pg_store
            .get_available_checkpoint_range()
            .await
            .expect("failed to get available checkpoint range");

        (min > checkpoint_sequence_number).then_some(())
    })
    .await
    .expect("timeout waiting for indexer to prune checkpoint");
}

pub async fn indexer_wait_for_transaction(
    tx_digest: TransactionDigest,
    pg_store: &PgIndexerStore,
    indexer_client: &HttpClient,
) {
    let checkpoint = retry_with_timeout(INDEXER_WAIT_TIMEOUT, || async move {
        indexer_client
            .get_transaction_block(tx_digest, Some(IotaTransactionBlockResponseOptions::new()))
            .await
            .ok()?
            .checkpoint
    })
    .await
    .expect("timeout waiting for indexer to catchup to given transaction");

    indexer_wait_for_checkpoint(pg_store, checkpoint).await;
}

pub async fn execute_tx_and_wait_for_indexer_checkpoint(
    indexer_client: &HttpClient,
    store: &PgIndexerStore,
    tx_bytes: TransactionBlockBytes,
    keypair: &impl Signer<SimpleSignature>,
) -> TransactionDigest {
    let digest = execute_tx_must_succeed(indexer_client, tx_bytes, keypair).await;
    indexer_wait_for_transaction(digest, store, indexer_client).await;
    digest
}

pub async fn execute_tx_must_succeed(
    indexer_client: &HttpClient,
    tx_bytes: TransactionBlockBytes,
    keypair: &impl Signer<SimpleSignature>,
) -> TransactionDigest {
    let txn = to_sender_signed_transaction(tx_bytes.to_data().unwrap(), keypair);
    let (tx_bytes, signatures) = txn.to_tx_bytes_and_signatures();
    let indexer_tx_response = indexer_client
        .execute_transaction_block(
            tx_bytes,
            signatures,
            Some(IotaTransactionBlockResponseOptions::new().with_effects()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        indexer_tx_response.status_ok(),
        Some(true),
        "transaction failed: {indexer_tx_response:?}"
    );
    *txn.digest()
}

/// Starts the indexer JSON-RPC reader on a free local port and returns that
/// port once the server accepts connections.
async fn start_indexer_reader(
    fullnode_rpc_url: impl Into<String>,
    database_name: Option<&str>,
) -> u16 {
    let db_url = db_url(database_name.unwrap_or(DEFAULT_DB));
    let port = get_available_port(DEFAULT_INDEXER_IP);
    let rpc_address = SocketAddr::new(DEFAULT_INDEXER_IP.parse().unwrap(), port);

    let config = JsonRpcConfig {
        iota_names_options: IotaNamesOptions::default(),
        historic_fallback_options: Default::default(),
        rpc_address,
        rpc_client_url: fullnode_rpc_url.into(),
    };

    let pool = new_connection_pool(
        &DbUrl::from(db_url.as_str()),
        &ConnectionPoolConfig {
            pool_size: 5,
            ..Default::default()
        },
    )
    .expect("creating new connection pool should succeed");

    let registry = prometheus_filtered::Registry::default();
    init_metrics(&registry);
    let metrics = IndexerMetrics::new(&registry);

    let store = create_pg_store(&db_url, false);

    let reader = tokio::spawn(async move {
        Indexer::start_reader(
            &config,
            store,
            &registry,
            pool,
            metrics,
            CancellationToken::new(),
        )
        .await
    });

    // Wait for the reader to start accepting connections.
    retry_with_timeout(INDEXER_WAIT_TIMEOUT, || async {
        if reader.is_finished() {
            panic!("indexer reader exited before accepting connections");
        }
        TcpStream::connect(rpc_address).await.ok()
    })
    .await
    .expect("indexer reader should accept connections before the timeout");

    port
}

/// Reads the oldest available checkpoint `error` reports, when it reports one.
pub fn oldest_available_cp_in(error: &ErrorObjectOwned) -> Option<u64> {
    serde_json::from_str::<DataPrunedErrorData>(error.data()?.get())
        .ok()
        .map(|data| data.oldest_available_checkpoint.into_inner())
}

/// Returns the first checkpoint of `epoch`.
pub async fn first_checkpoint_of_epoch(client: &HttpClient, epoch: u64) -> u64 {
    let epochs = client
        .get_epochs(Some((epoch + 1).into()), Some(1), Some(true))
        .await
        .expect("epochs are indexed");
    let epoch_info = epochs
        .data
        .first()
        .unwrap_or_else(|| panic!("epoch {epoch} is indexed"));
    assert_eq!(epoch_info.epoch, epoch);
    epoch_info.first_checkpoint_id
}

/// Asserts that `call` reports its data as pruned below `oldest_available_epoch`.
///
/// Retries until the watermark the indexer serves from has moved that far.
pub async fn assert_reports_data_pruned<F, Fut, T>(
    client: &HttpClient,
    method: &str,
    oldest_available_epoch: u64,
    mut call: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ClientError>>,
{
    let oldest_available_checkpoint =
        first_checkpoint_of_epoch(client, oldest_available_epoch).await;
    let error = retry_with_timeout(WATERMARK_REFRESH_TIMEOUT, || {
        // Called here so the returned future borrows nothing from `call`.
        let lookup = call();
        async move {
            match lookup.await {
                Err(ClientError::Call(error))
                    if oldest_available_cp_in(&error) == Some(oldest_available_checkpoint) =>
                {
                    Some(error)
                }
                _ => None,
            }
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "timeout waiting for {method} to report checkpoint {oldest_available_checkpoint}, the first of epoch {oldest_available_epoch}: {error}"
        )
    });

    assert!(
        error.message().contains("Missing data due to pruning"),
        "expected {method} to report the pruned data as such, got {error}"
    );
}

/// Transfers a few IOTA, waits for the indexer and returns the tx digest.
pub async fn execute_dummy_tx_and_wait_for_indexer(
    cluster: &TestCluster,
    store: &PgIndexerStore,
    client: &HttpClient,
) -> TransactionDigest {
    let transfer = cluster
        .test_transaction_builder()
        .await
        .transfer_iota(Some(1_000), Address::random())
        .build();
    let digest = *cluster
        .sign_and_execute_transaction(&transfer)
        .await
        .transaction_digest();
    indexer_wait_for_transaction(digest, store, client).await;
    digest
}

/// Check if provided error message does match with
/// the [`jsonrpsee::core::ClientError::Call`] Error variant
pub fn rpc_call_error_msg_matches<T>(
    result: Result<T, jsonrpsee::core::ClientError>,
    raw_msg: &str,
) -> bool {
    let err_obj: ErrorObject = serde_json::from_str(raw_msg).unwrap();

    result.is_err_and(|err| match err {
        jsonrpsee::core::ClientError::Call(owned_obj) => {
            owned_obj.message() == ErrorObject::into_owned(err_obj).message()
        }
        _ => false,
    })
}

/// The error an RPC method returns when its input has more entries than
/// [`QUERY_MAX_RESULT_LIMIT`], as expected by [`rpc_call_error_msg_matches`].
pub fn input_size_limit_exceeded_msg() -> String {
    format!(
        r#"{{"code":-32602,"message":"Input exceeds limit of {}"}}"#,
        *QUERY_MAX_RESULT_LIMIT
    )
}

/// Set up a test indexer fetching from a gRPC endpoint served by the given
/// Simulacrum.
pub async fn start_simulacrum_grpc_with_write_indexer(
    sim: Arc<Simulacrum>,
    data_ingestion_path: PathBuf,
    server_url: Option<SocketAddr>,
    database_name: Option<&str>,
    db_init_hook: Option<DBInitHook>,
    operational_level: OperationalLevel,
    reset_db: bool,
) -> (
    GrpcServerHandle,
    PgIndexerStore,
    JoinHandle<Result<(), IndexerError>>,
    CancellationToken,
) {
    let address = server_url.unwrap_or_else(new_local_tcp_socket_for_testing);

    let config = iota_config::node::GrpcApiConfig {
        address,
        ..Default::default()
    };

    let server_handle = start_simulacrum_grpc_server(sim, config, Default::default())
        .await
        .unwrap();

    // Starts indexer
    let (pg_store, pg_handle, cancel) = start_test_indexer_on_level(
        db_url(database_name.unwrap_or(DEFAULT_DB)),
        reset_db,
        db_init_hook,
        format!("http://{address}"),
        IndexerTypeConfig::writer_mode(None),
        Some(data_ingestion_path),
        operational_level,
    )
    .await;
    (server_handle, pg_store, pg_handle, cancel)
}

pub async fn start_simulacrum_grpc_with_read_write_indexer(
    sim: Arc<Simulacrum>,
    data_ingestion_path: PathBuf,
    database_name: Option<&str>,
) -> (
    GrpcServerHandle,
    PgIndexerStore,
    JoinHandle<Result<(), IndexerError>>,
    HttpClient,
) {
    let simulacrum_server_url = new_local_tcp_socket_for_testing();
    let (server_handle, pg_store, pg_handle, _) = start_simulacrum_grpc_with_write_indexer(
        sim,
        data_ingestion_path.clone(),
        Some(simulacrum_server_url),
        database_name,
        None,
        OperationalLevel::default(),
        true,
    )
    .await;

    // start indexer in read mode
    let indexer_port =
        start_indexer_reader(format!("http://{simulacrum_server_url}"), database_name).await;

    // create an RPC client by using the indexer url
    let rpc_client = HttpClientBuilder::default()
        .build(format!("http://{DEFAULT_INDEXER_IP}:{indexer_port}"))
        .unwrap();

    (server_handle, pg_store, pg_handle, rpc_client)
}

pub async fn publish_move_package(
    client: &HttpClient,
    address: Address,
    account_keypair: &SimpleKeypair,
    path: &Path,
) -> Result<(ObjectReference, IotaTransactionBlockResponse), anyhow::Error> {
    let _lock = PACKAGE_PUBLISH_LOCK
        .get_or_init(async || Arc::new(tokio::sync::Mutex::new(0)))
        .await
        .lock()
        .await;

    let coins = client
        .get_coins(address, None, None, Some(1))
        .await
        .unwrap()
        .data;
    let gas = &coins[0];

    let compiled_package = BuildConfig::new_for_testing().build(path).unwrap();
    let with_unpublished_deps = false;
    let compiled_modules_bytes = compiled_package.get_package_base64(with_unpublished_deps);
    let dependencies = compiled_package.get_dependency_storage_package_ids();

    let transaction_bytes: TransactionBlockBytes = client
        .publish(
            address,
            compiled_modules_bytes,
            dependencies,
            Some(gas.coin_object_id),
            100_000_000.into(),
        )
        .await
        .unwrap();

    let signed_transaction =
        to_sender_signed_transaction(transaction_bytes.to_data().unwrap(), account_keypair);
    let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();

    let tx_response: IotaTransactionBlockResponse = client
        .execute_transaction_block(
            tx_bytes,
            signatures,
            Some(
                IotaTransactionBlockResponseOptions::new()
                    .with_object_changes()
                    .with_events(),
            ),
            Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
        )
        .await
        .unwrap();

    let object_changes = tx_response.object_changes.as_ref().unwrap();
    let package_object_ref = object_changes
        .iter()
        .find_map(|change| match change {
            ObjectChange::Published { .. } => Some(change.object_ref()),
            _ => None,
        })
        .unwrap();

    Ok((package_object_ref, tx_response))
}

pub async fn publish_test_move_package(
    client: &HttpClient,
    address: Address,
    account_keypair: &SimpleKeypair,
    test_package_name: &str,
) -> Result<(ObjectReference, IotaTransactionBlockResponse), anyhow::Error> {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.extend(["tests", "data", test_package_name]);
    publish_move_package(client, address, account_keypair, &path).await
}
