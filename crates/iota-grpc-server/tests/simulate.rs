// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Tests that the gRPC server runs simulations off the threads that serve
//! requests, and refuses a simulation while the executor runs as many as it
//! allows.

mod common;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread::ThreadId,
    time::Duration,
};

use common::{
    MockGrpcStateReader, create_test_transaction, start_test_server_with_traffic_controller,
};
use iota_grpc_server::GrpcServerHandle;
use iota_grpc_types::{
    field::FieldMaskUtil,
    v1::{
        bcs::BcsData,
        transaction::Transaction as ProtoTransaction,
        transaction_execution_service::{
            SimulateTransactionItem, SimulateTransactionsRequest, ViewFunctionCallItem,
            ViewFunctionCallsRequest, simulate_transaction_result,
            transaction_execution_service_client::TransactionExecutionServiceClient,
            view_function_call_result,
        },
    },
};
use iota_move_build::BuildConfig;
use iota_sdk_types::{MovePackage, Transaction, TransactionDigest};
use iota_traffic_controller::TrafficController;
use iota_types::{
    error::IotaError,
    messages_checkpoint::CheckpointSequenceNumber,
    object::Object,
    quorum_driver_types::{
        ExecuteTransactionRequestV1, ExecuteTransactionResponseV1, QuorumDriverError,
    },
    traffic_control::{ClientIdSource, PolicyConfig, PolicyType, Weight},
    transaction_executor::{SimulateTransactionResult, TransactionExecutor, VmChecks},
};
use tokio::sync::{Notify, Semaphore};
use tonic::{Code, transport::Channel};

/// A `TransactionExecutor` that records the thread each simulation runs on,
/// and fails the simulation. It allows `permits` simulations at once.
struct SimulationExecutor {
    permits: Arc<Semaphore>,
    threads: Mutex<Vec<ThreadId>>,
    /// Notified when a simulation starts.
    started: Notify,
    /// When set, the next simulation waits until the sender sends or is
    /// dropped.
    gate: Mutex<Option<mpsc::Receiver<()>>>,
}

impl SimulationExecutor {
    fn new(permits: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(permits)),
            threads: Mutex::default(),
            started: Notify::new(),
            gate: Mutex::default(),
        }
    }
}

#[async_trait::async_trait]
impl TransactionExecutor for SimulationExecutor {
    async fn execute_transaction(
        &self,
        _request: ExecuteTransactionRequestV1,
        _skip_certification: bool,
        _client_addr: Option<std::net::SocketAddr>,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        unreachable!("test requests only simulate transactions")
    }

    fn simulate_transaction(
        &self,
        _transaction: Transaction,
        _checks: VmChecks,
    ) -> Result<SimulateTransactionResult, IotaError> {
        self.threads
            .lock()
            .unwrap()
            .push(std::thread::current().id());
        self.started.notify_one();
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            // Either a send or a dropped sender opens the gate.
            let _ = gate.recv();
        }
        Err(IotaError::Unknown("test simulations fail".to_string()))
    }

    fn try_acquire_simulation_permit(&self) -> Option<Box<dyn Send + Sync>> {
        self.permits
            .clone()
            .try_acquire_owned()
            .ok()
            .map(|permit| Box::new(permit) as Box<dyn Send + Sync>)
    }

    async fn wait_for_checkpoint_inclusion(
        &self,
        _digests: &[TransactionDigest],
        _timeout: Duration,
    ) -> Result<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>, IotaError> {
        unreachable!("test requests only simulate transactions")
    }
}

/// A `TransactionExecutor` whose simulations panic. It allows `permits`
/// simulations at once.
struct PanickingExecutor {
    permits: Arc<Semaphore>,
}

#[async_trait::async_trait]
impl TransactionExecutor for PanickingExecutor {
    async fn execute_transaction(
        &self,
        _request: ExecuteTransactionRequestV1,
        _skip_certification: bool,
        _client_addr: Option<std::net::SocketAddr>,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        unreachable!("test requests only simulate transactions")
    }

    fn simulate_transaction(
        &self,
        _transaction: Transaction,
        _checks: VmChecks,
    ) -> Result<SimulateTransactionResult, IotaError> {
        panic!("test simulations panic")
    }

