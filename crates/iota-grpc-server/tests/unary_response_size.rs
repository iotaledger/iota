// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The unary transaction-execution handlers check the encoded size of a
//! response before they return it.
//!
//! Without the check, the handler returns the full response, and tonic
//! rejects it only when it encodes it for sending
//! (`max_encoding_message_size`, `tonic::codec::encode::finish_encoding`). The
//! tests use the error message to tell which of the two rejected a response:
//! the message of tonic starts with "Error, encoded message length too large".

mod common;

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use common::{
    EXECUTE_TRANSACTIONS_PATH, MockGrpcStateReader, send_grpc_request_and_read_status_in_headers,
    start_test_server_with,
};
use iota_grpc_server::{GrpcServerHandle, GrpcServerMetrics};
use iota_grpc_types::{
    field::FieldMaskUtil,
    v1::{
        signatures::UserSignatures,
        transaction::Transaction as ProtoTransaction,
        transaction_execution_service::{
            ExecuteTransactionItem, ExecuteTransactionsRequest, SimulateTransactionItem,
            SimulateTransactionsRequest,
            transaction_execution_service_client::TransactionExecutionServiceClient,
        },
    },
};
use iota_metrics::test_utils::MetricsReader;
use iota_sdk_types::{
    Address, GasPayment, MoveStruct, ObjectDigest, ObjectId, ObjectReference, Owner, StructTag,
    Transaction, TransactionDigest, TransactionEffects,
};
use iota_test_transaction_builder::TestTransactionBuilder;
use iota_traffic_controller::{TrafficController, metrics::TrafficControllerMetrics};
use iota_types::{
    effects::TransactionEffectsExtForTesting as _,
    error::IotaError,
    messages_checkpoint::CheckpointSequenceNumber,
    object::{MoveStructExt as _, OBJECT_START_VERSION, Object},
    quorum_driver_types::{
        EffectsFinalityInfo, ExecuteTransactionRequestV1, ExecuteTransactionResponseV1,
        FinalizedEffects, QuorumDriverError,
    },
    traffic_control::PolicyConfig,
    transaction_executor::{SimulateTransactionResult, TransactionExecutor, VmChecks},
};
use prometheus_filtered::Registry;
use prost::Message as _;
use tonic::{Code, transport::Channel};

/// The operator `max-message-size-bytes` of the server. It is above the floor
/// of the operator value and above the size a client gets when it sets none
/// (both 4 MiB), so only the operator value can set this limit.
const MAX_MESSAGE_SIZE_BYTES: u32 = 5 * 1024 * 1024;

const SIMULATE_TRANSACTIONS_PATH: &str =
    "/iota.grpc.v1.transaction_execution_service.TransactionExecutionService/SimulateTransactions";

const OUTPUT_OBJECT_ID: ObjectId = ObjectId::new([1; 32]);
const OUTPUT_OBJECT_OWNER: Address = Address::new([2; 32]);

/// A `TransactionExecutor` whose every execution and simulation outputs one
/// object with `output_object_contents_len` bytes of contents.
struct SizedOutputObjectExecutor {
    output_object_contents_len: AtomicUsize,
    simulation_count: AtomicUsize,
}

impl SizedOutputObjectExecutor {
    fn new(output_object_contents_len: usize) -> Self {
        Self {
            output_object_contents_len: AtomicUsize::new(output_object_contents_len),
            simulation_count: AtomicUsize::new(0),
        }
    }

    fn simulation_count(&self) -> usize {
        self.simulation_count.load(Ordering::SeqCst)
    }

    fn set_output_object_contents_len(&self, output_object_contents_len: usize) {
        self.output_object_contents_len
            .store(output_object_contents_len, Ordering::SeqCst);
    }

