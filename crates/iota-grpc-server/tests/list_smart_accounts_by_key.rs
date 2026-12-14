// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Tests for `ListSmartAccountsByKey`, against `MockGrpcStateReader`.

mod common;

use std::{collections::HashMap, sync::Arc};

use common::{
    CLIENT_MAX_MESSAGE_SIZE_BYTES_UP_TO_128_MIB, CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES,
    MockGrpcStateReader, OPERATOR_MAX_MESSAGE_SIZE_BYTES,
    OPERATOR_MAX_MESSAGE_SIZE_BYTES_BELOW_FLOOR, connect_state_client,
    connect_state_client_without_decoding_limit, start_test_server,
};
use iota_config::node::GrpcApiConfig;
use iota_grpc_server::{GrpcServerHandle, constants::MIN_MESSAGE_SIZE_BYTES};
use iota_grpc_types::v1::state_service::{
    ListSmartAccountsByKeyRequest, ListSmartAccountsByKeyResponse,
    state_service_client::StateServiceClient,
};
use iota_sdk_move_types::iota_framework::public_key::PublicKey;
use iota_sdk_types::{
    MoveStruct, ObjectId, Owner, PublicKeyExt, SignatureScheme, StructTag, TransactionDigest,
};
use iota_types::{
    crypto::get_account_private_key,
    object::{MoveStructExt, OBJECT_START_VERSION, Object},
};
use tonic::{Code, transport::Channel};

/// A random Ed25519 public key, as its raw bytes and as a Move `PublicKey`.
fn ed25519_key() -> (Vec<u8>, PublicKey) {
    let (_, private_key) = get_account_private_key();
    let bytes = private_key.public_key().as_bytes().to_vec();
    let key = PublicKey::new(SignatureScheme::Ed25519, bytes.clone()).unwrap();
    (bytes, key)
}

/// A shared `SmartAccount` object with id `account_id`.
fn smart_account(account_id: ObjectId) -> Object {
    padded_smart_account(account_id, 0)
}

/// A shared `SmartAccount` object with id `account_id`, its contents followed
/// by `padding` zero bytes.
fn padded_smart_account(account_id: ObjectId, padding: usize) -> Object {
    let mut contents = account_id.into_bytes().to_vec();
    contents.resize(contents.len() + padding, 0);
    Object::new_move(
        MoveStruct::new_from_execution_with_limit(
            "0x2::smart_account::SmartAccount"
                .parse::<StructTag>()
                .unwrap(),
            OBJECT_START_VERSION,
            contents,
            256 + u64::try_from(padding).unwrap(),
        )
        .unwrap(),
        Owner::Shared(OBJECT_START_VERSION),
        TransactionDigest::GENESIS_MARKER,
    )
}

/// A mock whose index attaches `key` to `count` accounts, all of them live
/// except those in `missing`. Returns the accounts in index order.
fn mock_with_accounts(
    key: &PublicKey,
    count: usize,
    missing: &[usize],
) -> (MockGrpcStateReader, Vec<ObjectId>) {
    let mut accounts: Vec<ObjectId> = (0..count).map(|_| ObjectId::random()).collect();
    accounts.sort();
    let objects: HashMap<_, _> = accounts
        .iter()
        .enumerate()
        .filter(|(i, _)| !missing.contains(i))
        .map(|(_, id)| (*id, smart_account(*id)))
        .collect();
    let mock = MockGrpcStateReader {
        objects,
        account_keys: accounts.iter().map(|id| (key.clone(), *id)).collect(),
        ..Default::default()
    };
    (mock, accounts)
}

fn request(public_key: &[u8]) -> ListSmartAccountsByKeyRequest {
    ListSmartAccountsByKeyRequest::default()
        .with_scheme(SignatureScheme::Ed25519.to_u8().into())
        .with_raw_bytes(public_key.to_vec())
}

fn account_ids(response: &ListSmartAccountsByKeyResponse) -> Vec<ObjectId> {
    response
        .smart_accounts
        .iter()
        .map(|account| {
            let id = &account.reference.as_ref().unwrap().object_id;
            ObjectId::from_bytes(&id.as_ref().unwrap().object_id).unwrap()
        })
        .collect()
}