    fn try_acquire_simulation_permit(&self) -> Option<Box<dyn Send + Sync>> {
        self.permits
            .clone()
            .try_acquire_owned()
            .ok()
            .map(|permit| Box::new(permit) as Box<dyn Send + Sync>)
    }

    async fn wait_for_checkpoint_inclusion(
        &self,
        _digests: &[TransactionDigest],
        _timeout: Duration,
    ) -> Result<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>, IotaError> {
        unreachable!("test requests only simulate transactions")
    }
}

/// [`connect_with_reader`] with a reader that holds nothing.
async fn connect(
    executor: Arc<dyn TransactionExecutor>,
) -> (GrpcServerHandle, TransactionExecutionServiceClient<Channel>) {
    connect_with_reader(executor, MockGrpcStateReader::default()).await
}

/// Starts a server that reads the ledger from `reader` and whose traffic
/// controller blocks a client on its first client error, and connects to it.
/// The server runs while the handle is held.
async fn connect_with_reader(
    executor: Arc<dyn TransactionExecutor>,
    reader: MockGrpcStateReader,
) -> (GrpcServerHandle, TransactionExecutionServiceClient<Channel>) {
    let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
        connection_blocklist_ttl_sec: 120,
        error_policy_type: PolicyType::TestNConnIP(1),
        spam_sample_rate: Weight::one(),
        dry_run: false,
        ..Default::default()
    }));
    let (handle, _reader) = start_test_server_with_traffic_controller(
        Arc::new(reader),
        traffic_controller,
        Some(executor),
        ClientIdSource::SocketAddr,
    )
    .await;
    let channel = Channel::from_shared(format!("http://{}", handle.address()))
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to test gRPC server");
    (handle, TransactionExecutionServiceClient::new(channel))
}

/// A request that simulates `n` transactions which pass the checks of the
/// handler.
fn simulate_request(n: usize) -> SimulateTransactionsRequest {
    let (_digest, transaction, _effects) = create_test_transaction();
    let transaction_bcs =
        bcs::to_bytes(&transaction.data().signed_transaction().transaction).unwrap();
    let item = SimulateTransactionItem::default().with_transaction(
        ProtoTransaction::default().with_bcs(BcsData::default().with_data(transaction_bcs)),
    );
    SimulateTransactionsRequest::default()
        .with_transactions(vec![item; n])
        .with_read_mask(prost_types::FieldMask::from_str("execution_result"))
}

/// The status codes of the items of a simulation batch.
async fn simulate(
    client: &mut TransactionExecutionServiceClient<Channel>,
    n: usize,
) -> Result<Vec<Code>, tonic::Status> {
    let response = client.simulate_transactions(simulate_request(n)).await?;
    Ok(response
        .into_inner()
        .transaction_results
        .into_iter()
        .map(|result| match result.result {
            Some(simulate_transaction_result::Result::Error(error)) => Code::from(error.code),
            _ => Code::Ok,
        })
        .collect())
}

/// A reader that holds a package with one `#[view]` function, and the full
/// name of that function.
fn reader_with_view_function() -> (MockGrpcStateReader, String) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/view_function");
    let modules = BuildConfig::new_for_testing()
        .build(&path)
        .unwrap()
        .into_modules();
    let package = Object::new_package_for_testing(
        &modules,
        TransactionDigest::GENESIS_MARKER,
        std::iter::empty::<MovePackage>(),
    )
    .unwrap();
    let function = format!("{}::answer::answer", package.id());
    let mut reader = MockGrpcStateReader::default();
    reader.objects.insert(package.id(), package);
    (reader, function)
}

/// On a runtime with a single thread, a simulation that ran on the thread
/// serving the request would stall every other request until it ended.
#[tokio::test(flavor = "current_thread")]
async fn a_simulation_does_not_run_on_the_thread_serving_requests() {
    let executor = Arc::new(SimulationExecutor::new(2));
    let (_handle, mut client) = connect(executor.clone()).await;

    assert_eq!(
        simulate(&mut client, 2).await.unwrap(),
        [Code::Internal, Code::Internal]
    );
    let serving_thread = std::thread::current().id();
    let threads = executor.threads.lock().unwrap().clone();
    assert_eq!(threads.len(), 2);
    assert!(
        threads.iter().all(|thread| *thread != serving_thread),
        "a simulation ran on the thread serving requests"
    );
}