    fn output_object(&self) -> Object {
        let contents_len = self.output_object_contents_len.load(Ordering::SeqCst);
        // A Move object's contents start with its id.
        let mut contents = OUTPUT_OBJECT_ID.into_bytes().to_vec();
        contents.resize(contents_len, 0);
        let move_struct = MoveStruct::new_from_execution_with_limit(
            StructTag::new_gas_coin(),
            OBJECT_START_VERSION,
            contents,
            u64::try_from(contents_len).unwrap(),
        )
        .unwrap();
        Object::new_move(
            move_struct,
            Owner::Address(OUTPUT_OBJECT_OWNER),
            TransactionDigest::GENESIS_MARKER,
        )
    }
}

#[async_trait::async_trait]
impl TransactionExecutor for SizedOutputObjectExecutor {
    async fn execute_transaction(
        &self,
        request: ExecuteTransactionRequestV1,
        _skip_certification: bool,
        _client_addr: Option<SocketAddr>,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        let digest = *request.transaction.digest();
        Ok(ExecuteTransactionResponseV1 {
            effects: FinalizedEffects {
                effects: TransactionEffects::new_empty_v1_for_testing(digest),
                finality_info: EffectsFinalityInfo::QuorumExecuted(0),
            },
            events: None,
            input_objects: None,
            output_objects: Some(vec![self.output_object()]),
            auxiliary_data: None,
        })
    }

    fn simulate_transaction(
        &self,
        transaction: Transaction,
        _checks: VmChecks,
    ) -> Result<SimulateTransactionResult, IotaError> {
        self.simulation_count.fetch_add(1, Ordering::SeqCst);
        let digest = transaction.digest();
        Ok(SimulateTransactionResult {
            effects: TransactionEffects::new_empty_v1_for_testing(digest),
            events: None,
            input_objects: BTreeMap::new(),
            output_objects: BTreeMap::from([(OUTPUT_OBJECT_ID, self.output_object())]),
            execution_result: Ok(Vec::new()),
            mock_gas_id: None,
            suggested_gas_price: None,
            gas_data: GasPayment {
                objects: Vec::new(),
                owner: Address::ZERO,
                price: 1,
                budget: 1,
            },
        })
    }

    async fn wait_for_checkpoint_inclusion(
        &self,
        _digests: &[TransactionDigest],
        _timeout: Duration,
    ) -> Result<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>, IotaError> {
        unreachable!("the requests do not wait for checkpoint inclusion")
    }
}

/// The BCS of a transaction with fixed addresses and objects. The executor is
/// mocked, so the transaction needs no signature.
fn transaction_bcs() -> Vec<u8> {
    let sender = Address::new([3; 32]);
    let gas = ObjectReference::new(
        ObjectId::new([4; 32]),
        OBJECT_START_VERSION,
        ObjectDigest::new([5; 32]),
    );
    let object = ObjectReference::new(
        ObjectId::new([6; 32]),
        OBJECT_START_VERSION,
        ObjectDigest::new([7; 32]),
    );
    let transaction = TestTransactionBuilder::new(sender, gas, 1000)
        .transfer(object, sender)
        .build();
    bcs::to_bytes(&transaction).expect("serialize transaction")
}

/// An `ExecuteTransactions` request with `invalid_item_count` empty items that
/// fail validation, followed by `transaction_count` copies of the transaction
/// of [`transaction_bcs`]. It asks only for the output objects.
fn execute_transactions_request(
    transaction_count: usize,
    invalid_item_count: usize,
) -> ExecuteTransactionsRequest {
    let item = ExecuteTransactionItem::default()
        .with_transaction(ProtoTransaction::default().with_bcs(transaction_bcs()))
        .with_signatures(UserSignatures::default());
    ExecuteTransactionsRequest::default()
        .with_transactions(
            [
                vec![ExecuteTransactionItem::default(); invalid_item_count],
                vec![item; transaction_count],
            ]
            .concat(),
        )
        .with_read_mask(prost_types::FieldMask::from_str("output_objects.bcs"))
}

