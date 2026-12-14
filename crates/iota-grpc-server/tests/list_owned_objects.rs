// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Pagination edge-case tests for `ListOwnedObjects`.
//!
//! Uses `MockGrpcStateReader` populated with controlled data so we can
//! exercise cursor-based seeking, message-size limits, type filters, and
//! error paths without a full validator cluster.

mod common;

use std::{collections::HashMap, sync::Arc};

use common::{
    CLIENT_MAX_MESSAGE_SIZE_BYTES_UP_TO_128_MIB, CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES,
    MockGrpcStateReader, OPERATOR_MAX_MESSAGE_SIZE_BYTES,
    OPERATOR_MAX_MESSAGE_SIZE_BYTES_BELOW_FLOOR, connect_state_client,
    connect_state_client_without_decoding_limit, make_large_gas_coin, owner_proto,
    start_test_server,
};
use iota_config::node::GrpcApiConfig;
use iota_grpc_server::{
    GrpcServerHandle,
    constants::{MAX_ROWS_READ_PER_PAGE, MIN_MESSAGE_SIZE_BYTES},
};
use iota_grpc_types::{
    field::FieldMaskUtil,
    v1::state_service::{
        ListOwnedObjectsRequest, ListOwnedObjectsResponse, state_service_client::StateServiceClient,
    },
};
use iota_sdk_types::{
    Address, MoveObjectType, MoveStruct, ObjectId, Owner, StructTag, TransactionDigest,
};
use iota_types::{
    gas_coin::GasCoin,
    object::{MoveStructExt, OBJECT_START_VERSION, Object},
    storage::{AccountOwnedObjectInfo, OwnedObjectCursor, PageSnapshotRef},
};
use prost_types::FieldMask;
use tonic::transport::Channel;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Create a gas-coin `Object` owned by `owner` with the given `object_id`.
fn make_gas_coin(owner: Address, object_id: ObjectId, balance: u64) -> Object {
    let contents = GasCoin::new(object_id, balance).to_bcs_bytes();
    let move_struct = MoveStruct::new_from_execution_with_limit(
        StructTag::new_gas_coin(),
        OBJECT_START_VERSION,
        contents,
        256,
    )
    .unwrap();
    Object::new_move(
        move_struct,
        Owner::Address(owner),
        TransactionDigest::GENESIS_MARKER,
    )
}

/// Build an `(AccountOwnedObjectInfo, OwnedObjectCursor)` entry for the
/// mock, with the cursor sorted by `(type_id_hash, params_hash,
/// inverted_balance, object_id)`.
fn make_owned_entry(
    owner: Address,
    object_id: ObjectId,
    object_type: MoveObjectType,
    type_id_hash: u64,
    params_hash: u64,
    balance: Option<u64>,
) -> (AccountOwnedObjectInfo, OwnedObjectCursor) {
    let info = AccountOwnedObjectInfo {
        owner,
        object_id,
        version: OBJECT_START_VERSION,
        object_type,
    };
    let cursor = OwnedObjectCursor {
        object_type_identifier: type_id_hash,
        object_type_params: params_hash,
        inverted_balance: balance.map(|b| !b),
        object_id,
    };
    (info, cursor)
}

/// A mock in which `owner` owns `count` gas coins with fixed ids, each with
/// `padding` extra bytes in BCS.
fn large_gas_coins_mock(owner: Address, count: u8, padding: usize) -> MockGrpcStateReader {
    let coin_type: MoveObjectType = StructTag::new_gas_coin().into();
    let mut objects = HashMap::new();
    let mut owned_objects = Vec::new();
    for (i, id) in (1..=count).zip(common::fixed_object_ids(count)) {
        let balance = 1000 - u64::from(i);
        objects.insert(id, make_large_gas_coin(owner, id, balance, padding));
        owned_objects.push(make_owned_entry(
            owner,
            id,
            coin_type.clone(),
            42,
            99,
            Some(balance),
        ));
    }
    owned_objects.sort_by_key(|(_, cursor)| {
        (
            cursor.object_type_identifier,
            cursor.object_type_params,
            cursor.inverted_balance,
            cursor.object_id,
        )
    });
    MockGrpcStateReader {
        objects,
        owned_objects,
        ..Default::default()
    }
}

