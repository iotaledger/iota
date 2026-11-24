// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the traffic-control layer of the gRPC server: that
//! client errors feed the error policy and that batch APIs are charged per item
//! by both the spam and error policies.
//!
//! tonic returns a unary handler error as a trailers-only response, so its
//! `grpc-status` lands in the HTTP response headers where the layer already
//! sees it. A batch API's items instead ride inside the response body (embedded
//! in a unary response or streamed lazily), so the handlers report each item to
//! the traffic controller explicitly.

mod common;

use std::{
    collections::HashMap,
    future::Future,
    net::IpAddr,
    sync::{Arc, mpsc},
    time::Duration,
};

use common::{
    GatedExecutor, MockGrpcStateReader, PendingExecutor, SIMULATE_TRANSACTIONS_PATH,
    TestCertificate, UnreachableExecutor, UserInputErrorExecutor, VIEW_FUNCTION_CALLS_PATH,
    call_execute_transactions_with_grpc_timeout, call_with_grpc_timeout, create_large_object,
    execute_transactions_request, reader_with_view_function, simulate_request, start_test_server,
    start_test_server_with, start_test_server_with_traffic_controller,
};
use futures::StreamExt;
use iota_grpc_server::{
    GrpcServerHandle,
    constants::{IOTA_SDK_GRPC_CLIENT_VERSION_MIN, X_IOTA_SDK_GRPC_CLIENT_VERSION_MIN},
};
use iota_grpc_types::{
    field::{FieldMask, FieldMaskUtil},
    v1::{
        ledger_service::{
            GetObjectsRequest, ObjectRequest, ObjectRequests,
            ledger_service_client::LedgerServiceClient,
        },
        state_service::{ListOwnedObjectsRequest, state_service_client::StateServiceClient},
        transaction_execution_service::{
            ExecuteTransactionItem, ExecuteTransactionsRequest, ViewFunctionCallItem,
            ViewFunctionCallsRequest, simulate_transaction_result,
            transaction_execution_service_client::TransactionExecutionServiceClient,
            view_function_call_result,
        },
        types::{Address as ProtoAddress, ObjectId as ProtoObjectId, ObjectReference},
    },
};
use iota_traffic_controller::TrafficController;
use iota_types::{
    traffic_control::{
        AccessRule, AccessRuleAction, AccessRules, DefaultAction, Forwarder, FreqThresholdConfig,
        PolicyConfig, PolicyType, Weight,
    },
    transaction_executor::TransactionExecutor,
};
use tonic::{Code, transport::Channel};

/// Error policy threshold for the block tests: the client is blocked once this
/// many client errors have been tallied, so the block is expected within this
/// many requests.
const ERROR_BLOCK_ATTEMPTS: u64 = 5;

/// A batch of items read under a heavy mask (`json`, one rendered field each),
/// large enough that its rendered-field count exceeds
/// [`RENDERED_FIELDS_THRESHOLD`] while its request count stays far under the
/// spam `client_threshold`.
const HEAVY_MASK_BATCH_SIZE: usize = 8;

/// Rendered-field dimension threshold for the heavy-mask test, set below
/// [`HEAVY_MASK_BATCH_SIZE`] so one such batch trips it.
const RENDERED_FIELDS_THRESHOLD: u64 = 3;

/// Spam policy threshold for the batch tests.
const SPAM_THRESHOLD: u64 = 15;
/// Items in the single batch used to prove per-item spam accounting; larger
/// than [`SPAM_THRESHOLD`] so one batch alone exceeds it.
const SPAM_BATCH_SIZE: usize = 20;
/// Probe attempts made after the oversized batch. Kept below [`SPAM_THRESHOLD`]
/// so per-request accounting (the batch plus these probes) could not reach the
/// threshold on its own — only per-item accounting can.
const SPAM_PROBE_ATTEMPTS: usize = 3;

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

/// Start a gRPC server backed by an empty mock store, wired to a traffic
/// controller running `policy_config`.
async fn server_with_policy(
    policy_config: PolicyConfig,
    executor: Option<Arc<dyn TransactionExecutor>>,
) -> GrpcServerHandle {
    let traffic_controller = Arc::new(TrafficController::init_for_test(policy_config));
    let (handle, _reader) = start_test_server_with_traffic_controller(
        Arc::new(MockGrpcStateReader::default()),
        traffic_controller,
        executor,
    )
    .await;
    handle
}

/// Connect a channel to the test server.
async fn connect(handle: &GrpcServerHandle) -> Channel {
    connect_from(handle, None).await
}

/// Connect a channel to the test server from `local_address`, or from an
/// address the system picks if it is `None`.
async fn connect_from(handle: &GrpcServerHandle, local_address: Option<IpAddr>) -> Channel {
    Channel::from_shared(format!("http://{}", handle.address()))
        .unwrap()
        .local_address(local_address)
        .connect()
        .await
        .expect("failed to connect to test gRPC server")
}

