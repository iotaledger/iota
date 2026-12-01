// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Tests that the gRPC server runs simulations off the threads that serve
//! requests.

// Not under the simulator: it runs blocking tasks on its one thread and cannot
// build a runtime of its own, and these tests need both.
#![cfg(not(msim))]

mod common;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::ThreadId,
    time::Duration,
};

use common::{MockGrpcStateReader, create_test_transaction, start_test_server_with};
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
use iota_types::{
    error::{IotaError, UserInputError},
    messages_checkpoint::CheckpointSequenceNumber,
    object::Object,
    quorum_driver_types::{
        ExecuteTransactionRequestV1, ExecuteTransactionResponseV1, QuorumDriverError,
    },
    transaction_executor::{SimulateTransactionResult, TransactionExecutor, VmChecks},
};
use tonic::{Code, transport::Channel};

/// A `TransactionExecutor` that records the thread each simulation runs on,
/// and fails the simulation.
struct SimulationExecutor {
    threads: Mutex<Vec<ThreadId>>,
}

impl SimulationExecutor {
    fn new() -> Self {
        Self {
            threads: Mutex::default(),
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
        Err(IotaError::Unknown("test simulations fail".to_string()))
    }

    async fn wait_for_checkpoint_inclusion(
        &self,
        _digests: &[TransactionDigest],
        _timeout: Duration,
    ) -> Result<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>, IotaError> {
        unreachable!("test requests only simulate transactions")
    }
}

/// The message of the panic of a simulation in these tests.
const PANIC_MESSAGE: &str = "test simulations panic";

/// A `TransactionExecutor` whose simulations panic.
struct PanickingExecutor;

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
        panic!("{PANIC_MESSAGE}")
    }

    async fn wait_for_checkpoint_inclusion(
        &self,
        _digests: &[TransactionDigest],
        _timeout: Duration,
    ) -> Result<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>, IotaError> {
        unreachable!("test requests only simulate transactions")
    }
}

/// A `TransactionExecutor` whose first simulation panics, as those of
/// [`PanickingExecutor`] do, and whose later simulations fail with a user
/// input error.
#[derive(Default)]
struct FirstSimulationPanicsExecutor {
    panicked: AtomicBool,
}

#[async_trait::async_trait]
impl TransactionExecutor for FirstSimulationPanicsExecutor {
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
        transaction: Transaction,
        checks: VmChecks,
    ) -> Result<SimulateTransactionResult, IotaError> {
        if !self.panicked.swap(true, Ordering::Relaxed) {
            return PanickingExecutor.simulate_transaction(transaction, checks);
        }
        Err(IotaError::UserInput {
            error: UserInputError::MissingGasPayment,
        })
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

/// Starts a server that reads the ledger from `reader`, and connects to it.
/// The server runs while the handle is held.
async fn connect_with_reader(
    executor: Arc<dyn TransactionExecutor>,
    reader: MockGrpcStateReader,
) -> (GrpcServerHandle, TransactionExecutionServiceClient<Channel>) {
    let (handle, _reader) = start_test_server_with(
        Arc::new(reader),
        Some(executor),
        None,
        None,
        None,
        None,
        |_| {},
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
    let executor = Arc::new(SimulationExecutor::new());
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

/// A simulation that panics fails its own item with `INTERNAL`, and the
/// server goes on to serve the other items and the next request.
#[tokio::test(flavor = "current_thread")]
async fn a_panicking_simulation_fails_its_item_and_the_server_keeps_serving() {
    let (_handle, mut client) = connect(Arc::new(FirstSimulationPanicsExecutor::default())).await;

    let mut errors = Vec::new();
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
            errors.push(error);
        }
    }
    let [panicked, second_item, next_request] = errors.as_slice() else {
        unreachable!("three items were simulated")
    };
    assert_eq!(Code::from(panicked.code), Code::Internal);
    assert!(
        !panicked.message.contains(PANIC_MESSAGE),
        "the panic message reached the client: {}",
        panicked.message
    );
    assert_eq!(panicked.message, "transaction simulation task failed");
    // These simulations ran, and failed with their own error.
    for error in [second_item, next_request] {
        assert_eq!(
            Code::from(error.code),
            Code::InvalidArgument,
            "unexpected error: {error:?}"
        );
    }
}

/// As above, for a view function call, which runs as a simulation too.
#[tokio::test(flavor = "current_thread")]
async fn a_view_function_call_does_not_run_on_the_thread_serving_requests() {
    let executor = Arc::new(SimulationExecutor::new());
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