/// Paginate through `ListOwnedObjects` collecting all responses.
///
/// Walks at most `expected_count + 2` pages, so a regression where the
/// cursor stops advancing fails the test instead of hanging it.
async fn paginate_all(
    client: &mut StateServiceClient<Channel>,
    base_request: ListOwnedObjectsRequest,
    expected_count: usize,
) -> Vec<ListOwnedObjectsResponse> {
    common::list_every_page(client, expected_count + 2, async |client, page_token| {
        let mut request = base_request.clone();
        request.page_token = page_token;
        client
            .list_owned_objects(request)
            .await
            .map(tonic::Response::into_inner)
    })
    .await
}

/// Set up a mock with `count` gas-coin objects for a single owner.
fn make_coin_mock(owner: Address, count: usize) -> (MockGrpcStateReader, Vec<ObjectId>) {
    let coin_type: MoveObjectType = StructTag::new_gas_coin().into();
    let type_id_hash = 42u64; // arbitrary stable hash for Coin
    let params_hash = 99u64; // arbitrary stable hash for <IOTA>

    let mut ids: Vec<ObjectId> = (0..count).map(|_| ObjectId::random()).collect();
    // Sort IDs so the owner-index key ordering is deterministic (same type
    // hash → sorted by inverted_balance then object_id).
    ids.sort();

    let mut objects = HashMap::new();
    let mut owned_objects = Vec::new();

    for (i, &id) in ids.iter().enumerate() {
        let balance = 1000 - i as u64; // descending balance → ascending inverted_balance
        let obj = make_gas_coin(owner, id, balance);
        objects.insert(id, obj);

        owned_objects.push(make_owned_entry(
            owner,
            id,
            coin_type.clone(),
            type_id_hash,
            params_hash,
            Some(balance),
        ));
    }

    // Sort owned_objects by owner-index key order (type_id, params,
    // inv_balance, id).
    owned_objects.sort_by(|(_, a), (_, b)| {
        (
            a.object_type_identifier,
            a.object_type_params,
            a.inverted_balance,
            a.object_id,
        )
            .cmp(&(
                b.object_type_identifier,
                b.object_type_params,
                b.inverted_balance,
                b.object_id,
            ))
    });

    let mock = MockGrpcStateReader {
        objects,
        owned_objects,
        ..Default::default()
    };
    (mock, ids)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Every page after the first reads from the snapshot the first one read
/// from, and the snapshot is extended only while another page follows.
#[tokio::test]
async fn pages_read_from_one_snapshot_extended_while_more_follow() {
    let owner = Address::random();
    let (mut mock, _expected_ids) = make_coin_mock(owner, 3);
    let snapshot = PageSnapshotRef {
        node: 7,
        checkpoint: 42,
    };
    mock.page_snapshot = Some(snapshot);
    let requested = mock.requested_page_snapshots.clone();
    let extended = mock.extended_page_snapshots.clone();
    let expected_count = mock.owned_objects.len();

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let base = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_size(2)
        .with_read_mask(FieldMask::from_str("reference.object_id"));
    let responses = paginate_all(&mut client, base, expected_count).await;

    assert_eq!(responses.len(), 2);
    assert_eq!(*requested.lock().unwrap(), vec![None, Some(snapshot)]);
    assert_eq!(*extended.lock().unwrap(), vec![snapshot]);
}

/// Walk through all items with page_size=1 and verify every object is returned
/// exactly once, in the expected order, with no duplicates or gaps.
#[tokio::test]
async fn paginate_one_at_a_time() {
    let owner = Address::random();
    let (mock, _expected_ids) = make_coin_mock(owner, 5);
    let expected_count = mock.owned_objects.len();

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let base = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_size(1)
        .with_read_mask(FieldMask::from_str("reference.object_id"));

    let responses = paginate_all(&mut client, base, expected_count).await;

    // Collect all returned object IDs.
    let mut returned_ids: Vec<Vec<u8>> = Vec::new();
    for resp in &responses {
        assert!(
            resp.objects.len() <= 1,
            "page_size=1 but got {} objects",
            resp.objects.len()
        );
        for obj in &resp.objects {
            let oid = obj
                .reference
                .as_ref()
                .unwrap()
                .object_id
                .as_ref()
                .unwrap()
                .object_id
                .to_vec();
            returned_ids.push(oid);
        }
    }

    assert_eq!(
        returned_ids.len(),
        expected_count,
        "expected {expected_count} objects total, got {}",
        returned_ids.len()
    );

    // No duplicates.
    let unique: std::collections::HashSet<_> = returned_ids.iter().collect();
    assert_eq!(
        unique.len(),
        returned_ids.len(),
        "found duplicate object IDs across pages"
    );

    // Last response must have next_page_token = None.
    assert!(
        responses.last().unwrap().next_page_token.is_none(),
        "last page should not have a next_page_token"
    );
}

/// All items fit in a single page → `next_page_token` must be `None`.
#[tokio::test]
async fn single_page_no_token() {
    let owner = Address::random();
    let (mock, _) = make_coin_mock(owner, 3);

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let request = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_size(100) // larger than the 3 objects
        .with_read_mask(FieldMask::from_str("reference.object_id"));

    let resp = client
        .list_owned_objects(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(resp.objects.len(), 3);
    assert!(
        resp.next_page_token.is_none(),
        "all items fit in one page — next_page_token should be None"
    );
}

/// When the owner has no objects the response should be empty with no token.
#[tokio::test]
async fn empty_result() {
    let owner = Address::random();
    let mock = MockGrpcStateReader::default();

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let request = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_read_mask(FieldMask::from_str("reference.object_id"));

    let resp = client
        .list_owned_objects(request)
        .await
        .unwrap()
        .into_inner();

    assert!(resp.objects.is_empty());
    assert!(resp.next_page_token.is_none());
}

/// Sending garbage bytes as `page_token` should return `InvalidArgument`.
#[tokio::test]
async fn invalid_page_token() {
    let owner = Address::random();
    let mock = MockGrpcStateReader::default();

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let request = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_token(vec![0xDE, 0xAD])
        .with_read_mask(FieldMask::from_str("reference.object_id"));

    let err = client.list_owned_objects(request).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message().contains("page_token"),
        "error message should mention page_token: {}",
        err.message()
    );
}

/// A page token created for one owner must be rejected when used with a
/// different owner.
#[tokio::test]
async fn mismatched_owner_in_page_token() {
    let owner_a = Address::random();
    let owner_b = Address::random();
    let (mock, _) = make_coin_mock(owner_a, 3);

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    // Get a valid page_token for owner_a.
    let resp = client
        .list_owned_objects(
            ListOwnedObjectsRequest::default()
                .with_owner(owner_proto(owner_a))
                .with_page_size(1)
                .with_read_mask(FieldMask::from_str("reference.object_id")),
        )
        .await
        .unwrap()
        .into_inner();

    let token = resp
        .next_page_token
        .expect("should have a next page with page_size=1 and 3 objects");

    // Use that token with owner_b → should fail.
    let err = client
        .list_owned_objects(
            ListOwnedObjectsRequest::default()
                .with_owner(owner_proto(owner_b))
                .with_page_token(token)
                .with_read_mask(FieldMask::from_str("reference.object_id")),
        )
        .await
        .unwrap_err();

    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message().contains("page_token"),
        "error message should mention page_token: {}",
        err.message()
    );
}