/// A `GetObjects` request for `n` distinct object lookups.
fn get_objects_batch(n: usize) -> GetObjectsRequest {
    let requests = (0..n)
        .map(|i| {
            ObjectRequest::default().with_object_ref(
                ObjectReference::default()
                    .with_object_id(ProtoObjectId::default().with_object_id(vec![i as u8; 32])),
            )
        })
        .collect();
    GetObjectsRequest::default().with_requests(ObjectRequests::default().with_requests(requests))
}

/// An `ExecuteTransactions` request carrying `n` empty (invalid) items.
fn execute_batch(n: usize) -> ExecuteTransactionsRequest {
    ExecuteTransactionsRequest::default()
        .with_transactions(vec![ExecuteTransactionItem::default(); n])
}

/// A `ViewFunctionCalls` request that calls `function` `n` times.
fn view_function_calls_batch(function: &str, n: usize) -> ViewFunctionCallsRequest {
    let item = ViewFunctionCallItem::default().with_fq_function_name(function);
    ViewFunctionCallsRequest::default().with_view_function_calls(vec![item; n])
}

/// Assert that the traffic controller blocks the client within `attempts`,
/// and that the response it answers with carries the minimum SDK client
/// version.
async fn assert_client_blocked<F, Fut, T>(attempts: usize, mut request: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, tonic::Status>>,
{
    for _ in 0..attempts {
        if let Err(status) = request().await {
            if status.code() == Code::ResourceExhausted {
                assert!(
                    status.message().contains("Too many requests"),
                    "unexpected block message: {status:?}"
                );
                assert_eq!(
                    status
                        .metadata()
                        .get(X_IOTA_SDK_GRPC_CLIENT_VERSION_MIN)
                        .and_then(|value| value.to_str().ok()),
                    Some(IOTA_SDK_GRPC_CLIENT_VERSION_MIN),
                    "blocked response without the minimum SDK client version: {status:?}"
                );
                return;
            }
        }
    }
    panic!("expected the traffic controller to block the client within {attempts} requests");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Handler errors must count towards the error policy and eventually block the
/// client. A request without the required `owner` field is rejected by the
/// handler with `InvalidArgument`, which reaches the client and feeds the error
/// policy.
#[tokio::test]
async fn handler_errors_feed_the_error_policy() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            error_policy_type: PolicyType::TestNConnIP(ERROR_BLOCK_ATTEMPTS - 1),
            dry_run: false,
            ..Default::default()
        },
        None,
    )
    .await;
    let client = StateServiceClient::new(connect(&handle).await);

    assert_client_blocked(ERROR_BLOCK_ATTEMPTS as usize, || {
        let mut client = client.clone();
        async move {
            client
                .list_owned_objects(ListOwnedObjectsRequest::default())
                .await
        }
    })
    .await;
}

/// The traffic controller finds the client address also when the client
/// connects over TLS.
#[tokio::test]
async fn handler_errors_over_tls_feed_the_error_policy() {
    let certificate = TestCertificate::new();
    let policy_config = PolicyConfig {
        connection_blocklist_ttl_sec: 120,
        error_policy_type: PolicyType::TestNConnIP(ERROR_BLOCK_ATTEMPTS - 1),
        dry_run: false,
        ..Default::default()
    };
    let (handle, _reader) = start_test_server_with(
        Arc::new(MockGrpcStateReader::default()),
        None,
        Some(Arc::new(TrafficController::init_for_test(policy_config))),
        None,
        None,
        |config| config.tls = Some(certificate.tls_config.clone()),
    )
    .await;
    let client = StateServiceClient::new(certificate.connect(handle.address()).await);

    assert_client_blocked(ERROR_BLOCK_ATTEMPTS as usize, || {
        let mut client = client.clone();
        async move {
            client
                .list_owned_objects(ListOwnedObjectsRequest::default())
                .await
        }
    })
    .await;
}

/// The traffic controller blocks a client by its own address: a client from
/// another address is still served. The server listens on 127.0.0.1, so a
/// client address that is mixed up with the server address blocks both
/// clients.
// Other systems than Linux do not send 127.0.0.2 and 127.0.0.3 to the
// loopback interface by default.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_blocked_client_does_not_block_a_client_from_another_address() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            error_policy_type: PolicyType::TestNConnIP(ERROR_BLOCK_ATTEMPTS - 1),
            dry_run: false,
            ..Default::default()
        },
        None,
    )
    .await;
    let blocked_client =
        StateServiceClient::new(connect_from(&handle, Some(IpAddr::from([127, 0, 0, 2]))).await);
    let other_client =
        StateServiceClient::new(connect_from(&handle, Some(IpAddr::from([127, 0, 0, 3]))).await);

    assert_client_blocked(ERROR_BLOCK_ATTEMPTS as usize, || {
        let mut client = blocked_client.clone();
        async move {
            client
                .list_owned_objects(ListOwnedObjectsRequest::default())
                .await
        }
    })
    .await;

    let status = other_client
        .clone()
        .list_owned_objects(ListOwnedObjectsRequest::default())
        .await
        .expect_err("a request without an owner must fail");
    assert_eq!(
        status.code(),
        Code::InvalidArgument,
        "the client from another address must reach the handler: {status:?}"
    );
}