/// Like [`execute_transactions_request`], for `SimulateTransactions`.
fn simulate_transactions_request(
    transaction_count: usize,
    invalid_item_count: usize,
) -> SimulateTransactionsRequest {
    let item = SimulateTransactionItem::default()
        .with_transaction(ProtoTransaction::default().with_bcs(transaction_bcs()));
    SimulateTransactionsRequest::default()
        .with_transactions(
            [
                vec![SimulateTransactionItem::default(); invalid_item_count],
                vec![item; transaction_count],
            ]
            .concat(),
        )
        .with_read_mask(prost_types::FieldMask::from_str(
            "executed_transaction.output_objects.bcs",
        ))
}

/// A method of the transaction execution service that returns the output
/// objects of the transactions it gets.
#[derive(Clone, Copy)]
enum Method {
    ExecuteTransactions,
    SimulateTransactions,
}

impl Method {
    /// The end of the handler's size error message for this method.
    fn size_error_suffix(self) -> &'static str {
        match self {
            Self::ExecuteTransactions => "; the transactions may have been executed",
            Self::SimulateTransactions => "",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::ExecuteTransactions => EXECUTE_TRANSACTIONS_PATH,
            Self::SimulateTransactions => SIMULATE_TRANSACTIONS_PATH,
        }
    }

    /// Calls the method with the request of [`execute_transactions_request`]
    /// or [`simulate_transactions_request`]. Returns the encoded size of the
    /// response.
    async fn call(
        self,
        client: &mut TransactionExecutionServiceClient<Channel>,
        transaction_count: usize,
        invalid_item_count: usize,
    ) -> Result<usize, tonic::Status> {
        match self {
            Self::ExecuteTransactions => {
                let request = execute_transactions_request(transaction_count, invalid_item_count);
                let response = client.execute_transactions(request).await?;
                Ok(response.get_ref().encoded_len())
            }
            Self::SimulateTransactions => {
                let request = simulate_transactions_request(transaction_count, invalid_item_count);
                let response = client.simulate_transactions(request).await?;
                Ok(response.get_ref().encoded_len())
            }
        }
    }

    /// Calls the method with one transaction over a new HTTP/2 connection that
    /// `connection` configures. Returns the gRPC status in the response
    /// headers, without reading the response body.
    async fn call_and_read_status_in_headers(
        self,
        address: SocketAddr,
        connection: &hyper::client::conn::http2::Builder<hyper_util::rt::TokioExecutor>,
    ) -> Option<tonic::Status> {
        match self {
            Self::ExecuteTransactions => {
                send_grpc_request_and_read_status_in_headers(
                    address,
                    connection,
                    self.path(),
                    &[],
                    &execute_transactions_request(1, 0),
                )
                .await
            }
            Self::SimulateTransactions => {
                send_grpc_request_and_read_status_in_headers(
                    address,
                    connection,
                    self.path(),
                    &[],
                    &simulate_transactions_request(1, 0),
                )
                .await
            }
        }
    }
}

/// A server with a [`SizedOutputObjectExecutor`], and a client that accepts a
/// response of any size.
struct TestServer {
    handle: GrpcServerHandle,
    client: TransactionExecutionServiceClient<Channel>,
    metrics: MetricsReader,
}

impl TestServer {
    async fn start(
        executor: Arc<SizedOutputObjectExecutor>,
        operator_max_message_size_bytes: u32,
        traffic_controller: Option<Arc<TrafficController>>,
    ) -> Self {
        let registry = Registry::new();
        let (handle, _reader) = start_test_server_with(
            Arc::new(MockGrpcStateReader::default()),
            Some(executor),
            traffic_controller,
            None,
            Some(GrpcServerMetrics::new(&registry)),
            None,
            |config| config.max_message_size_bytes = operator_max_message_size_bytes,
        )
        .await;
        let channel = Channel::from_shared(format!("http://{}", handle.address()))
            .unwrap()
            .connect()
            .await
            .expect("connect");
        Self {
            handle,
            client: TransactionExecutionServiceClient::new(channel)
                .max_decoding_message_size(usize::MAX),
            metrics: MetricsReader::new(&registry).with_prefix("node_grpc"),
        }
    }