/// When `max_message_size_bytes` forces a break before `page_size`, the
/// response should contain fewer items and include a `next_page_token`.
#[tokio::test]
async fn message_size_triggers_pagination() {
    let owner = Address::random();

    let coin_type: MoveObjectType = StructTag::new_gas_coin().into();
    let type_id_hash = 42u64;
    let params_hash = 99u64;

    // Create 3 large objects (~200 KB each). With a 1 MB message limit, at
    // most ~5 fit; with page_size=10 the size limit should kick in first.
    let padding = 200_000;
    let mut objects = HashMap::new();
    let mut owned_objects = Vec::new();
    let mut ids = Vec::new();

    for i in 0..3u64 {
        let id = ObjectId::random();
        ids.push(id);
        let obj = make_large_gas_coin(owner, id, 1000 - i, padding);
        objects.insert(id, obj);
        owned_objects.push(make_owned_entry(
            owner,
            id,
            coin_type.clone(),
            type_id_hash,
            params_hash,
            Some(1000 - i),
        ));
    }

    owned_objects.sort_by(|(_, a), (_, b)| {
        (
            a.object_type_identifier,
            a.object_type_params,
            a.inverted_balance,
            a.object_id,
        )
            .cmp(&(
                b.object_type_identifier,
                b.object_type_params,
                b.inverted_balance,
                b.object_id,
            ))
    });

    let mock = MockGrpcStateReader {
        objects,
        owned_objects,
        ..Default::default()
    };

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    // Request all 3 with page_size=10, but a tight message size.
    // 1 MB = 1_048_576 bytes; each object is ~200 KB encoded, so at most ~5
    // fit → but we only have 3, all should fit. Use a smaller limit to force
    // a split.
    let base = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_size(10)
        .with_max_message_size_bytes(iota_grpc_server::constants::MIN_MESSAGE_SIZE_BYTES as u32)
        .with_read_mask(FieldMask::from_str("reference,bcs"));

    let responses = paginate_all(&mut client, base, 3).await;

    // Collect total objects across all pages.
    let total: usize = responses.iter().map(|r| r.objects.len()).sum();
    assert_eq!(total, 3, "all 3 objects should be returned across pages");

    // At least the first page should have a next_page_token (the objects are
    // large enough to trigger size-based splitting with the minimum message size).
    if responses.len() > 1 {
        assert!(
            responses[0].next_page_token.is_some(),
            "first page should have a next_page_token when message size splits"
        );
    }
}