/// A call that the server ends at its `grpc-timeout` counts as a request for
/// the spam policy: at a threshold of one, the next request of the client is
/// refused.
#[tokio::test]
async fn a_call_past_its_grpc_timeout_accrues_spam() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            spam_policy_type: PolicyType::TestNConnIP(1),
            // Error policy off, so any block is attributable to the spam policy.
            error_policy_type: PolicyType::NoOp,
            // Count every tally deterministically.
            spam_sample_rate: Weight::one(),
            dry_run: false,
            ..Default::default()
        },
        Some(Arc::new(PendingExecutor::default())),
    )
    .await;
    assert_eq!(
        call_execute_transactions_with_grpc_timeout(handle.address(), Duration::from_millis(200))
            .await,
        Code::DeadlineExceeded
    );

    let client = StateServiceClient::new(connect(&handle).await);
    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move {
            client
                .list_owned_objects(ListOwnedObjectsRequest::default())
                .await
        }
    })
    .await;
}

/// A unary call the client resets while its handler awaits counts as a request
/// for the spam policy, although the handler never answers.
#[tokio::test]
async fn a_unary_call_reset_while_its_handler_awaits_accrues_spam() {
    let policy_config = PolicyConfig {
        connection_blocklist_ttl_sec: 120,
        spam_policy_type: PolicyType::TestNConnIP(1),
        // Error policy off, so any block is attributable to the spam policy.
        error_policy_type: PolicyType::NoOp,
        // Count every tally deterministically.
        spam_sample_rate: Weight::one(),
        dry_run: false,
        ..Default::default()
    };
    let traffic_controller = Arc::new(TrafficController::init_for_test(policy_config));
    let executor = Arc::new(PendingExecutor::default());
    let (handle, _reader) = start_test_server_with_traffic_controller(
        Arc::new(MockGrpcStateReader::default()),
        traffic_controller.clone(),
        Some(executor.clone()),
    )
    .await;
    // Kept open, so the call's stream is reset while the connection stays up.
    let channel = connect(&handle).await;
    let mut client = TransactionExecutionServiceClient::new(channel.clone());
    let call = tokio::spawn(async move {
        client
            .execute_transactions(execute_transactions_request())
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), executor.started.notified())
        .await
        .expect("the handler must reach the executor");

    call.abort();

    let client = Some(IpAddr::from([127, 0, 0, 1]));
    tokio::time::timeout(Duration::from_secs(10), async {
        while traffic_controller.check(&client, &None).is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the reset call must be tallied");
    drop(channel);
}

/// A call that the server ends at its `grpc-timeout` is not a client error, so
/// it does not feed the error policy.
#[tokio::test]
async fn a_call_past_its_grpc_timeout_does_not_feed_the_error_policy() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            // Block on the first error tally, so a call past its deadline wrongly
            // fed to the error policy would block the client and fail this test.
            error_policy_type: PolicyType::TestNConnIP(1),
            dry_run: false,
            ..Default::default()
        },
        Some(Arc::new(PendingExecutor::default())),
    )
    .await;
    assert_eq!(
        call_execute_transactions_with_grpc_timeout(handle.address(), Duration::from_millis(200))
            .await,
        Code::DeadlineExceeded
    );

    StateServiceClient::new(connect(&handle).await)
        .list_owned_objects(
            ListOwnedObjectsRequest::default()
                .with_owner(ProtoAddress::default().with_address(vec![1u8; 32])),
        )
        .await
        .expect("a valid request after the call must be served");
}

/// Batch APIs embed per-item errors inside a successful gRPC response, where
/// the transport-level traffic control cannot see them. They must still feed
/// the error policy and eventually block the client.
#[tokio::test]
async fn embedded_batch_errors_feed_the_error_policy() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            error_policy_type: PolicyType::TestNConnIP(ERROR_BLOCK_ATTEMPTS - 1),
            dry_run: false,
            ..Default::default()
        },
        Some(Arc::new(UnreachableExecutor)),
    )
    .await;
    let client = TransactionExecutionServiceClient::new(connect(&handle).await);

    // An empty `ExecuteTransactionItem` fails validation, which the batch API
    // reports as a per-item error embedded in an otherwise OK response.
    assert_client_blocked(ERROR_BLOCK_ATTEMPTS as usize, || {
        let mut client = client.clone();
        async move { client.execute_transactions(execute_batch(1)).await }
    })
    .await;
}