    /// The number of calls of `method` that the metrics of the server count
    /// with the status `status`.
    fn calls_with_status(&self, method: Method, status: &str) -> f64 {
        self.metrics
            .value("requests", &[("method", method.path()), ("status", status)])
    }
}

/// Asserts that the handler rejected the response for its size, with its own
/// message and the limit of the server.
fn assert_rejected_by_the_handler(method: Method, status: &tonic::Status) {
    assert_eq!(
        status.code(),
        Code::OutOfRange,
        "unexpected error: {status:?}"
    );
    assert!(
        status.message().ends_with(&format!(
            "exceeds max message size ({MAX_MESSAGE_SIZE_BYTES} bytes){}",
            method.size_error_suffix()
        )),
        "expected the size-limit message of the handler, got: {status:?}"
    );
}

/// A response of exactly the limit reaches the client. A response one byte
/// larger is rejected by the handler, and the metrics count the call as
/// `OutOfRange`.
async fn assert_response_of_the_limit_reaches_the_client_and_one_byte_more_is_rejected(
    method: Method,
) {
    let limit = usize::try_from(MAX_MESSAGE_SIZE_BYTES).unwrap();
    // Above 2 MiB, so that the length prefixes in the response have the same
    // size as at the limit.
    let calibration_contents_len = 2 * 1024 * 1024 + 256 * 1024;
    let executor = Arc::new(SizedOutputObjectExecutor::new(calibration_contents_len));
    let mut server = TestServer::start(executor.clone(), MAX_MESSAGE_SIZE_BYTES, None).await;

    let calibration_response_len = method
        .call(&mut server.client, 1, 0)
        .await
        .expect("a response under the limit must reach the client");
    let contents_len_at_the_limit = calibration_contents_len + (limit - calibration_response_len);

    executor.set_output_object_contents_len(contents_len_at_the_limit);
    let response_len = method
        .call(&mut server.client, 1, 0)
        .await
        .expect("a response of exactly the limit must reach the client");
    assert_eq!(response_len, limit);

    executor.set_output_object_contents_len(contents_len_at_the_limit + 1);
    let status = method
        .call(&mut server.client, 1, 0)
        .await
        .expect_err("a response one byte over the limit must be rejected");
    assert_rejected_by_the_handler(method, &status);
    assert!(
        status
            .message()
            .starts_with(&format!("response size ({} bytes) ", limit + 1)),
        "unexpected size in the message: {status:?}"
    );
    assert_eq!(
        (
            server.calls_with_status(method, "Ok"),
            server.calls_with_status(method, "OutOfRange")
        ),
        (2.0, 1.0),
        "(Ok, OutOfRange)"
    );
}

#[tokio::test]
async fn execute_response_of_the_limit_reaches_the_client_and_one_byte_more_is_rejected() {
    assert_response_of_the_limit_reaches_the_client_and_one_byte_more_is_rejected(
        Method::ExecuteTransactions,
    )
    .await;
}

#[tokio::test]
async fn simulate_response_of_the_limit_reaches_the_client_and_one_byte_more_is_rejected() {
    assert_response_of_the_limit_reaches_the_client_and_one_byte_more_is_rejected(
        Method::SimulateTransactions,
    )
    .await;
}

/// The server raises an operator value below the floor to the floor (4 MiB),
/// so a response between the operator value and the floor reaches the client.
async fn assert_response_above_an_operator_value_below_the_floor_reaches_the_client(
    method: Method,
) {
    const OPERATOR_MAX_MESSAGE_SIZE_BELOW_THE_FLOOR_BYTES: u32 = 1024 * 1024;
    let executor = Arc::new(SizedOutputObjectExecutor::new(3 * 1024 * 1024));
    let mut server = TestServer::start(
        executor,
        OPERATOR_MAX_MESSAGE_SIZE_BELOW_THE_FLOOR_BYTES,
        None,
    )
    .await;

    let response_len = method
        .call(&mut server.client, 1, 0)
        .await
        .expect("a response under the floor must reach the client");
    assert!(
        response_len > usize::try_from(OPERATOR_MAX_MESSAGE_SIZE_BELOW_THE_FLOOR_BYTES).unwrap(),
        "the response of {response_len} bytes must be larger than the operator value"
    );
}