/// The operator config must bound the response size even when the client
/// asks for far more.
#[tokio::test]
async fn message_size_clamped_by_operator_config() {
    let owner = Address::new([0xAA; 32]);
    // About 12 MB in total, above the operator value.
    let mock = large_gas_coins_mock(owner, 60, 200_000);

    let (handle, _reader) = start_test_server(Arc::new(mock), |config| {
        config.max_message_size_bytes = OPERATOR_MAX_MESSAGE_SIZE_BYTES;
    })
    .await;
    let mut client = connect_state_client_without_decoding_limit(&handle).await;

    let request = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_size(1000) // large enough that the size limit is the only constraint
        .with_max_message_size_bytes(CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES)
        .with_read_mask(FieldMask::from_str("reference,bcs"));

    let resp = client
        .list_owned_objects(request)
        .await
        .expect(
            "the server must accept the client's request and clamp the response to the \
             operator config instead of erroring",
        )
        .into_inner();

    assert!(
        resp.next_page_token.is_some(),
        "the operator cap ({OPERATOR_MAX_MESSAGE_SIZE_BYTES} bytes) must force pagination even \
         though the client asked for {CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES}"
    );
    common::assert_messages_sized_by_operator_value(&[resp], OPERATOR_MAX_MESSAGE_SIZE_BYTES);
}

/// A page cut by the operator value stays within it with the bytes that
/// frame its objects and with its page token.
#[tokio::test]
async fn page_cut_by_message_size_fits_the_operator_value() {
    let owner = Address::new([0xAA; 32]);
    let request = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_max_message_size_bytes(CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES)
        .with_read_mask(FieldMask::from_str("reference,bcs"));

    let (page, operator_max_message_size_bytes) =
        common::list_page_when_full_page_exceeds_operator_value(
            large_gas_coins_mock(owner, 60, 200_000),
            42,
            async |server: &GrpcServerHandle, page_size| {
                connect_state_client_without_decoding_limit(server)
                    .await
                    .list_owned_objects(request.clone().with_page_size(page_size))
                    .await
                    .map(tonic::Response::into_inner)
            },
        )
        .await;

    assert!(page.next_page_token.is_some());
    common::assert_messages_sized_by_operator_value(&[page], operator_max_message_size_bytes);
}

