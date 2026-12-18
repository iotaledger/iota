// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Pagination edge-case tests for `ListDynamicFields`.
//!
//! Uses `MockGrpcStateReader` populated with controlled data so we can
//! exercise cursor-based seeking without a full validator cluster.

mod common;

use std::sync::Arc;

use common::{
    CLIENT_MAX_MESSAGE_SIZE_BYTES_UP_TO_128_MIB, CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES,
    MockGrpcStateReader, OPERATOR_MAX_MESSAGE_SIZE_BYTES,
    OPERATOR_MAX_MESSAGE_SIZE_BYTES_BELOW_FLOOR, connect_state_client,
    connect_state_client_without_decoding_limit, object_id_proto, start_test_server,
};
use iota_config::node::GrpcApiConfig;
use iota_grpc_server::{
    GrpcServerHandle,
    constants::{MAX_ROWS_READ_PER_PAGE, MIN_MESSAGE_SIZE_BYTES},
};
use iota_grpc_types::{
    field::FieldMaskUtil,
    v1::state_service::{ListDynamicFieldsRequest, ListDynamicFieldsResponse},
};
use iota_sdk_move_types::iota_framework::{dynamic_field::Field, object::UID};
use iota_sdk_types::{MoveStruct, ObjectId, Owner, StructTag, TransactionDigest, TypeTag};
use iota_types::{
    iota_sdk_types_conversions::struct_tag_sdk_to_core,
    move_layout::MoveLayout as _,
    object::{MoveStructExt, OBJECT_START_VERSION, Object},
    storage::DynamicFieldKey,
};
use move_core_types::{
    annotated_value::{MoveFieldLayout, MoveStructLayout, MoveTypeLayout},
    ident_str,
};
use prost_types::FieldMask;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Extract the returned field IDs (as raw bytes) from a response.
fn returned_field_ids(resp: &ListDynamicFieldsResponse) -> Vec<Vec<u8>> {
    resp.dynamic_fields
        .iter()
        .map(|f| f.field_id.as_ref().unwrap().object_id.to_vec())
        .collect()
}

/// Set up a mock with `count` dynamic fields under a single parent.
///
/// Returns the mock and the field IDs in index key order.
fn make_field_mock(parent: ObjectId, count: usize) -> (MockGrpcStateReader, Vec<ObjectId>) {
    let mut ids: Vec<ObjectId> = (0..count).map(|_| ObjectId::random()).collect();
    // Sort IDs so they match the dynamic-field index key ordering.
    ids.sort();

    (make_field_mock_with_ids(parent, &ids), ids)
}

/// Set up a mock with dynamic fields `ids`, in index key order, under a
/// single parent.
fn make_field_mock_with_ids(parent: ObjectId, ids: &[ObjectId]) -> MockGrpcStateReader {
    MockGrpcStateReader {
        dynamic_fields: ids
            .iter()
            .map(|&id| DynamicFieldKey::new(parent, id))
            .collect(),
        ..Default::default()
    }
}

/// Set up a mock with `count` dynamic fields with fixed ids under `parent`,
/// each a `Field<u64, vector<u8>>` with a value of `value_len` bytes.
fn large_fields_mock(parent: ObjectId, count: u8, value_len: usize) -> MockGrpcStateReader {
    let field_ids = common::fixed_object_ids(count);
    let mut mock = make_field_mock_with_ids(parent, &field_ids);
    let field_type =
        StructTag::new_dynamic_field(TypeTag::U64, TypeTag::Vector(Box::new(TypeTag::U8)));
    for (name, field_id) in field_ids.iter().enumerate() {
        let contents = bcs::to_bytes(&Field {
            id: (*field_id).into(),
            name: name as u64,
            value: vec![0u8; value_len],
        })
        .unwrap();
        let move_struct = MoveStruct::new_from_execution_with_limit(
            field_type.clone(),
            OBJECT_START_VERSION,
            contents,
            u64::try_from(value_len).unwrap() + 1024,
        )
        .unwrap();
        let object = Object::new_move(
            move_struct,
            Owner::Object(parent),
            TransactionDigest::GENESIS_MARKER,
        );
        mock.objects.insert(*field_id, object);
    }
    mock.struct_layouts.insert(
        field_type.clone(),
        MoveTypeLayout::Struct(Box::new(MoveStructLayout {
            type_: struct_tag_sdk_to_core(&field_type),
            fields: vec![
                MoveFieldLayout::new(
                    ident_str!("id").to_owned(),
                    MoveTypeLayout::Struct(Box::new(UID::layout())),
                ),
                MoveFieldLayout::new(ident_str!("name").to_owned(), MoveTypeLayout::U64),
                MoveFieldLayout::new(
                    ident_str!("value").to_owned(),
                    MoveTypeLayout::Vector(Box::new(MoveTypeLayout::U8)),
                ),
            ],
        })),
    );
    mock
}