/// As above, for the items of a simulation batch and of a view function call
/// batch whose simulations fail with a user input error. Each item counts as
/// one client error: at an error threshold of two, one batch of two items gets
/// the next request of the client refused, which one error for the whole batch
/// would not.
#[tokio::test]
async fn embedded_simulation_and_view_function_call_errors_feed_the_error_policy() {
    let policy_config = PolicyConfig {
        connection_blocklist_ttl_sec: 120,
        error_policy_type: PolicyType::TestNConnIP(2),
        dry_run: false,
        ..Default::default()
    };
    let (reader, function) = reader_with_view_function();
    let reader = Arc::new(reader);
    let start_server = || {
        start_test_server_with_traffic_controller(
            reader.clone(),
            Arc::new(TrafficController::init_for_test(policy_config.clone())),
            Some(Arc::new(UserInputErrorExecutor)),
        )
    };

    let (handle, _reader) = start_server().await;
    let client = TransactionExecutionServiceClient::new(connect(&handle).await);
    let codes = client
        .clone()
        .simulate_transactions(simulate_request(2))
        .await
        .expect("the batch is served")
        .into_inner()
        .transaction_results
        .into_iter()
        .map(|result| match result.result {
            Some(simulate_transaction_result::Result::Error(error)) => Code::from(error.code),
            _ => Code::Ok,
        })
        .collect::<Vec<_>>();
    assert_eq!(codes, [Code::InvalidArgument; 2]);
    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move { client.simulate_transactions(simulate_request(1)).await }
    })
    .await;

    let (handle, _reader) = start_server().await;
    let client = TransactionExecutionServiceClient::new(connect(&handle).await);
    let codes = client
        .clone()
        .view_function_calls(view_function_calls_batch(&function, 2))
        .await
        .expect("the batch is served")
        .into_inner()
        .call_results
        .into_iter()
        .map(|result| match result.result {
            Some(view_function_call_result::Result::Error(error)) => Code::from(error.code),
            _ => Code::Ok,
        })
        .collect::<Vec<_>>();
    assert_eq!(codes, [Code::InvalidArgument; 2]);
    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move { client.simulate_transactions(simulate_request(1)).await }
    })
    .await;
}

/// Sends a batch of four items to the method at `path`, with a `grpc-timeout`
/// that ends the request while its item number `running_item`, counted from 0,
/// runs. Each item that ended and the running item count for the spam policy,
/// one request each. The threshold is one above that count, so the next request
/// of the client is served and the request after it is refused. One charge
/// fewer would serve both requests, and one charge more would refuse both.
async fn assert_each_item_that_ran_before_a_batch_is_cut_short_accrues_spam(
    reader: MockGrpcStateReader,
    path: &str,
    batch_of_four: &impl prost::Message,
    running_item: usize,
) {
    let charges = running_item as u64 + 1;
    let (open_gate, gate) = mpsc::channel();
    let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
        connection_blocklist_ttl_sec: 120,
        spam_policy_type: PolicyType::TestNConnIP(charges + 1),
        // Error policy off, so any block is attributable to the spam policy.
        error_policy_type: PolicyType::NoOp,
        // Count every tally deterministically.
        spam_sample_rate: Weight::one(),
        dry_run: false,
        ..Default::default()
    }));
    let executor = Arc::new(GatedExecutor::new(running_item, gate));
    let (handle, _reader) = start_test_server_with_traffic_controller(
        Arc::new(reader),
        traffic_controller,
        Some(executor.clone()),
    )
    .await;
    let mut client = TransactionExecutionServiceClient::new(connect(&handle).await);

    // With the clock paused, the deadline passes only when the test moves the
    // clock, after the running item started. A paused clock does not move by
    // itself while a task of the blocking pool runs.
    const GRPC_TIMEOUT: Duration = Duration::from_secs(1);
    tokio::time::pause();
    let (code, ()) = tokio::join!(
        call_with_grpc_timeout(handle.address(), path, batch_of_four, GRPC_TIMEOUT),
        async {
            executor.waiting_simulation_started.notified().await;
            // One millisecond more, as a timer rounds its deadline up to the
            // next millisecond.
            tokio::time::advance(GRPC_TIMEOUT + Duration::from_millis(1)).await;
        },
    );
    // The simulator's tokio has no `resume`; it skips this test anyway.
    #[cfg(not(msim))]
    tokio::time::resume();
    assert_eq!(code, Code::DeadlineExceeded);
    client
        .simulate_transactions(simulate_request(1))
        .await
        .expect("the batch must be charged once for each item that ran, not more");
    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move { client.simulate_transactions(simulate_request(1)).await }
    })
    .await;
    // Ends the simulation that still waits.
    drop(open_gate);
}

/// The request ends while its third item runs: the two items that ended and
/// the running one count.
#[tokio::test]
async fn the_items_that_ran_before_a_simulation_batch_is_cut_short_accrue_spam() {
    assert_each_item_that_ran_before_a_batch_is_cut_short_accrues_spam(
        MockGrpcStateReader::default(),
        SIMULATE_TRANSACTIONS_PATH,
        &simulate_request(4),
        2,
    )
    .await;
}

#[tokio::test]
async fn the_items_that_ran_before_a_view_function_call_batch_is_cut_short_accrue_spam() {
    let (reader, function) = reader_with_view_function();
    assert_each_item_that_ran_before_a_batch_is_cut_short_accrues_spam(
        reader,
        VIEW_FUNCTION_CALLS_PATH,
        &view_function_calls_batch(&function, 4),
        2,
    )
    .await;
}

/// The request ends while its first item runs: the request counts once, not
/// once for the item and once more for the request.
#[tokio::test]
async fn a_simulation_batch_cut_short_in_its_first_item_accrues_spam_once() {
    assert_each_item_that_ran_before_a_batch_is_cut_short_accrues_spam(
        MockGrpcStateReader::default(),
        SIMULATE_TRANSACTIONS_PATH,
        &simulate_request(4),
        0,
    )
    .await;
}

