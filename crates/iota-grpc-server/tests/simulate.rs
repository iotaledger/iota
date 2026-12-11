// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Tests that the gRPC server runs simulations off the threads that serve
//! requests, and that it does not start a queued simulation whose request
//! ended. Also tests the simulation gas limit: a client over it is refused
//! with a retry time, and a simulation gets back the gas it did not use.

// Not under the simulator: it runs blocking tasks on its one thread and cannot
// build a runtime of its own, and these tests need both.
#![cfg(not(msim))]

mod common;

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::ThreadId,
    time::Duration,
};

use common::{
    GatedExecutor, MockGrpcStateReader, SIMULATE_TRANSACTIONS_PATH, VIEW_FUNCTION_CALLS_PATH,
    call_with_grpc_timeout, create_test_transaction, reader_with_view_function, simulate_request,
    start_test_server_with, start_test_server_with_traffic_controller,
};
use iota_grpc_server::GrpcServerHandle;
use iota_grpc_types::{
    google::rpc::{RetryInfo, Status as StatusProto},
    v1::{
        ledger_service::{GetServiceInfoRequest, ledger_service_client::LedgerServiceClient},
        transaction_execution_service::{
            SimulateTransactionsResponse, ViewFunctionCallItem, ViewFunctionCallsRequest,
            simulate_transaction_result,
            transaction_execution_service_client::TransactionExecutionServiceClient,
            view_function_call_result,
        },
    },
};
use iota_sdk_types::{Address, GasPayment, Transaction, TransactionDigest, TransactionEffects};
use iota_traffic_controller::TrafficController;
use iota_types::{
    effects::TestEffectsBuilder,
    error::{IotaError, UserInputError},
    messages_checkpoint::CheckpointSequenceNumber,
    quorum_driver_types::{
        ExecuteTransactionRequestV1, ExecuteTransactionResponseV1, QuorumDriverError,
    },
    traffic_control::{
        AccessRules, Forwarder, PolicyConfig, PolicyType, SimulationGasLimitConfig, Weight,
    },
    transaction_executor::{SimulateTransactionResult, TransactionExecutor, VmChecks},
};
use tonic::{Code, transport::Channel};
use tracing_subscriber::{Registry, registry::LookupSpan};

/// A `TransactionExecutor` that records the thread each simulation runs on and
/// the names of the spans open around it. A simulation fails, or with
/// `computation_cost` set succeeds at that cost, a storage cost of
/// [`STORAGE_COST`], and `gas_price`.
struct SimulationExecutor {
    computation_cost: Option<u64>,
    gas_price: u64,
    threads: Mutex<Vec<ThreadId>>,
    span_names: Mutex<Vec<Vec<&'static str>>>,
}

impl SimulationExecutor {
    fn new() -> Self {
        Self {
            computation_cost: None,
            gas_price: 1,
            threads: Mutex::default(),
            span_names: Mutex::default(),
        }
    }