async fn list(
    client: &mut StateServiceClient<Channel>,
    request: ListSmartAccountsByKeyRequest,
) -> Result<ListSmartAccountsByKeyResponse, tonic::Status> {
    client
        .list_smart_accounts_by_key(request)
        .await
        .map(|r| r.into_inner())
}

#[tokio::test]
async fn list_smart_accounts_by_key_returns_the_accounts_of_the_key_only() {
    let (bytes, key) = ed25519_key();
    let (other_bytes, _) = ed25519_key();
    let (mock, accounts) = mock_with_accounts(&key, 2, &[]);
    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let response = list(&mut client, request(&bytes)).await.unwrap();
    assert_eq!(account_ids(&response), accounts);
    assert!(response.smart_accounts.iter().all(|a| a.bcs.is_some()));
    assert_eq!(response.next_page_token, None);

    let response = list(&mut client, request(&other_bytes)).await.unwrap();
    assert!(response.smart_accounts.is_empty());
}

#[tokio::test]
async fn list_smart_accounts_by_key_paginates() {
    let (bytes, key) = ed25519_key();
    let (mock, accounts) = mock_with_accounts(&key, 3, &[]);
    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let first = list(&mut client, request(&bytes).with_page_size(2))
        .await
        .unwrap();
    assert_eq!(account_ids(&first), accounts[..2]);
    let token = first.next_page_token.expect("a second page");

    let second = list(
        &mut client,
        request(&bytes)
            .with_page_size(2)
            .with_page_token(token.clone()),
    )
    .await
    .unwrap();
    assert_eq!(account_ids(&second), accounts[2..]);
    assert_eq!(second.next_page_token, None);

    // A token from another key's listing is rejected.
    let (other_bytes, _) = ed25519_key();
    let status = list(&mut client, request(&other_bytes).with_page_token(token))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
}

#[tokio::test]
async fn list_smart_accounts_by_key_skips_missing() {
    let (bytes, key) = ed25519_key();
    let (mock, accounts) = mock_with_accounts(&key, 3, &[1]);
    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let response = list(&mut client, request(&bytes)).await.unwrap();
    assert_eq!(account_ids(&response), vec![accounts[0], accounts[2]]);
}

#[tokio::test]
async fn list_smart_accounts_by_key_rejects_bad_scheme() {
    let (bytes, _) = ed25519_key();
    let (handle, _reader) =
        start_test_server(Arc::new(MockGrpcStateReader::default()), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    for bad in [
        // No scheme.
        ListSmartAccountsByKeyRequest::default().with_raw_bytes(bytes.clone()),
        // No key.
        ListSmartAccountsByKeyRequest::default()
            .with_scheme(SignatureScheme::Ed25519.to_u8().into()),
        // A flag that names no scheme.
        request(&bytes).with_scheme(0x05),
        // A flag beyond a byte.
        request(&bytes).with_scheme(0x100),
        // A known scheme that accounts cannot use.
        request(&bytes).with_scheme(SignatureScheme::Bls12381.to_u8().into()),
        // Empty key bytes.
        request(&[]),
        // Bytes that are no Ed25519 key.
        request(&[1, 2, 3]),
    ] {
        let status = list(&mut client, bad.clone()).await.unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{bad:?}");
    }
}

#[tokio::test]
async fn list_smart_accounts_by_key_rejects_a_zero_page_size() {
    let (bytes, key) = ed25519_key();
    let (mock, _accounts) = mock_with_accounts(&key, 2, &[]);
    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let status = list(&mut client, request(&bytes).with_page_size(0))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("page_size"), "{status:?}");
}

/// The Ed25519 base point: a fixed, valid public key, as its raw bytes.
fn fixed_ed25519_key_bytes() -> Vec<u8> {
    let mut key_bytes = vec![0x66; 32];
    key_bytes[0] = 0x58;
    key_bytes
}

/// A mock whose index attaches the Ed25519 public key `key_bytes` to `count`
/// accounts with fixed ids, each followed by `padding` zero bytes.
fn padded_accounts_mock(key_bytes: &[u8], count: u8, padding: usize) -> MockGrpcStateReader {
    let key = PublicKey::new(SignatureScheme::Ed25519, key_bytes.to_vec()).unwrap();
    let accounts = common::fixed_object_ids(count);
    MockGrpcStateReader {
        objects: accounts
            .iter()
            .map(|id| (*id, padded_smart_account(*id, padding)))
            .collect(),
        account_keys: accounts.iter().map(|id| (key.clone(), *id)).collect(),
        ..Default::default()
    }
}