/// A simulation that panics fails its own item with `INTERNAL` and gives its
/// permit back, and the server goes on to serve the other items and the next
/// request.
#[tokio::test(flavor = "current_thread")]
async fn a_panicking_simulation_fails_its_item_and_the_server_keeps_serving() {
    let executor = Arc::new(PanickingExecutor {
        permits: Arc::new(Semaphore::new(1)),
    });
    let (_handle, mut client) = connect(executor.clone()).await;

    for n in [2, 1] {
        let results = client
            .simulate_transactions(simulate_request(n))
            .await
            .expect("the server should answer the request")
            .into_inner()
            .transaction_results;
        assert_eq!(results.len(), n);
        for result in results {
            let Some(simulate_transaction_result::Result::Error(error)) = result.result else {
                panic!("expected an item error, got {result:?}");
            };
            assert_eq!(Code::from(error.code), Code::Internal);
            assert!(
                error
                    .message
                    .starts_with("transaction simulation task failed"),
                "unexpected message: {}",
                error.message
            );
        }
    }
    assert_eq!(executor.permits.available_permits(), 1);
}

/// As above, for a view function call, which runs as a simulation too.
#[tokio::test(flavor = "current_thread")]
async fn a_view_function_call_does_not_run_on_the_thread_serving_requests() {
    let executor = Arc::new(SimulationExecutor::new(1));
    let (reader, function) = reader_with_view_function();
    let (_handle, mut client) = connect_with_reader(executor.clone(), reader).await;

    let request = ViewFunctionCallsRequest::default().with_view_function_calls(vec![
        ViewFunctionCallItem::default().with_fq_function_name(function),
    ]);
    let codes = client
        .view_function_calls(request)
        .await
        .unwrap()
        .into_inner()
        .call_results
        .into_iter()
        .map(|result| match result.result {
            Some(view_function_call_result::Result::Error(error)) => Code::from(error.code),
            _ => Code::Ok,
        })
        .collect::<Vec<_>>();
    assert_eq!(codes, [Code::Internal]);
    let serving_thread = std::thread::current().id();
    let threads = executor.threads.lock().unwrap().clone();
    assert_eq!(threads.len(), 1);
    assert_ne!(
        threads[0], serving_thread,
        "a view function call ran on the thread serving requests"
    );
}

#[tokio::test]
async fn a_simulation_without_a_permit_is_refused_without_an_error_weight() {
    let executor = Arc::new(SimulationExecutor::new(0));
    let (_handle, mut client) = connect(executor.clone()).await;

    assert_eq!(
        simulate(&mut client, 2).await.unwrap(),
        [Code::ResourceExhausted, Code::ResourceExhausted]
    );
    assert!(executor.threads.lock().unwrap().is_empty());
    // The error policy blocks the client on its first client error, so the
    // refusals above must not have counted as one.
    assert_eq!(
        simulate(&mut client, 1).await.unwrap(),
        [Code::ResourceExhausted]
    );
}

#[tokio::test]
async fn a_simulation_is_refused_while_another_runs_and_served_after_it_ends() {
    let executor = Arc::new(SimulationExecutor::new(1));
    let (open_gate, gate) = mpsc::channel();
    *executor.gate.lock().unwrap() = Some(gate);
    let (_handle, mut client) = connect(executor.clone()).await;

    let first = tokio::spawn({
        let mut client = client.clone();
        async move { simulate(&mut client, 1).await }
    });
    executor.started.notified().await;
    assert_eq!(
        simulate(&mut client, 1).await.unwrap(),
        [Code::ResourceExhausted]
    );

    open_gate.send(()).unwrap();
    assert_eq!(first.await.unwrap().unwrap(), [Code::Internal]);
    assert_eq!(simulate(&mut client, 1).await.unwrap(), [Code::Internal]);
}