    fn costing(computation_cost: u64, gas_price: u64) -> Self {
        Self {
            computation_cost: Some(computation_cost),
            gas_price,
            ..Self::new()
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
        self.span_names.lock().unwrap().push(open_span_names());
        let computation_cost = self
            .computation_cost
            .ok_or_else(|| IotaError::Unknown("test simulations fail".to_string()))?;
        let (_digest, transaction, _effects) = create_test_transaction();
        let mut effects = TestEffectsBuilder::new(transaction.data()).build();
        let TransactionEffects::V1(effects_v1) = &mut effects else {
            unreachable!("the test effects are V1")
        };
        effects_v1.gas_cost_summary.computation_cost = computation_cost;
        effects_v1.gas_cost_summary.storage_cost = STORAGE_COST;
        Ok(SimulateTransactionResult {
            effects,
            events: None,
            input_objects: BTreeMap::new(),
            output_objects: BTreeMap::new(),
            execution_result: Ok(vec![]),
            mock_gas_id: None,
            suggested_gas_price: None,
            gas_data: GasPayment {
                objects: vec![],
                owner: Address::ZERO,
                price: self.gas_price,
                budget: computation_cost,
            },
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

/// Makes a span registry the global subscriber of the process, once. A
/// subscriber set for the current thread only would not see the threads of
/// the blocking pool.
fn install_global_span_registry() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(Registry::default())
            .expect("no other test sets a global subscriber");
    });
}

/// The names of the spans open on the current thread, the innermost first.
/// Empty unless [`install_global_span_registry`] ran.
fn open_span_names() -> Vec<&'static str> {
    tracing::dispatcher::get_default(|dispatch| {
        let (Some(registry), Some(id)) = (
            dispatch.downcast_ref::<Registry>(),
            tracing::Span::current().id(),
        ) else {
            return Vec::new();
        };
        registry
            .span(&id)
            .map(|span| span.scope().map(|span| span.name()).collect())
            .unwrap_or_default()
    })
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
    let (handle, _reader) =
        start_test_server_with(Arc::new(reader), Some(executor), None, None, None, |_| {}).await;
    let client = connect_client(&handle).await;
    (handle, client)
}

/// Like [`connect`], with a traffic controller that blocks a client on its
/// first client error, the given simulation gas limit and a computation
/// limit of [`MAX_COMPUTATION`] for one transaction.
async fn start_server_with_gas_limit_and_connect(
    executor: Arc<dyn TransactionExecutor>,
    simulation_gas_limit: Option<SimulationGasLimitConfig>,
) -> (GrpcServerHandle, TransactionExecutionServiceClient<Channel>) {
    let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
        connection_blocklist_ttl_sec: 120,
        error_policy_type: PolicyType::TestNConnIP(1),
        spam_sample_rate: Weight::one(),
        dry_run: false,
        simulation_gas_limit,
        ..Default::default()
    }));
    traffic_controller.set_max_simulation_computation(MAX_COMPUTATION);
    let (handle, _reader) = start_test_server_with_traffic_controller(
        Arc::new(MockGrpcStateReader::default()),
        traffic_controller,
        Some(executor),
    )
    .await;
    let client = connect_client(&handle).await;
    (handle, client)
}

/// Connects a client to the server of `handle`.
async fn connect_client(handle: &GrpcServerHandle) -> TransactionExecutionServiceClient<Channel> {
    let channel = Channel::from_shared(format!("http://{}", handle.address()))
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to test gRPC server");
    TransactionExecutionServiceClient::new(channel)
}

/// The computation limit of one transaction in these tests, in gas units.
const MAX_COMPUTATION: u64 = 1_000;

/// The storage cost of a simulation that succeeds in these tests. The node
/// charges no storage; a charge of it would use up a balance much sooner.
const STORAGE_COST: u64 = 10 * MAX_COMPUTATION;

/// The status codes of the items of a simulation batch.
async fn simulate(
    client: &mut TransactionExecutionServiceClient<Channel>,
    n: usize,
) -> Result<Vec<Code>, tonic::Status> {
    let response = client.simulate_transactions(simulate_request(n)).await?;
    Ok(item_codes(response))
}

/// The status codes of the items of the answer to a simulation batch.
fn item_codes(response: tonic::Response<SimulateTransactionsResponse>) -> Vec<Code> {
    response
        .into_inner()
        .transaction_results
        .into_iter()
        .map(|result| match result.result {
            Some(simulate_transaction_result::Result::Error(error)) => Code::from(error.code),
            _ => Code::Ok,
        })
        .collect()
}