/// The operator's `max-message-size-bytes` bounds the response when the
/// client asks for more.
#[tokio::test]
async fn list_smart_accounts_by_key_clamps_the_message_size_to_the_operator_config() {
    let key_bytes = fixed_ed25519_key_bytes();
    // About 12 MB in total, above the operator value.
    let mock = padded_accounts_mock(&key_bytes, 60, 200_000);
    let (handle, _reader) = start_test_server(Arc::new(mock), |config| {
        config.max_message_size_bytes = OPERATOR_MAX_MESSAGE_SIZE_BYTES;
    })
    .await;
    let mut client = connect_state_client_without_decoding_limit(&handle).await;

    let response = list(
        &mut client,
        request(&key_bytes)
            .with_page_size(1000)
            .with_max_message_size_bytes(CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES),
    )
    .await
    .expect("a request above the operator value gets a smaller page, not an error");

    assert!(
        response.next_page_token.is_some(),
        "the operator value must split the accounts into pages"
    );
    common::assert_messages_sized_by_operator_value(&[response], OPERATOR_MAX_MESSAGE_SIZE_BYTES);
}

/// A page cut by the operator value stays within it with the bytes that
/// frame its accounts and with its page token.
#[tokio::test]
async fn list_smart_accounts_by_key_page_cut_by_message_size_fits_the_operator_value() {
    let key_bytes = fixed_ed25519_key_bytes();
    let request =
        request(&key_bytes).with_max_message_size_bytes(CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES);

    let (page, operator_max_message_size_bytes) =
        common::list_page_when_full_page_exceeds_operator_value(
            padded_accounts_mock(&key_bytes, 60, 200_000),
            42,
            async |server: &GrpcServerHandle, page_size| {
                list(
                    &mut connect_state_client_without_decoding_limit(server).await,
                    request.clone().with_page_size(page_size),
                )
                .await
            },
        )
        .await;

    assert!(page.next_page_token.is_some());
    common::assert_messages_sized_by_operator_value(&[page], operator_max_message_size_bytes);
}

/// Lists every page of the accounts in `padded_accounts_mock(key, 60,
/// 200_000)`, asking for `client_max_message_size_bytes`, from a server set up
/// by `config_customizer`.
async fn list_every_page_of_padded_accounts(
    config_customizer: impl FnOnce(&mut GrpcApiConfig),
    client_max_message_size_bytes: u32,
) -> Vec<ListSmartAccountsByKeyResponse> {
    let key_bytes = fixed_ed25519_key_bytes();
    let mock = padded_accounts_mock(&key_bytes, 60, 200_000);
    let (handle, _reader) = start_test_server(Arc::new(mock), config_customizer).await;
    let mut client = connect_state_client_without_decoding_limit(&handle).await;
    let request = request(&key_bytes)
        .with_page_size(1000)
        .with_max_message_size_bytes(client_max_message_size_bytes);
    common::list_every_page(&mut client, 62, async |client, page_token| {
        let mut request = request.clone();
        request.page_token = page_token;
        list(client, request).await
    })
    .await
}

/// A client value below the operator value sizes the pages, and the pages
/// list every account once.
#[tokio::test]
async fn list_smart_accounts_by_key_pages_sized_by_the_client_value_list_every_account_once() {
    let client_max_message_size_bytes = u32::try_from(MIN_MESSAGE_SIZE_BYTES).unwrap();

    let pages = list_every_page_of_padded_accounts(|_| {}, client_max_message_size_bytes).await;

    common::assert_pages_list_each_item_once_within(
        &pages,
        &common::fixed_object_ids(60),
        client_max_message_size_bytes,
    );
}

/// An operator value below the floor gives a client that asks for more pages
/// sized by the floor, and the pages list every account once.
#[tokio::test]
async fn list_smart_accounts_by_key_pages_sized_by_the_operator_value_floor_list_every_account_once()
 {
    let pages = list_every_page_of_padded_accounts(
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