#[tokio::test]
async fn a_view_function_call_batch_cut_short_in_its_first_item_accrues_spam_once() {
    let (reader, function) = reader_with_view_function();
    assert_each_item_that_ran_before_a_batch_is_cut_short_accrues_spam(
        reader,
        VIEW_FUNCTION_CALLS_PATH,
        &view_function_calls_batch(&function, 4),
        0,
    )
    .await;
}

/// As above, for a batch of simulations that the client resets while its
/// third item runs: the two items that ended and the running one count, so a
/// threshold of three blocks the client.
#[tokio::test]
async fn the_items_that_ran_before_the_client_resets_a_simulation_batch_accrue_spam() {
    let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
        connection_blocklist_ttl_sec: 120,
        spam_policy_type: PolicyType::TestNConnIP(3),
        // Error policy off, so any block is attributable to the spam policy.
        error_policy_type: PolicyType::NoOp,
        // Count every tally deterministically.
        spam_sample_rate: Weight::one(),
        dry_run: false,
        ..Default::default()
    }));
    let (open_gate, gate) = mpsc::channel();
    let executor = Arc::new(GatedExecutor::new(2, gate));
    let (handle, _reader) = start_test_server_with_traffic_controller(
        Arc::new(MockGrpcStateReader::default()),
        traffic_controller.clone(),
        Some(executor.clone()),
    )
    .await;
    // Kept open, so the call's stream is reset while the connection stays up.
    let channel = connect(&handle).await;
    let mut client = TransactionExecutionServiceClient::new(channel.clone());
    let call = tokio::spawn(async move { client.simulate_transactions(simulate_request(4)).await });
    tokio::time::timeout(
        Duration::from_secs(10),
        executor.waiting_simulation_started.notified(),
    )
    .await
    .expect("the third simulation must start");

    call.abort();

    let client = Some(IpAddr::from([127, 0, 0, 1]));
    tokio::time::timeout(Duration::from_secs(10), async {
        while traffic_controller.check(&client, &None).is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the running item must be tallied when the client resets the call");
    // Ends the simulation that still waits.
    drop(open_gate);
    drop(channel);
}

/// A batch that the handler rejects as a whole, here an empty one, is tallied
/// with its own error: at an error threshold of one, the next request of the
/// client is refused.
#[tokio::test]
async fn an_empty_simulation_or_view_function_call_batch_feeds_the_error_policy() {
    let policy_config = PolicyConfig {
        connection_blocklist_ttl_sec: 120,
        error_policy_type: PolicyType::TestNConnIP(1),
        dry_run: false,
        ..Default::default()
    };

    let handle =
        server_with_policy(policy_config.clone(), Some(Arc::new(UnreachableExecutor))).await;
    let client = TransactionExecutionServiceClient::new(connect(&handle).await);
    let status = client
        .clone()
        .simulate_transactions(simulate_request(0))
        .await
        .expect_err("an empty batch is rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move { client.simulate_transactions(simulate_request(1)).await }
    })
    .await;

    let handle = server_with_policy(policy_config, Some(Arc::new(UnreachableExecutor))).await;
    let client = TransactionExecutionServiceClient::new(connect(&handle).await);
    let status = client
        .clone()
        .view_function_calls(ViewFunctionCallsRequest::default())
        .await
        .expect_err("an empty batch is rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move { client.simulate_transactions(simulate_request(1)).await }
    })
    .await;
}

/// Each item of a batch request must count individually towards the spam
/// policy, so a client cannot dilute its request rate by batching. A single
/// batch carries more items than the threshold, so per-item accounting blocks
/// the client while per-request accounting (one tally per batch) could not.
#[tokio::test]
async fn batched_requests_accrue_spam_per_item() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            spam_policy_type: PolicyType::TestNConnIP(SPAM_THRESHOLD),
            // Error policy off, so any block is attributable to the spam policy.
            error_policy_type: PolicyType::NoOp,
            // Count every tally deterministically.
            spam_sample_rate: Weight::one(),
            dry_run: false,
            ..Default::default()
        },
        Some(Arc::new(UnreachableExecutor)),
    )
    .await;
    let mut client = TransactionExecutionServiceClient::new(connect(&handle).await);

    // One batch of empty items: each fails validation and is reported as an
    // embedded per-item error, and each counts as one request for the spam
    // policy.
    client
        .execute_transactions(execute_batch(SPAM_BATCH_SIZE))
        .await
        .expect("batch request itself should succeed");

    assert_client_blocked(SPAM_PROBE_ATTEMPTS, || {
        let mut client = client.clone();
        async move { client.execute_transactions(execute_batch(1)).await }
    })
    .await;
}