/// Simulates one transaction that the server refuses, and returns the status
/// of the refusal.
async fn simulate_one_and_get_refusal(
    client: &mut TransactionExecutionServiceClient<Channel>,
) -> StatusProto {
    let response = client
        .simulate_transactions(simulate_request(1))
        .await
        .unwrap()
        .into_inner();
    let Some(simulate_transaction_result::Result::Error(error)) = response
        .transaction_results
        .into_iter()
        .next()
        .unwrap()
        .result
    else {
        panic!("the simulation is refused");
    };
    error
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

/// A simulation runs in the span of the request that asked for it, so that its
/// logs and spans can be tied to the request.
#[tokio::test]
async fn a_simulation_runs_in_the_span_of_its_request() {
    install_global_span_registry();
    let executor = Arc::new(SimulationExecutor::new());
    let (reader, function) = reader_with_view_function();
    let (_handle, mut client) = connect_with_reader(executor.clone(), reader).await;

    assert_eq!(simulate(&mut client, 1).await.unwrap(), [Code::Internal]);
    client
        .view_function_calls(
            ViewFunctionCallsRequest::default().with_view_function_calls(vec![
                ViewFunctionCallItem::default().with_fq_function_name(function),
            ]),
        )
        .await
        .unwrap();

    let span_names = executor.span_names.lock().unwrap().clone();
    let [simulation, view_function_call] = span_names.as_slice() else {
        panic!("expected two simulations, got {span_names:?}");
    };
    assert!(
        simulation.contains(&"simulate_transactions"),
        "the simulation ran outside the span of its request: {simulation:?}"
    );
    assert!(
        view_function_call.contains(&"view_function_calls"),
        "the view function call ran outside the span of its request: {view_function_call:?}"
    );
}

/// Sends a request whose simulation takes the only thread of the blocking pool
/// and waits there. Then sends `request_of_one_item` to the method at `path`,
/// with a `grpc-timeout` that ends it while its simulation waits in the queue
/// of the pool. The queued simulation must not start once the thread is free.
/// The pool runs its queue in order, so a task spawned after the queued
/// simulation ends after it would have run.
///
/// The runtime has one thread, so the server drops the handler of the ended
/// request before the client reads the answer. The `grpc-timeout` gives the
/// handler 500 ms to queue its simulation: nothing outside the server tells
/// when a task waits in the queue of the pool.
fn assert_a_queued_simulation_whose_request_ended_does_not_start(
    reader: MockGrpcStateReader,
    path: &str,
    request_of_one_item: &impl prost::Message,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (open_gate, gate) = mpsc::channel();
        let executor = Arc::new(GatedExecutor::new(0, gate));
        let (handle, mut client) = connect_with_reader(executor.clone(), reader).await;
        let holding_the_thread = tokio::spawn(async move { simulate(&mut client, 1).await });
        tokio::time::timeout(
            Duration::from_secs(10),
            executor.waiting_simulation_started.notified(),
        )
        .await
        .expect("the simulation that takes the only thread of the pool must start");

        assert_eq!(
            call_with_grpc_timeout(
                handle.address(),
                path,
                request_of_one_item,
                Duration::from_millis(500)
            )
            .await,
            Code::DeadlineExceeded
        );
        open_gate.send(()).unwrap();
        assert_eq!(holding_the_thread.await.unwrap().unwrap(), [Code::Internal]);
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        assert_eq!(
            executor.simulations.load(Ordering::Relaxed),
            1,
            "the simulation of the ended request started"
        );
    });
}

#[test]
fn a_queued_simulation_whose_request_ended_does_not_start() {
    assert_a_queued_simulation_whose_request_ended_does_not_start(
        MockGrpcStateReader::default(),
        SIMULATE_TRANSACTIONS_PATH,
        &simulate_request(1),
    );
}

#[test]
fn a_queued_view_function_call_whose_request_ended_does_not_start() {
    let (reader, function) = reader_with_view_function();
    let request = ViewFunctionCallsRequest::default().with_view_function_calls(vec![
        ViewFunctionCallItem::default().with_fq_function_name(function),
    ]);
    assert_a_queued_simulation_whose_request_ended_does_not_start(
        reader,
        VIEW_FUNCTION_CALLS_PATH,
        &request,
    );
}

