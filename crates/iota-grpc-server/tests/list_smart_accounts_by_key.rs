// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Tests for `ListSmartAccountsByKey`, against `MockGrpcStateReader`.

mod common;

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use common::{MockGrpcStateReader, connect_state_client, start_test_server};
use iota_grpc_types::v1::state_service::{
    ListSmartAccountsByKeyRequest, ListSmartAccountsByKeyResponse,
    state_service_client::StateServiceClient,
};
use iota_sdk_move_types::iota_framework::{
    builtin_authenticator_functions::PublicKeyFieldName, public_key::PublicKey,
};
use iota_sdk_types::{
    Address, Identifier, MoveStruct, ObjectId, Owner, PublicKeyExt, SignatureScheme, StructTag,
    TransactionDigest,
};
use iota_types::{
    account_abstraction::builtin_authenticator_functions::derive_public_key_field_id,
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
    Object::new_move(
        MoveStruct::new_from_execution_with_limit(
            "0x2::smart_account::SmartAccount"
                .parse::<StructTag>()
                .unwrap(),
            OBJECT_START_VERSION,
            account_id.into_bytes().to_vec(),
            256,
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
        // Empty key bytes.
        request(&[]),
        // Bytes that are no Ed25519 key.
        request(&[1, 2, 3]),
    ] {
        let status = list(&mut client, bad.clone()).await.unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{bad:?}");
    }
}

/// The `Field<PublicKeyFieldName, PublicKey>` object that attaches `key` to
/// `account_id`, at the on-chain-derived dynamic field id, so a reader that
/// derives the same id finds it.
fn key_field_object(account_id: ObjectId, key: &PublicKey) -> Object {
    let field_id = derive_public_key_field_id(account_id).unwrap();
    let field_type = StructTag::new_dynamic_field(
        StructTag::new_public_key_field_name(),
        StructTag::new(
            Address::FRAMEWORK,
            Identifier::from_static("public_key"),
            Identifier::from_static("PublicKey"),
            Vec::new(),
        ),
    );
    let contents = bcs::to_bytes(&(field_id, PublicKeyFieldName::default(), key.clone())).unwrap();
    Object::new_move(
        MoveStruct::new_from_execution_with_limit(field_type, OBJECT_START_VERSION, contents, 256)
            .unwrap(),
        Owner::Object(account_id),
        TransactionDigest::GENESIS_MARKER,
    )
}

/// A mock whose index lags the object store: it has indexed up to checkpoint
/// `indexed`, while the latest executed checkpoint is `latest`.
fn mock_with_lagging_index(
    account: ObjectId,
    key: &PublicKey,
    objects: HashMap<ObjectId, Object>,
    indexed: u64,
    latest: u64,
) -> MockGrpcStateReader {
    MockGrpcStateReader {
        objects,
        account_keys: vec![(key.clone(), account)],
        checkpoints: Arc::new(Mutex::new(HashSet::from([latest]))),
        indexed_checkpoint_override: Some(indexed),
        ..Default::default()
    }
}

#[tokio::test]
async fn re_check_drops_an_account_that_no_longer_holds_the_key() {
    let (bytes, key) = ed25519_key();
    let account = ObjectId::random();
    // The index lags (5 < 10) and the account's key field is gone, so the key
    // was detached since the index saw it.
    let objects = HashMap::from([(account, smart_account(account))]);
    let mock = mock_with_lagging_index(account, &key, objects, 5, 10);
    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let response = list(&mut client, request(&bytes)).await.unwrap();
    assert!(
        response.smart_accounts.is_empty(),
        "a stale index row must be dropped when the index lags"
    );
}

#[tokio::test]
async fn re_check_keeps_an_account_that_still_holds_the_key() {
    let (bytes, key) = ed25519_key();
    let account = ObjectId::random();
    // The index lags, but the account's key field still holds the key.
    let field = key_field_object(account, &key);
    let objects = HashMap::from([(account, smart_account(account)), (field.id(), field)]);
    let mock = mock_with_lagging_index(account, &key, objects, 5, 10);
    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let response = list(&mut client, request(&bytes)).await.unwrap();
    assert_eq!(account_ids(&response), vec![account]);
}

#[tokio::test]
async fn index_up_to_date_skips_the_re_check() {
    let (bytes, key) = ed25519_key();
    let account = ObjectId::random();
    // The index is current (10 == 10): no re-check, so the account is returned
    // even with no key field in the object store.
    let objects = HashMap::from([(account, smart_account(account))]);
    let mock = mock_with_lagging_index(account, &key, objects, 10, 10);
    let (handle, _reader) = start_test_server(Arc::new(mock), |_| {}).await;
    let mut client = connect_state_client(&handle).await;

    let response = list(&mut client, request(&bytes)).await.unwrap();
    assert_eq!(account_ids(&response), vec![account]);
}