/// A streaming batch read (`get_objects`) must also count each requested item
/// individually towards the spam policy, charged from the request's item count.
#[tokio::test]
async fn batched_reads_accrue_spam_per_item() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            spam_policy_type: PolicyType::TestNConnIP(SPAM_THRESHOLD),
            // Error policy off, so any block is attributable to the spam policy.
            error_policy_type: PolicyType::NoOp,
            // Count every tally deterministically.
            spam_sample_rate: Weight::one(),
            dry_run: false,
            ..Default::default()
        },
        None,
    )
    .await;
    let mut client = LedgerServiceClient::new(connect(&handle).await);

    // One batch of object lookups: each requested item counts as one request for
    // the spam policy, tallied as the response stream is consumed. The lookups
    // miss in the mock store, which does not affect the spam count. Drain the
    // stream so all items are tallied before probing.
    let mut stream = client
        .get_objects(get_objects_batch(SPAM_BATCH_SIZE))
        .await
        .expect("batch request itself should succeed")
        .into_inner();
    while let Some(item) = stream.next().await {
        item.expect("stream item should be Ok");
    }

    assert_client_blocked(SPAM_PROBE_ATTEMPTS, || {
        let mut client = client.clone();
        async move { client.get_objects(get_objects_batch(1)).await }
    })
    .await;
}

/// A read whose mask names a layout-resolved field (`json`) charges the
/// rendered-field dimension one field per item, so a batch of
/// [`HEAVY_MASK_BATCH_SIZE`] such items trips a rendered-field threshold set
/// below it. The request count stays far under the spam `client_threshold`, so
/// the block is attributable to the rendered-field dimension alone, not the
/// request rate.
#[tokio::test]
async fn heavy_read_mask_accrues_rendered_fields() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            spam_policy_type: PolicyType::FreqThreshold(FreqThresholdConfig {
                // Far above the batch's request count, so the spam policy cannot
                // be the cause of a block.
                client_threshold: 10_000,
                rendered_fields_threshold: Some(RENDERED_FIELDS_THRESHOLD),
                burst_secs: 1,
                ..FreqThresholdConfig::default()
            }),
            // Error policy off, so any block is attributable to the spam policy.
            error_policy_type: PolicyType::NoOp,
            // Count every tally deterministically.
            spam_sample_rate: Weight::one(),
            dry_run: false,
            ..Default::default()
        },
        None,
    )
    .await;
    let mut client = LedgerServiceClient::new(connect(&handle).await);

    let request =
        get_objects_batch(HEAVY_MASK_BATCH_SIZE).with_read_mask(FieldMask::from_paths(["json"]));
    let mut stream = client
        .get_objects(request)
        .await
        .expect("batch request itself should succeed")
        .into_inner();
    while let Some(item) = stream.next().await {
        item.expect("stream item should be Ok");
    }

    assert_client_blocked(SPAM_PROBE_ATTEMPTS, || {
        let mut client = client.clone();
        async move {
            client
                .get_objects(get_objects_batch(1).with_read_mask(FieldMask::from_paths(["json"])))
                .await
        }
    })
    .await;
}

/// A stream-level error must be tallied like a unary handler error and feed
/// the error policy. Here a single item exceeds the request's message size
/// limit, so the stream's only element is an `InvalidArgument` — without the
/// tally such a request would escape traffic control entirely.
#[tokio::test]
async fn stream_errors_feed_the_error_policy() {
    // One stored object whose encoded size exceeds the 1 MiB minimum message
    // size, so it can never fit into a stream message.
    let (object_id, object) = create_large_object(2 * 1024 * 1024);
    let state_reader = Arc::new(MockGrpcStateReader {
        objects: HashMap::from([(object_id, object)]),
        ..Default::default()
    });
    let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
        connection_blocklist_ttl_sec: 120,
        error_policy_type: PolicyType::TestNConnIP(ERROR_BLOCK_ATTEMPTS - 1),
        dry_run: false,
        ..Default::default()
    }));
    let (handle, _reader) =
        start_test_server_with_traffic_controller(state_reader, traffic_controller, None).await;
    let client = LedgerServiceClient::new(connect(&handle).await);

    let request = GetObjectsRequest::default()
        .with_requests(ObjectRequests::default().with_requests(vec![
            ObjectRequest::default().with_object_ref(ObjectReference::default().with_object_id(
                ProtoObjectId::default().with_object_id(object_id.into_bytes().to_vec()),
            )),
        ]))
        .with_read_mask(prost_types::FieldMask::from_str("reference,bcs"))
        .with_max_message_size_bytes(1024 * 1024);

    assert_client_blocked(ERROR_BLOCK_ATTEMPTS as usize, || {
        let mut client = client.clone();
        let request = request.clone();
        async move {
            let mut stream = client.get_objects(request).await?.into_inner();
            // Drain the stream; its only element is the client error under
            // test, whose code differs from the block's `ResourceExhausted`.
            while let Some(item) = stream.next().await {
                item?;
            }
            Ok(())
        }
    })
    .await;
}

/// An empty read batch produces no per-item tallies, so it must be charged as
/// one request — otherwise a client could spam empty batches without ever
/// feeding the spam policy.
#[tokio::test]
async fn empty_read_batches_accrue_spam() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            spam_policy_type: PolicyType::TestNConnIP(SPAM_THRESHOLD),
            // Error policy off, so any block is attributable to the spam policy.
            error_policy_type: PolicyType::NoOp,
            // Count every tally deterministically.
            spam_sample_rate: Weight::one(),
            dry_run: false,
            ..Default::default()
        },
        None,
    )
    .await;
    let client = LedgerServiceClient::new(connect(&handle).await);

    assert_client_blocked(SPAM_THRESHOLD as usize + SPAM_PROBE_ATTEMPTS, || {
        let mut client = client.clone();
        async move {
            let mut stream = client
                .get_objects(GetObjectsRequest::default())
                .await?
                .into_inner();
            while let Some(item) = stream.next().await {
                item?;
            }
            Ok(())
        }
    })
    .await;
}