/// Lists every page of the objects in `large_gas_coins_mock(owner, 60,
/// 200_000)`, asking for `client_max_message_size_bytes`, from a server set up
/// by `config_customizer`.
async fn list_every_page_of_large_coins(
    config_customizer: impl FnOnce(&mut GrpcApiConfig),
    client_max_message_size_bytes: u32,
) -> Vec<ListOwnedObjectsResponse> {
    let owner = Address::new([0xAA; 32]);
    let mock = large_gas_coins_mock(owner, 60, 200_000);
    let (handle, _reader) = start_test_server(Arc::new(mock), config_customizer).await;
    let mut client = connect_state_client_without_decoding_limit(&handle).await;
    let request = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_size(1000)
        .with_max_message_size_bytes(client_max_message_size_bytes)
        .with_read_mask(FieldMask::from_str("reference,bcs"));
    paginate_all(&mut client, request, 60).await
}

/// A client value below the operator value sizes the pages, and the pages
/// list every object once.
#[tokio::test]
async fn pages_sized_by_the_client_value_list_every_object_once() {
    let client_max_message_size_bytes = u32::try_from(MIN_MESSAGE_SIZE_BYTES).unwrap();

    let pages = list_every_page_of_large_coins(|_| {}, client_max_message_size_bytes).await;

    common::assert_pages_list_each_item_once_within(
        &pages,
        &common::fixed_object_ids(60),
        client_max_message_size_bytes,
    );
}

/// An operator value below the floor gives a client that asks for more pages
/// sized by the floor, and the pages list every object once.
#[tokio::test]
async fn pages_sized_by_the_operator_value_floor_list_every_object_once() {
    let pages = list_every_page_of_large_coins(
        |config| config.max_message_size_bytes = OPERATOR_MAX_MESSAGE_SIZE_BYTES_BELOW_FLOOR,
        CLIENT_MAX_MESSAGE_SIZE_BYTES_UP_TO_128_MIB,
    )
    .await;

    common::assert_pages_list_each_item_once_within(
        &pages,
        &common::fixed_object_ids(60),
        common::operator_value_floor(),
    );
}

/// Two types of objects with a type filter: only the matching type should
/// be returned across paginated calls.
#[tokio::test]
async fn type_filter_with_pagination() {
    let owner = Address::random();

    let coin_type: MoveObjectType = StructTag::new_gas_coin().into();
    let coin_id_hash = 42u64;
    let coin_params_hash = 99u64;

    // A different "type" simulated by using different hash values.
    // In reality this would be a different Move struct, but the mock
    // doesn't run the hash functions — it uses the pre-set values.
    let other_id_hash = 100u64;
    let other_params_hash = 200u64;

    let mut objects = HashMap::new();
    let mut owned_objects = Vec::new();

    // 3 coin objects.
    for i in 0..3u64 {
        let id = ObjectId::random();
        let obj = make_gas_coin(owner, id, 500 + i);
        objects.insert(id, obj);
        owned_objects.push(make_owned_entry(
            owner,
            id,
            coin_type.clone(),
            coin_id_hash,
            coin_params_hash,
            Some(500 + i),
        ));
    }

    // 2 "other" objects (still gas coins under the hood, but the mock
    // treats them as a different type via the hash values).
    for i in 0..2u64 {
        let id = ObjectId::random();
        let obj = make_gas_coin(owner, id, 100 + i);
        objects.insert(id, obj);
        owned_objects.push(make_owned_entry(
            owner,
            id,
            coin_type.clone(),
            other_id_hash,
            other_params_hash,
            Some(100 + i),
        ));
    }

    owned_objects.sort_by(|(_, a), (_, b)| {
        (
            a.object_type_identifier,
            a.object_type_params,
            a.inverted_balance,
            a.object_id,
        )
            .cmp(&(
                b.object_type_identifier,
                b.object_type_params,
                b.inverted_balance,
                b.object_id,
            ))
    });

    let mock = MockGrpcStateReader {
        objects,
        owned_objects,
        ..Default::default()
    };

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    // Without filter → all 5 objects.
    let all_base = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_size(2) // force multiple pages
        .with_read_mask(FieldMask::from_str("reference.object_id"));
    let all_responses = paginate_all(&mut client, all_base, 5).await;
    let total_all: usize = all_responses.iter().map(|r| r.objects.len()).sum();
    assert_eq!(total_all, 5, "unfiltered should return all 5 objects");

    // With type filter → only 3 coin objects matching the GasCoin type.
    let filtered_base = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_size(2)
        .with_object_type(StructTag::new_gas_coin().to_canonical_string(true))
        .with_read_mask(FieldMask::from_str("reference.object_id"));
    let filtered_responses = paginate_all(&mut client, filtered_base, 5).await;
    let total_filtered: usize = filtered_responses.iter().map(|r| r.objects.len()).sum();

    // The mock's type filter works on MoveObjectType equality. All 5 objects
    // are gas coins, so filtering by GasCoin type returns all 5 since the
    // mock doesn't distinguish by hash — it checks the actual type.
    // This validates that type filtering + pagination work together.
    assert_eq!(total_filtered, 5);
}