/// A request for the fields of `parent` with their values, asking for more
/// than any operator value.
fn large_fields_request(parent: ObjectId) -> ListDynamicFieldsRequest {
    ListDynamicFieldsRequest::default()
        .with_parent(object_id_proto(parent))
        .with_max_message_size_bytes(CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES)
        .with_read_mask(FieldMask::from_str("field_id,value"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Walk through all items with page_size=1 and verify every field is returned
/// exactly once, in the expected order, with no duplicates or gaps.
#[tokio::test]
async fn paginate_one_at_a_time() {
    let parent = ObjectId::random();
    let (mock, expected_ids) = make_field_mock(parent, 5);

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let base = ListDynamicFieldsRequest::default()
        .with_parent(object_id_proto(parent))
        .with_page_size(1)
        .with_read_mask(FieldMask::from_str("field_id"));

    let mut returned: Vec<Vec<u8>> = Vec::new();
    let mut page_token = None;
    // Walk at most `len + 2` pages, so a regression where the cursor stops
    // advancing fails the test instead of hanging it.
    let mut pages_left = expected_ids.len() + 2;
    loop {
        assert!(
            pages_left > 0,
            "cursor did not advance: page budget exhausted"
        );
        pages_left -= 1;
        let mut request = base.clone();
        if let Some(token) = page_token.take() {
            request = request.with_page_token(token);
        }
        let resp = client
            .list_dynamic_fields(request)
            .await
            .unwrap()
            .into_inner();

        assert!(
            resp.dynamic_fields.len() <= 1,
            "page_size=1 but got {} fields",
            resp.dynamic_fields.len()
        );
        returned.extend(returned_field_ids(&resp));

        match resp.next_page_token {
            Some(token) => page_token = Some(token),
            None => break,
        }
    }

    let expected: Vec<Vec<u8>> = expected_ids
        .iter()
        .map(|id| id.as_bytes().to_vec())
        .collect();
    assert_eq!(
        returned, expected,
        "every field must be returned exactly once, in index order",
    );
}

/// A cursor row that vanishes between pages (e.g. the field was deleted from
/// its parent) must not cause the next live row to be skipped: a field that
/// did not change is always returned.
#[tokio::test]
async fn cursor_row_removed_between_pages_loses_no_field() {
    let parent = ObjectId::random();
    let (mock, index_ids) = make_field_mock(parent, 3);
    // Derive the state where the first row (the future cursor row) is gone
    // from the index.
    let mut fields_after = mock.dynamic_fields.clone();
    fields_after.remove(0);

    // Page 1 against the full state returns the first row and a token
    // pointing at it.
    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;
    let base = ListDynamicFieldsRequest::default()
        .with_parent(object_id_proto(parent))
        .with_page_size(1)
        .with_read_mask(FieldMask::from_str("field_id"));
    let page1 = client
        .list_dynamic_fields(base.clone())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        returned_field_ids(&page1),
        [index_ids[0].as_bytes().to_vec()],
    );
    let token = page1.next_page_token.clone().expect("more rows exist");

    // Page 2 against the state without the cursor row.
    let mock_after = MockGrpcStateReader {
        dynamic_fields: fields_after,
        ..Default::default()
    };
    let (handle_after, _reader_after) = start_test_server(Arc::new(mock_after), |_| {}).await;
    let mut client_after = connect_state_client(&handle_after).await;
    let page2 = client_after
        .list_dynamic_fields(base.with_page_token(token))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(
        returned_field_ids(&page2),
        [index_ids[1].as_bytes().to_vec()],
        "the unchanged second row must not be skipped when the cursor row is gone",
    );
}

/// A page that loads field contents skips fields whose object is gone, and
/// stops after a bounded number of index rows with a token to continue from,
/// so removed fields cannot make one page read the whole index.
#[tokio::test]
async fn removed_fields_are_skipped_within_a_bounded_read() {
    let parent = ObjectId::random();
    // The mock holds no field objects, as if every field had been removed
    // since the page's snapshot was taken.
    let (mock, _) = make_field_mock(parent, MAX_ROWS_READ_PER_PAGE + 1);

    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;
    let base = ListDynamicFieldsRequest::default()
        .with_parent(object_id_proto(parent))
        .with_read_mask(FieldMask::from_str("field_id,value"));

    let page1 = client
        .list_dynamic_fields(base.clone())
        .await
        .unwrap()
        .into_inner();
    assert!(page1.dynamic_fields.is_empty());
    let token = page1
        .next_page_token
        .expect("a page that stops at the read limit continues");

    let page2 = client
        .list_dynamic_fields(base.with_page_token(token))
        .await
        .unwrap()
        .into_inner();
    assert!(page2.dynamic_fields.is_empty());
    assert_eq!(page2.next_page_token, None);
}

/// The operator config must bound the response size even when the client
/// asks for far more.
#[tokio::test]
async fn message_size_clamped_by_operator_config() {
    let parent = ObjectId::new([0xAA; 32]);
    // About 12 MB in total, above the operator value.
    let mock = large_fields_mock(parent, 60, 200_000);

    let (handle, _reader) = start_test_server(Arc::new(mock), |config| {
        config.max_message_size_bytes = OPERATOR_MAX_MESSAGE_SIZE_BYTES;
    })
    .await;
    let mut client = connect_state_client_without_decoding_limit(&handle).await;

    let resp = client
        .list_dynamic_fields(large_fields_request(parent).with_page_size(1000))
        .await
        .expect("the server must clamp the response instead of failing")
        .into_inner();

    assert!(
        resp.dynamic_fields
            .iter()
            .all(|field| field.value.is_some()),
        "the values must be loaded, or the response is too small to test the limit"
    );
    assert!(
        resp.next_page_token.is_some(),
        "the operator limit ({OPERATOR_MAX_MESSAGE_SIZE_BYTES} bytes) must split the response \
         even though the client asked for {CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES}"
    );
    common::assert_messages_sized_by_operator_value(&[resp], OPERATOR_MAX_MESSAGE_SIZE_BYTES);
}

/// A page cut by the operator value stays within it with the bytes that
/// frame its fields and with its page token.
#[tokio::test]
async fn page_cut_by_message_size_fits_the_operator_value() {
    let parent = ObjectId::new([0xAA; 32]);
    let request = large_fields_request(parent);

    let (page, operator_max_message_size_bytes) =
        common::list_page_when_full_page_exceeds_operator_value(
            large_fields_mock(parent, 60, 200_000),
            42,
            async |server: &GrpcServerHandle, page_size| {
                connect_state_client_without_decoding_limit(server)
                    .await
                    .list_dynamic_fields(request.clone().with_page_size(page_size))
                    .await
                    .map(tonic::Response::into_inner)
            },
        )
        .await;

    assert!(page.next_page_token.is_some());
    common::assert_messages_sized_by_operator_value(&[page], operator_max_message_size_bytes);
}

/// Lists every page of the fields in `large_fields_mock(parent, 60, 200_000)`,
/// asking for `client_max_message_size_bytes`, from a server set up by
/// `config_customizer`.
async fn list_every_page_of_large_fields(
    config_customizer: impl FnOnce(&mut GrpcApiConfig),
    client_max_message_size_bytes: u32,
) -> Vec<ListDynamicFieldsResponse> {
    let parent = ObjectId::new([0xAA; 32]);
    let mock = large_fields_mock(parent, 60, 200_000);
    let (handle, _reader) = start_test_server(Arc::new(mock), config_customizer).await;
    let mut client = connect_state_client_without_decoding_limit(&handle).await;
    let request = large_fields_request(parent)
        .with_page_size(1000)
        .with_max_message_size_bytes(client_max_message_size_bytes);
    common::list_every_page(&mut client, 62, async |client, page_token| {
        let mut request = request.clone();
        request.page_token = page_token;
        client
            .list_dynamic_fields(request)
            .await
            .map(tonic::Response::into_inner)
    })
    .await
}

/// A client value below the operator value sizes the pages, and the pages
/// list every field once.
#[tokio::test]
async fn pages_sized_by_the_client_value_list_every_field_once() {
    let client_max_message_size_bytes = u32::try_from(MIN_MESSAGE_SIZE_BYTES).unwrap();

    let pages = list_every_page_of_large_fields(|_| {}, client_max_message_size_bytes).await;

    common::assert_pages_list_each_item_once_within(
        &pages,
        &common::fixed_object_ids(60),
        client_max_message_size_bytes,
    );
}

/// An operator value below the floor gives a client that asks for more pages
/// sized by the floor, and the pages list every field once.
#[tokio::test]
async fn pages_sized_by_the_operator_value_floor_list_every_field_once() {
    let pages = list_every_page_of_large_fields(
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
