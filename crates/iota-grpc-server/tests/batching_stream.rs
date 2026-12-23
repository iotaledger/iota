// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Tests for `create_batching_stream!` macro used by `get_objects` and
//! `get_transactions` endpoints.
mod common;

use std::{collections::HashMap, sync::Arc};

use common::{
    CLIENT_MAX_MESSAGE_SIZE_BYTES_UP_TO_128_MIB, CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES,
    MockGrpcStateReader, OPERATOR_MAX_MESSAGE_SIZE_BYTES,
    OPERATOR_MAX_MESSAGE_SIZE_BYTES_BELOW_FLOOR, connect_ledger_client_without_decoding_limit,
    create_large_object, create_test_transaction, make_large_gas_coin,
};
use iota_grpc_types::{
    field::FieldMaskUtil,
    v1::{
        ledger_service::{
            GetObjectsRequest, GetObjectsResponse, GetTransactionsRequest, ObjectRequest,
            ObjectRequests, TransactionRequest, TransactionRequests,
            ledger_service_client::LedgerServiceClient,
        },
        types::ObjectReference,
    },
};
use iota_sdk_types::{
    Address, ObjectDigest, ObjectId, TransactionDigest, TransactionEffects, Version,
};
use iota_test_transaction_builder::TestTransactionBuilder;
use iota_types::{
    crypto::{AccountPrivateKey, RandomKeyPair},
    effects::TestEffectsBuilder,
    transaction::{CallArg, VerifiedTransaction},
};
use prost::Message;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A transaction and its effects, as `create_test_transaction`, but a Move
/// call with an input of `padding` bytes, so that it is larger by that much.
/// The transaction pays with gas object `[gas_id_byte; 32]`, so that each
/// `gas_id_byte` gives another digest.
fn create_padded_transaction(
    gas_id_byte: u8,
    padding: usize,
) -> (
    TransactionDigest,
    Arc<VerifiedTransaction>,
    TransactionEffects,
) {
    let (sender, key) = AccountPrivateKey::generate_with_address([1; 32]);
    let gas = iota_sdk_types::ObjectReference::new(
        ObjectId::new([gas_id_byte; 32]),
        Version::default(),
        ObjectDigest::new([0; 32]),
    );
    let tx = TestTransactionBuilder::new(sender, gas, 1000)
        .move_call(
            ObjectId::ZERO,
            "test",
            "pad",
            vec![CallArg::Pure(vec![0u8; padding])],
        )
        .build_and_sign(&key);
    let effects = TestEffectsBuilder::new(tx.data()).build();
    let digest = *tx.digest();
    (
        digest,
        Arc::new(VerifiedTransaction::new_unchecked(tx)),
        effects,
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_get_objects_batching_within_limit() {
    // Create 30 objects each ~50 KB so the total (~1.5 MB) exceeds the 1 MB
    // minimum message size and forces batching.
    const NUM_OBJECTS: usize = 30;
    const PADDING: usize = 50_000;

    let mut objects = HashMap::new();
    let mut object_ids = Vec::with_capacity(NUM_OBJECTS);
    for _ in 0..NUM_OBJECTS {
        let (id, obj) = create_large_object(PADDING);
        object_ids.push(id);
        objects.insert(id, obj);
    }

    let state_reader = Arc::new(MockGrpcStateReader {
        objects,
        ..Default::default()
    });

    let (server_handle, _) = common::start_test_server(state_reader, |config| {
        config.max_get_objects_batch_size = NUM_OBJECTS as u32;
    })
    .await;
    let addr = server_handle.address();

    // Use the raw tonic client instead of the high-level Client so we can
    // inspect individual streamed GetObjectsResponse messages and verify their
    // sizes. The high-level client reassembles them into a single response.
    let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .expect("connect");
    let mut client = LedgerServiceClient::new(channel).max_decoding_message_size(128 * 1024 * 1024);

    // Build proto request parts (reused across passes)
    let requests = ObjectRequests::default().with_requests(
        object_ids
            .iter()
            .map(|id| {
                ObjectRequest::default().with_object_ref(
                    ObjectReference::default().with_object_id(
                        iota_grpc_types::v1::types::ObjectId::default()
                            .with_object_id(id.into_bytes().to_vec()),
                    ),
                )
            })
            .collect(),
    );
    let read_mask = prost_types::FieldMask::from_str("reference,bcs");

    // --- Pass 1: one message; measure its encoded size ---
    let req = GetObjectsRequest::default()
        .with_requests(requests.clone())
        .with_read_mask(read_mask.clone())
        .with_max_message_size_bytes(128 * 1024 * 1024);
    let mut stream = client
        .get_objects(req)
        .await
        .expect("get_objects should succeed")
        .into_inner();

    let mut all_responses = Vec::new();
    while let Some(resp) = stream.message().await.expect("stream should not error") {
        all_responses.push(resp);
    }

    assert_eq!(
        all_responses.len(),
        1,
        "With a large limit everything should fit in a single response"
    );
    assert!(
        !all_responses[0].has_next,
        "Single response should have has_next = false"
    );
    let total_items: usize = all_responses.iter().map(|r| r.objects.len()).sum();
    assert_eq!(total_items, NUM_OBJECTS, "All objects should be returned");

    // The macro checks `candidate_size + HAS_NEXT_TRUE_OVERHEAD > max` for each
    // item, where HAS_NEXT_TRUE_OVERHEAD = 2 bytes. encoded_len() with
    // has_next=false does not include those 2 bytes, so the exact limit that
    // still fits everything in one batch is encoded_len() + 2.
    let exact_limit = u32::try_from(all_responses[0].encoded_len()).unwrap() + 2;
    assert!(
        exact_limit >= 1_024 * 1_024,
        "Test prerequisite: single batch ({exact_limit}) must be >= 1 MB \
         so the server does not reject the limit"
    );

    // --- Pass 2: exact limit → should still fit in one batch ---
    let req = GetObjectsRequest::default()
        .with_requests(requests.clone())
        .with_read_mask(read_mask.clone())
        .with_max_message_size_bytes(exact_limit);
    let mut stream = client
        .get_objects(req)
        .await
        .expect("get_objects should succeed")
        .into_inner();

    let mut exact_responses = Vec::new();
    while let Some(resp) = stream.message().await.expect("stream should not error") {
        exact_responses.push(resp);
    }
    assert_eq!(
        exact_responses.len(),
        1,
        "At exact limit ({exact_limit}) all objects should still fit in one batch"
    );

    // --- Pass 3: exact - 1 → must split ---
    let tight_limit = exact_limit - 1;
    let req = GetObjectsRequest::default()
        .with_requests(requests.clone())
        .with_read_mask(read_mask.clone())
        .with_max_message_size_bytes(tight_limit);
    let mut stream = client
        .get_objects(req)
        .await
        .expect("get_objects should succeed")
        .into_inner();

    let mut split_responses = Vec::new();
    while let Some(resp) = stream.message().await.expect("stream should not error") {
        split_responses.push(resp);
    }

    assert!(
        split_responses.len() > 1,
        "At limit {tight_limit} (exact-1) objects must be split, got {} batch(es)",
        split_responses.len()
    );

    // Verify has_next flags: all but last should be true
    for (i, resp) in split_responses.iter().enumerate() {
        let is_last = i == split_responses.len() - 1;
        assert_eq!(
            resp.has_next, !is_last,
            "Response {i}: has_next should be {} (is_last={is_last})",
            !is_last
        );
    }

    // All items should be present
    let split_total: usize = split_responses.iter().map(|r| r.objects.len()).sum();
    assert_eq!(split_total, NUM_OBJECTS, "All objects must be returned");

    // Every response should fit within the message size limit
    common::assert_messages_within_limit(&split_responses, tight_limit);

    server_handle.shutdown().await.expect("shutdown");
}

/// Gets 60 objects of about 200 KB each (about 12 MB in total), asking for
/// `client_max_message_size_bytes`, from a server whose `max-message-size-bytes`
/// is `operator_max_message_size_bytes`. Returns the messages of the stream,
/// which hold all the objects.
async fn get_large_objects(
    operator_max_message_size_bytes: u32,
    client_max_message_size_bytes: u32,
) -> Vec<GetObjectsResponse> {
    const NUM_OBJECTS: u8 = 60;
    const PADDING: usize = 200_000;

    let owner = Address::new([0xAA; 32]);
    let object_ids = common::fixed_object_ids(NUM_OBJECTS);
    let objects = object_ids
        .iter()
        .map(|id| (*id, make_large_gas_coin(owner, *id, 100, PADDING)))
        .collect();

    let state_reader = Arc::new(MockGrpcStateReader {
        objects,
        ..Default::default()
    });

    let (server_handle, _) = common::start_test_server(state_reader, |config| {
        config.max_get_objects_batch_size = NUM_OBJECTS.into();
        config.max_message_size_bytes = operator_max_message_size_bytes;
    })
    .await;
    let mut client = connect_ledger_client_without_decoding_limit(&server_handle).await;

    let requests = ObjectRequests::default().with_requests(
        object_ids
            .iter()
            .map(|id| {
                ObjectRequest::default().with_object_ref(
                    ObjectReference::default().with_object_id(
                        iota_grpc_types::v1::types::ObjectId::default()
                            .with_object_id(id.into_bytes().to_vec()),
                    ),
                )
            })
            .collect(),
    );
    let read_mask = prost_types::FieldMask::from_str("reference,bcs");

    let req = GetObjectsRequest::default()
        .with_requests(requests)
        .with_read_mask(read_mask)
        .with_max_message_size_bytes(client_max_message_size_bytes);
    let mut stream = client
        .get_objects(req)
        .await
        .expect(
            "the server must accept the client's request and clamp the response to the \
             operator config instead of erroring",
        )
        .into_inner();

    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.expect("stream should not error") {
        responses.push(resp);
    }
    let total_items: usize = responses.iter().map(|r| r.objects.len()).sum();
    assert_eq!(
        total_items,
        usize::from(NUM_OBJECTS),
        "all objects must still be returned"
    );

    server_handle.shutdown().await.expect("shutdown");
    responses
}

/// The operator config must bound the response size even when the client
/// asks for far more.
#[tokio::test]
async fn get_objects_message_size_clamped_by_operator_config() {
    let responses = get_large_objects(
        OPERATOR_MAX_MESSAGE_SIZE_BYTES,
        CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES,
    )
    .await;

    assert!(
        responses.len() > 1,
        "the operator cap ({OPERATOR_MAX_MESSAGE_SIZE_BYTES} bytes) must force more than one \
         response even though the client asked for {CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES}"
    );
    common::assert_messages_sized_by_operator_value(&responses, OPERATOR_MAX_MESSAGE_SIZE_BYTES);
}

/// An operator value below the floor gives a client that asks for more
/// messages sized by the floor.
#[tokio::test]
async fn get_objects_message_size_clamped_by_operator_value_floor() {
    let responses = get_large_objects(
        OPERATOR_MAX_MESSAGE_SIZE_BYTES_BELOW_FLOOR,
        CLIENT_MAX_MESSAGE_SIZE_BYTES_UP_TO_128_MIB,
    )
    .await;

    common::assert_messages_sized_by(
        &responses,
        common::operator_value_floor(),
        usize::try_from(OPERATOR_MAX_MESSAGE_SIZE_BYTES_BELOW_FLOOR).unwrap(),
    );
}

#[tokio::test]
async fn test_get_transactions_batching_within_limit() {
    // Each transaction proto (with bcs + signatures + effects) is ~1 KB.
    // 1500 transactions comfortably exceeds the 1 MB minimum message size.
    const NUM_TXS: usize = 1500;

    let mut transactions = HashMap::new();
    let mut effects_map = HashMap::new();
    let mut digests = Vec::with_capacity(NUM_TXS);

    for _ in 0..NUM_TXS {
        let (digest, tx, effects) = create_test_transaction();
        digests.push(digest);
        transactions.insert(digest, tx);
        effects_map.insert(digest, effects);
    }

    let state_reader = Arc::new(MockGrpcStateReader {
        transactions,
        effects: effects_map,
        ..Default::default()
    });

    let (server_handle, _) = common::start_test_server(state_reader, |config| {
        config.max_get_transactions_batch_size = NUM_TXS as u32;
    })
    .await;
    let addr = server_handle.address();

    // Use the raw tonic client instead of the high-level Client so we can
    // inspect individual streamed GetTransactionsResponse messages and verify
    // their sizes. The high-level client reassembles them into a single response.
    let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .expect("connect");
    let mut client = LedgerServiceClient::new(channel).max_decoding_message_size(128 * 1024 * 1024);

    // Build proto request parts (reused across passes)
    let requests = TransactionRequests::default().with_requests(
        digests
            .iter()
            .map(|d| {
                TransactionRequest::default().with_digest(
                    iota_grpc_types::v1::types::Digest::default()
                        .with_digest(d.into_bytes().to_vec()),
                )
            })
            .collect(),
    );
    let read_mask = prost_types::FieldMask::from_str("transaction,signatures,effects");

    // --- Pass 1: one message; measure its encoded size ---
    let req = GetTransactionsRequest::default()
        .with_requests(requests.clone())
        .with_read_mask(read_mask.clone())
        .with_max_message_size_bytes(128 * 1024 * 1024);
    let mut stream = client
        .get_transactions(req)
        .await
        .expect("get_transactions should succeed")
        .into_inner();

    let mut all_responses = Vec::new();
    while let Some(resp) = stream.message().await.expect("stream should not error") {
        all_responses.push(resp);
    }

    assert_eq!(
        all_responses.len(),
        1,
        "With a large limit everything should fit in a single response"
    );
    assert!(
        !all_responses[0].has_next,
        "Single response should have has_next = false"
    );
    let total_items: usize = all_responses
        .iter()
        .map(|r| r.transaction_results.len())
        .sum();
    assert_eq!(total_items, NUM_TXS, "All transactions should be returned");

    // The macro checks `candidate_size + HAS_NEXT_TRUE_OVERHEAD > max` for each
    // item, where HAS_NEXT_TRUE_OVERHEAD = 2 bytes. encoded_len() with
    // has_next=false does not include those 2 bytes, so the exact limit that
    // still fits everything in one batch is encoded_len() + 2.
    let exact_limit = u32::try_from(all_responses[0].encoded_len()).unwrap() + 2;
    assert!(
        exact_limit >= 1_024 * 1_024,
        "Test prerequisite: single batch ({exact_limit}) must be >= 1 MB \
         so the server does not reject the limit"
    );

    // --- Pass 2: exact limit → should still fit in one batch ---
    let req = GetTransactionsRequest::default()
        .with_requests(requests.clone())
        .with_read_mask(read_mask.clone())
        .with_max_message_size_bytes(exact_limit);
    let mut stream = client
        .get_transactions(req)
        .await
        .expect("get_transactions should succeed")
        .into_inner();

    let mut exact_responses = Vec::new();
    while let Some(resp) = stream.message().await.expect("stream should not error") {
        exact_responses.push(resp);
    }
    assert_eq!(
        exact_responses.len(),
        1,
        "At exact limit ({exact_limit}) all transactions should still fit in one batch"
    );

    // --- Pass 3: exact - 1 → must split ---
    let tight_limit = exact_limit - 1;
    let req = GetTransactionsRequest::default()
        .with_requests(requests.clone())
        .with_read_mask(read_mask.clone())
        .with_max_message_size_bytes(tight_limit);
    let mut stream = client
        .get_transactions(req)
        .await
        .expect("get_transactions should succeed")
        .into_inner();

    let mut split_responses = Vec::new();
    while let Some(resp) = stream.message().await.expect("stream should not error") {
        split_responses.push(resp);
    }

    assert!(
        split_responses.len() > 1,
        "At limit {tight_limit} (exact-1) transactions must be split, got {} batch(es)",
        split_responses.len()
    );

    // Verify has_next flags
    for (i, resp) in split_responses.iter().enumerate() {
        let is_last = i == split_responses.len() - 1;
        assert_eq!(
            resp.has_next, !is_last,
            "Response {i}: has_next should be {} (is_last={is_last})",
            !is_last
        );
    }

    // All items should be present
    let split_total: usize = split_responses
        .iter()
        .map(|r| r.transaction_results.len())
        .sum();
    assert_eq!(split_total, NUM_TXS, "All transactions must be returned");

    // Every response should fit within the message size limit
    common::assert_messages_within_limit(&split_responses, tight_limit);

    server_handle.shutdown().await.expect("shutdown");
}

/// The operator config must bound the response size even when the client
/// asks for far more.
#[tokio::test]
async fn get_transactions_message_size_clamped_by_operator_config() {
    // 200 transactions of about 64 KiB each (about 13 MB) exceed the 8 MiB
    // operator cap.
    const NUM_TXS: usize = 200;

    let mut transactions = HashMap::new();
    let mut effects_map = HashMap::new();
    let mut digests = Vec::with_capacity(NUM_TXS);
    for i in 1..=NUM_TXS {
        let (digest, tx, effects) = create_padded_transaction(u8::try_from(i).unwrap(), 64 * 1024);
        digests.push(digest);
        transactions.insert(digest, tx);
        effects_map.insert(digest, effects);
    }

    let state_reader = Arc::new(MockGrpcStateReader {
        transactions,
        effects: effects_map,
        ..Default::default()
    });

    let (server_handle, _) = common::start_test_server(state_reader, |config| {
        config.max_get_transactions_batch_size = NUM_TXS as u32;
        config.max_message_size_bytes = OPERATOR_MAX_MESSAGE_SIZE_BYTES;
    })
    .await;
    let mut client = connect_ledger_client_without_decoding_limit(&server_handle).await;

    let requests = TransactionRequests::default().with_requests(
        digests
            .iter()
            .map(|d| {
                TransactionRequest::default().with_digest(
                    iota_grpc_types::v1::types::Digest::default()
                        .with_digest(d.into_bytes().to_vec()),
                )
            })
            .collect(),
    );
    let read_mask = prost_types::FieldMask::from_str("transaction,signatures,effects");

    let req = GetTransactionsRequest::default()
        .with_requests(requests)
        .with_read_mask(read_mask)
        .with_max_message_size_bytes(CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES);
    let mut stream = client
        .get_transactions(req)
        .await
        .expect(
            "the server must accept the client's request and clamp the response to the \
             operator config instead of erroring",
        )
        .into_inner();

    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.expect("stream should not error") {
        responses.push(resp);
    }

    assert!(
        responses.len() > 1,
        "the operator cap ({OPERATOR_MAX_MESSAGE_SIZE_BYTES} bytes) must force more than one \
         response even though the client asked for {CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES}"
    );
    let total_items: usize = responses.iter().map(|r| r.transaction_results.len()).sum();
    assert_eq!(
        total_items, NUM_TXS,
        "all transactions must still be returned"
    );
    common::assert_messages_sized_by_operator_value(&responses, OPERATOR_MAX_MESSAGE_SIZE_BYTES);

    server_handle.shutdown().await.expect("shutdown");
}