/// A simulation whose request ends while it waits for a thread of the
/// blocking pool gives its gas back at once, before a thread takes its task.
///
/// The runtime has one thread, so the server drops the handler of the ended
/// request before the client reads the answer. The `grpc-timeout` gives the
/// handler 500 ms to queue its simulation: nothing outside the server tells
/// when a task waits in the queue of the pool.
#[test]
fn a_queued_simulation_whose_request_ended_gives_its_gas_back_at_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        // The balance holds two reservations.
        let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 2 * MAX_COMPUTATION,
            }),
            dry_run: false,
            ..Default::default()
        }));
        traffic_controller.set_max_simulation_computation(MAX_COMPUTATION);
        let (open_gate, gate) = mpsc::channel();
        let executor = Arc::new(GatedExecutor::new(0, gate));
        let (handle, _reader) = start_test_server_with_traffic_controller(
            Arc::new(MockGrpcStateReader::default()),
            traffic_controller.clone(),
            Some(executor.clone()),
        )
        .await;
        let mut client = connect_client(&handle).await;
        let holding_the_thread = tokio::spawn(async move { simulate(&mut client, 1).await });
        tokio::time::timeout(
            Duration::from_secs(10),
            executor.waiting_simulation_started.notified(),
        )
        .await
        .expect("the simulation that takes the only thread of the pool must start");

        assert_eq!(
            call_with_grpc_timeout(
                handle.address(),
                SIMULATE_TRANSACTIONS_PATH,
                &simulate_request(1),
                Duration::from_millis(500)
            )
            .await,
            Code::DeadlineExceeded
        );
        let same_client = traffic_controller
            .check(&Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), &None)
            .expect("the traffic controller serves the client");
        assert!(
            matches!(same_client.reserve_simulation_gas(), Ok(Some(_))),
            "the queued simulation of the ended request still holds its gas"
        );

        open_gate.send(()).unwrap();
        assert_eq!(holding_the_thread.await.unwrap().unwrap(), [Code::Internal]);
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        assert_eq!(executor.simulations.load(Ordering::Relaxed), 1);
    });
}

/// A batch whose first items use up the client's gas balance has the later
/// items refused, without an error weight, and the client's other requests
/// are still served.
#[tokio::test]
async fn simulations_over_the_gas_limit_are_refused() {
    // Each simulation reserves 1_000 and is charged 4_000 / 10 = 400 of it,
    // so after three of them 800 of the 2_000 are left. A charge of the
    // storage cost too would take the whole 1_000 each time.
    let executor = Arc::new(SimulationExecutor::costing(4_000, 10));
    let (handle, mut client) = start_server_with_gas_limit_and_connect(
        executor,
        Some(SimulationGasLimitConfig {
            gas_per_sec: 1,
            burst_gas: 2_000,
        }),
    )
    .await;

    assert_eq!(
        simulate(&mut client, 5).await.unwrap(),
        [
            Code::Ok,
            Code::Ok,
            Code::Ok,
            Code::ResourceExhausted,
            Code::ResourceExhausted
        ]
    );
    let refusal = simulate_one_and_get_refusal(&mut client).await;
    assert_eq!(Code::from(refusal.code), Code::ResourceExhausted);
    let retry_secs: i64 = refusal
        .message
        .strip_prefix("too many simulations, retry in ")
        .and_then(|rest| {
            rest.strip_suffix("s, or earlier if your other simulations are still running")
        })
        .and_then(|secs| secs.parse().ok())
        .unwrap_or_else(|| panic!("no retry time in {:?}", refusal.message));
    // The client can read the same retry time without parsing the message.
    assert_eq!(refusal.details.len(), 1);
    let retry_info = refusal.details[0]
        .to_msg::<RetryInfo>()
        .expect("the detail is a RetryInfo");
    assert_eq!(
        retry_info.retry_delay.map(|delay| delay.seconds),
        Some(retry_secs)
    );

    // The error policy blocks the client on its first client error, so the
    // refusals must not have counted as one.
    let mut ledger = LedgerServiceClient::new(
        Channel::from_shared(format!("http://{}", handle.address()))
            .unwrap()
            .connect()
            .await
            .unwrap(),
    );
    // The mock store has no checkpoints to report, so the handler answers
    // with an internal error rather than the refusal of a blocked client.
    let status = ledger
        .get_service_info(GetServiceInfoRequest::default())
        .await
        .expect_err("the mock store has no checkpoints");
    assert_eq!(status.code(), Code::Internal, "{status:?}");
}