/// A read batch larger than the configured maximum is rejected. Bounding the
/// count also bounds the number of traffic tallies one batch can charge.
#[tokio::test]
async fn oversized_read_batch_is_rejected() {
    let max_batch: u32 = 5;
    let (handle, _reader) = start_test_server(Arc::new(MockGrpcStateReader::default()), |config| {
        config.max_get_objects_batch_size = max_batch;
    })
    .await;
    let mut client = LedgerServiceClient::new(connect(&handle).await);

    // At the limit: accepted (per-item lookups miss in the mock store, which is
    // reported as embedded results, not a request-level error).
    client
        .get_objects(get_objects_batch(max_batch as usize))
        .await
        .expect("batch at the limit should be accepted");

    // Over the limit: rejected with `InvalidArgument`.
    let status = client
        .get_objects(get_objects_batch(max_batch as usize + 1))
        .await
        .expect_err("batch over the limit should be rejected");
    assert_eq!(
        status.code(),
        Code::InvalidArgument,
        "unexpected error: {status:?}"
    );
}

/// Successful requests must not count towards the error policy or get blocked.
#[tokio::test]
async fn successful_requests_do_not_feed_the_error_policy() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            // Block on the first error tally, so a successful request wrongly fed
            // to the error policy would block the client and fail this test.
            error_policy_type: PolicyType::TestNConnIP(1),
            dry_run: false,
            ..Default::default()
        },
        None,
    )
    .await;
    let mut client = StateServiceClient::new(connect(&handle).await);

    let request = ListOwnedObjectsRequest::default()
        .with_owner(ProtoAddress::default().with_address(vec![1u8; 32]));
    for _ in 0..10 {
        client
            .list_owned_objects(request.clone())
            .await
            .expect("valid request should succeed");
    }
}

/// Read endpoints must not feed the error policy: a client cannot know an
/// object or transaction was pruned, so per-item read failures must not count
/// towards blocking.
#[tokio::test]
async fn read_errors_do_not_feed_the_error_policy() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            // Block on the first error tally, so a read error wrongly fed to the
            // error policy would block the client and fail this test.
            error_policy_type: PolicyType::TestNConnIP(1),
            dry_run: false,
            ..Default::default()
        },
        None,
    )
    .await;
    let mut client = LedgerServiceClient::new(connect(&handle).await);

    // Every requested object misses in the mock store, so each item is an
    // embedded per-item error. Draining the stream tallies each item; reads must
    // tally spam only, never the error policy.
    for _ in 0..5 {
        let mut stream = client
            .get_objects(get_objects_batch(3))
            .await
            .expect("read request should succeed")
            .into_inner();
        while let Some(item) = stream.next().await {
            item.expect("stream item should be Ok");
        }
    }
}

/// With the default action `deny`, the node serves only the clients that its
/// allow rules name. A request of a forwarder that arrives without the
/// `x-forwarded-for` header is a request of the forwarder, which no allow rule
/// names, so the node refuses it, and serves one that names an allowed client.
#[tokio::test]
async fn the_default_deny_refuses_a_forwarder_request_with_no_header_over_grpc() {
    const LISTED: &str = "10.0.0.7";
    let handle = server_with_policy(
        PolicyConfig {
            access_rules: AccessRules {
                rules: vec![AccessRule {
                    action: AccessRuleAction::Allow,
                    network: LISTED.to_string(),
                }],
                default: DefaultAction::Deny,
                forwarders: FORWARDERS.map(Forwarder::new).to_vec(),
                ..Default::default()
            },
            dry_run: false,
            ..Default::default()
        },
        Some(Arc::new(UnreachableExecutor)),
    )
    .await;
    let mut client = TransactionExecutionServiceClient::new(connect(&handle).await);

    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move { client.execute_transactions(execute_batch(1)).await }
    })
    .await;

    client
        .execute_transactions(with_header("x-forwarded-for", LISTED, execute_batch(1)))
        .await
        .expect("a request naming an allowed client is served");
}

/// The spam policy counts a forwarded request for the user that the
/// forwarder names, not for the forwarder. A user that breaches it is refused,
/// while the other users of the forwarder and the forwarder itself are served.
#[tokio::test]
async fn the_spam_policy_counts_a_forwarded_request_for_its_user() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            spam_policy_type: PolicyType::TestNConnIP(1),
            spam_sample_rate: Weight::one(),
            ..with_the_test_client_as_forwarder(&[])
        },
        Some(Arc::new(UnreachableExecutor)),
    )
    .await;
    let mut client = TransactionExecutionServiceClient::new(connect(&handle).await);
    let user_request = |user: &str| with_header("x-forwarded-for", user, execute_batch(1));

    client
        .execute_transactions(user_request("198.51.100.7"))
        .await
        .expect("the first request of the user is served");
    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move {
            client
                .execute_transactions(user_request("198.51.100.7"))
                .await
        }
    })
    .await;
    client
        .execute_transactions(user_request("198.51.100.8"))
        .await
        .expect("another user of the forwarder is served");
    client
        .execute_transactions(execute_batch(1))
        .await
        .expect("the forwarder itself is served");
}