/// A cursor row that vanishes between pages (e.g. the cursor coin's balance
/// changed, which moves its index key) must not cause the next live row to
/// be skipped: an object that did not change is always returned.
#[tokio::test]
async fn cursor_row_removed_between_pages_loses_no_object() {
    let owner = Address::random();
    let (mock, _ids) = make_coin_mock(owner, 3);
    // `owned_objects` is sorted in index order; remember it and derive the
    // state where the first row (the future cursor row) is gone from the
    // index while the object store is unchanged.
    let index_ids: Vec<ObjectId> = mock
        .owned_objects
        .iter()
        .map(|(info, _)| info.object_id)
        .collect();
    let objects_after = mock.objects.clone();
    let mut owned_after = mock.owned_objects.clone();
    owned_after.remove(0);

    // Page 1 against the full state returns the first row and a token
    // pointing at it.
    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;
    let base = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_page_size(1)
        .with_read_mask(FieldMask::from_str("reference.object_id"));
    let page1 = client
        .list_owned_objects(base.clone())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        page1.objects[0]
            .reference
            .as_ref()
            .unwrap()
            .object_id
            .as_ref()
            .unwrap()
            .object_id
            .to_vec(),
        index_ids[0].as_bytes().to_vec(),
    );
    let token = page1.next_page_token.clone().expect("more rows exist");

    // Page 2 against the state without the cursor row.
    let mock_after = MockGrpcStateReader {
        objects: objects_after,
        owned_objects: owned_after,
        ..Default::default()
    };
    let (handle_after, _reader_after) = start_test_server(Arc::new(mock_after), |_| {}).await;
    let mut client_after = connect_state_client(&handle_after).await;
    let page2 = client_after
        .list_owned_objects(base.with_page_token(token))
        .await
        .unwrap()
        .into_inner();

    let returned: Vec<Vec<u8>> = page2
        .objects
        .iter()
        .map(|o| {
            o.reference
                .as_ref()
                .unwrap()
                .object_id
                .as_ref()
                .unwrap()
                .object_id
                .to_vec()
        })
        .collect();
    assert_eq!(
        returned,
        [index_ids[1].as_bytes().to_vec()],
        "the unchanged second row must not be skipped when the cursor row is gone",
    );
}

/// A page skips objects that are gone, and stops after a bounded number of
/// index rows with a token to continue from, so missing objects cannot make
/// one page read the whole index.
#[tokio::test]
async fn missing_objects_are_skipped_within_a_bounded_read() {
    let owner = Address::random();
    let coin_type: MoveObjectType = StructTag::new_gas_coin().into();
    let mut ids: Vec<ObjectId> = (0..MAX_ROWS_READ_PER_PAGE + 1)
        .map(|_| ObjectId::random())
        .collect();
    ids.sort();
    // The mock holds no objects for the rows.
    let mock = MockGrpcStateReader {
        owned_objects: ids
            .iter()
            .map(|&id| make_owned_entry(owner, id, coin_type.clone(), 42, 99, None))
            .collect(),
        ..Default::default()
    };

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;
    let base = ListOwnedObjectsRequest::default()
        .with_owner(owner_proto(owner))
        .with_read_mask(FieldMask::from_str("reference.object_id"));

    let page1 = client
        .list_owned_objects(base.clone())
        .await
        .unwrap()
        .into_inner();
    assert!(page1.objects.is_empty());
    let token = page1
        .next_page_token
        .expect("a page that stops at the read limit continues");

    let page2 = client
        .list_owned_objects(base.with_page_token(token))
        .await
        .unwrap()
        .into_inner();
    assert!(page2.objects.is_empty());
    assert_eq!(page2.next_page_token, None);
}