/// A request of a forwarder with no header is a request of the forwarder, so
/// it has the gas limit of the forwarder, and the balance of a user that the
/// forwarder names does not serve it.
#[tokio::test]
async fn a_forwarder_request_with_no_header_has_the_simulation_gas_limit_of_the_forwarder() {
    // Each simulation is charged the whole balance of its client.
    let executor = Arc::new(SimulationExecutor::costing(10 * MAX_COMPUTATION, 10));
    let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
        access_rules: AccessRules {
            forwarders: vec![Forwarder::new("127.0.0.1"), Forwarder::new("::1")],
            ..Default::default()
        },
        simulation_gas_limit: Some(SimulationGasLimitConfig {
            gas_per_sec: 1,
            burst_gas: MAX_COMPUTATION,
        }),
        dry_run: false,
        ..Default::default()
    }));
    traffic_controller.set_max_simulation_computation(MAX_COMPUTATION);
    let (handle, _reader) = start_test_server_with_traffic_controller(
        Arc::new(MockGrpcStateReader::default()),
        traffic_controller,
        Some(executor.clone()),
    )
    .await;
    let mut client = connect_client(&handle).await;

    let mut named = tonic::Request::new(simulate_request(3));
    named
        .metadata_mut()
        .insert("x-forwarded-for", "198.51.100.7".parse().unwrap());
    assert_eq!(
        item_codes(client.simulate_transactions(named).await.unwrap()),
        [Code::Ok, Code::ResourceExhausted, Code::ResourceExhausted]
    );
    // Without the header the forwarder is the client, with a balance of its
    // own: the first simulation is served, the others are over the limit.
    assert_eq!(
        simulate(&mut client, 3).await.unwrap(),
        [Code::Ok, Code::ResourceExhausted, Code::ResourceExhausted]
    );
    assert_eq!(executor.threads.lock().unwrap().len(), 2);
}

/// A simulation that panics gives back the gas it reserved, and the server
/// goes on to serve the client.
#[tokio::test]
async fn a_panicking_simulation_gives_its_gas_back() {
    // The balance holds one reservation, so a simulation that kept its gas
    // after its panic would have the next one refused for gas.
    let (_handle, mut client) = start_server_with_gas_limit_and_connect(
        Arc::new(PanickingExecutor),
        Some(SimulationGasLimitConfig {
            gas_per_sec: 1,
            burst_gas: MAX_COMPUTATION,
        }),
    )
    .await;
    assert_eq!(
        simulate(&mut client, 3).await.unwrap(),
        [Code::Internal, Code::Internal, Code::Internal]
    );
    assert_eq!(simulate(&mut client, 1).await.unwrap(), [Code::Internal]);
}

#[tokio::test]
async fn a_failed_simulation_gives_its_gas_back() {
    let executor = Arc::new(SimulationExecutor::new());
    let (_handle, mut client) = start_server_with_gas_limit_and_connect(
        executor,
        Some(SimulationGasLimitConfig {
            gas_per_sec: 1,
            burst_gas: MAX_COMPUTATION,
        }),
    )
    .await;
    assert_eq!(
        simulate(&mut client, 3).await.unwrap(),
        [Code::Internal, Code::Internal, Code::Internal]
    );
}