#[tokio::test]
async fn execute_response_above_an_operator_value_below_the_floor_reaches_the_client() {
    assert_response_above_an_operator_value_below_the_floor_reaches_the_client(
        Method::ExecuteTransactions,
    )
    .await;
}

#[tokio::test]
async fn simulate_response_above_an_operator_value_below_the_floor_reaches_the_client() {
    assert_response_above_an_operator_value_below_the_floor_reaches_the_client(
        Method::SimulateTransactions,
    )
    .await;
}

/// The handler tallies each item of a response that it rejects for its size:
/// the items are already processed. Each item counts as one request, and an
/// item that fails validation feeds the error policy.
async fn assert_each_item_of_an_oversized_response_is_tallied(method: Method) {
    let traffic_controller_metrics = Arc::new(TrafficControllerMetrics::new_for_tests());
    let traffic_controller = Arc::new(TrafficController::init(
        PolicyConfig::default(),
        traffic_controller_metrics.clone(),
    ));
    // Two output objects of 3 MiB are together over the limit.
    let executor = Arc::new(SizedOutputObjectExecutor::new(3 * 1024 * 1024));
    let mut server =
        TestServer::start(executor, MAX_MESSAGE_SIZE_BYTES, Some(traffic_controller)).await;

    let status = method
        .call(&mut server.client, 2, 1)
        .await
        .expect_err("the response is over the limit");
    assert_rejected_by_the_handler(method, &status);
    assert_eq!(
        (
            traffic_controller_metrics.tallies.get(),
            traffic_controller_metrics
                .tally_error_types
                .with_label_values(&["InvalidArgument"])
                .get()
        ),
        (3, 1),
        "(tallies, InvalidArgument tallies)"
    );
}

#[tokio::test]
async fn each_item_of_an_oversized_execute_response_is_tallied() {
    assert_each_item_of_an_oversized_response_is_tallied(Method::ExecuteTransactions).await;
}

#[tokio::test]
async fn each_item_of_an_oversized_simulate_response_is_tallied() {
    assert_each_item_of_an_oversized_response_is_tallied(Method::SimulateTransactions).await;
}

/// A `SimulateTransactions` batch stops once its results are over the limit.
#[tokio::test]
async fn a_simulate_batch_stops_once_its_results_are_over_the_limit() {
    // Two output objects of 3 MiB are together over the limit.
    let executor = Arc::new(SizedOutputObjectExecutor::new(3 * 1024 * 1024));
    let mut server = TestServer::start(executor.clone(), MAX_MESSAGE_SIZE_BYTES, None).await;

    let status = Method::SimulateTransactions
        .call(&mut server.client, 4, 0)
        .await
        .expect_err("the response is over the limit");
    assert_rejected_by_the_handler(Method::SimulateTransactions, &status);
    assert_eq!(executor.simulation_count(), 2);
}

/// The size error comes in the response headers, which need no flow-control
/// window: the client sets its HTTP/2 stream window to zero.
async fn assert_the_size_error_comes_in_the_response_headers(method: Method) {
    let executor = Arc::new(SizedOutputObjectExecutor::new(6 * 1024 * 1024));
    let server = TestServer::start(executor, MAX_MESSAGE_SIZE_BYTES, None).await;
    let mut connection =
        hyper::client::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new());
    connection.initial_stream_window_size(0);

    let status = method
        .call_and_read_status_in_headers(server.handle.address(), &connection)
        .await
        .expect("the response headers must carry the gRPC status");
    assert_rejected_by_the_handler(method, &status);
}

#[tokio::test]
async fn the_execute_size_error_comes_in_the_response_headers() {
    assert_the_size_error_comes_in_the_response_headers(Method::ExecuteTransactions).await;
}

#[tokio::test]
async fn the_simulate_size_error_comes_in_the_response_headers() {
    assert_the_size_error_comes_in_the_response_headers(Method::SimulateTransactions).await;
}