/// `message` as a request that carries `value` in the header `name`.
fn with_header<T>(name: &'static str, value: &str, message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request.metadata_mut().insert(name, value.parse().unwrap());
    request
}

/// The forwarders of the forwarder tests: the test client connects from
/// loopback.
const FORWARDERS: [&str; 2] = ["127.0.0.1", "::1"];

/// A config with [`FORWARDERS`] as its forwarders and `deny` as its deny
/// rules, outside dry run.
fn with_the_test_client_as_forwarder(deny: &[&str]) -> PolicyConfig {
    PolicyConfig {
        access_rules: AccessRules {
            rules: deny
                .iter()
                .map(|network| AccessRule {
                    action: AccessRuleAction::Deny,
                    network: network.to_string(),
                })
                .collect(),
            forwarders: FORWARDERS.map(Forwarder::new).to_vec(),
            ..Default::default()
        },
        dry_run: false,
        ..Default::default()
    }
}

/// A deny rule of a user that a forwarder names refuses that user, and the
/// other users of the forwarder are served.
#[tokio::test]
async fn a_denied_user_of_a_forwarder_is_refused_and_its_other_users_are_served() {
    let handle =
        server_with_policy(with_the_test_client_as_forwarder(&["198.51.100.7"]), None).await;
    let mut client = LedgerServiceClient::new(connect(&handle).await);
    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move {
            client
                .get_objects(with_header(
                    "x-forwarded-for",
                    "198.51.100.7",
                    get_objects_batch(1),
                ))
                .await
        }
    })
    .await;
    client
        .get_objects(with_header(
            "x-forwarded-for",
            "198.51.100.8",
            get_objects_batch(1),
        ))
        .await
        .expect("another user of the forwarder is served");
}

/// A deny rule of a forwarder refuses its requests also when they name a
/// user.
#[tokio::test]
async fn a_denied_forwarder_is_refused_for_the_users_it_names() {
    let handle = server_with_policy(with_the_test_client_as_forwarder(&FORWARDERS), None).await;
    let client = LedgerServiceClient::new(connect(&handle).await);
    assert_client_blocked(1, || {
        let mut client = client.clone();
        async move {
            client
                .get_objects(with_header(
                    "x-forwarded-for",
                    "198.51.100.8",
                    get_objects_batch(1),
                ))
                .await
        }
    })
    .await;
}

/// Under dry run, the shipped default, the deny rule of a forwarder only counts
/// its refusals: the node serves the requests that name a user.
#[tokio::test]
async fn a_denied_forwarder_is_served_under_dry_run() {
    let handle = server_with_policy(
        PolicyConfig {
            dry_run: true,
            ..with_the_test_client_as_forwarder(&FORWARDERS)
        },
        None,
    )
    .await;
    let mut client = LedgerServiceClient::new(connect(&handle).await);
    client
        .get_objects(with_header(
            "x-forwarded-for",
            "198.51.100.8",
            get_objects_batch(1),
        ))
        .await
        .expect("dry run serves the request that the deny rule refuses");
}

/// The error policy charges the own requests of a forwarder as it charges any
/// client, and a request that names a user is charged to that user only. The
/// errors of a user block the user and not the forwarder. The own errors of the
/// forwarder block the forwarder, which then refuses its own requests and still
/// serves the requests that name another user.
#[tokio::test]
async fn the_error_policy_charges_the_own_requests_of_a_forwarder_and_a_named_request_its_user() {
    let handle = server_with_policy(
        PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            error_policy_type: PolicyType::TestNConnIP(ERROR_BLOCK_ATTEMPTS - 1),
            ..with_the_test_client_as_forwarder(&[])
        },
        None,
    )
    .await;
    let client = StateServiceClient::new(connect(&handle).await);
    let failing_request_of = |user: Option<&'static str>| {
        let mut client = client.clone();
        async move {
            let mut request = tonic::Request::new(ListOwnedObjectsRequest::default());
            if let Some(user) = user {
                request
                    .metadata_mut()
                    .insert("x-forwarded-for", user.parse().unwrap());
            }
            client.list_owned_objects(request).await
        }
    };

    assert_client_blocked(ERROR_BLOCK_ATTEMPTS as usize, || {
        failing_request_of(Some("198.51.100.7"))
    })
    .await;
    for request in [None, Some("198.51.100.8")] {
        let status = failing_request_of(request)
            .await
            .expect_err("the request fails in its handler");
        assert_eq!(status.code(), Code::InvalidArgument, "{request:?}");
    }

    assert_client_blocked(ERROR_BLOCK_ATTEMPTS as usize, || failing_request_of(None)).await;
    let status = failing_request_of(Some("198.51.100.9"))
        .await
        .expect_err("the request of a user fails in its handler, and is not refused");
    assert_eq!(status.code(), Code::InvalidArgument);
}
