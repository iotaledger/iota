// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Shared test utilities for iota-grpc-server integration tests.
//! Not every test binary uses every item.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use http_body_util::Full;
use iota_config::{
    local_ip_utils,
    node::{GrpcApiConfig, TlsConfig},
};
use iota_grpc_server::{
    GrpcReader, GrpcServerHandle, constants::DEFAULT_MAX_MESSAGE_SIZE_BYTES, start_grpc_server,
};
use iota_grpc_types::v1::{
    bcs::BcsData,
    dynamic_field::DynamicField,
    ledger_service::ledger_service_client::LedgerServiceClient,
    move_package_service::move_package_service_client::MovePackageServiceClient,
    object::Object as ProtoObject,
    signatures::UserSignatures,
    state_service::{
        ListDynamicFieldsResponse, ListOwnedObjectsResponse, ListSmartAccountsByKeyResponse,
        state_service_client::StateServiceClient,
    },
    transaction::Transaction as ProtoTransaction,
    transaction_execution_service::{ExecuteTransactionItem, ExecuteTransactionsRequest},
    types::{Address as ProtoAddress, ObjectId as ProtoObjectId},
};
use iota_node_storage::{GrpcStateReader, TransactionKeyValueStoreTrait};
use iota_sdk_types::{
    Address, CheckpointContents, CheckpointContentsDigest, CheckpointDigest, CheckpointSummary,
    Event, Identifier, MoveStruct, ObjectId, Owner, StructTag, Transaction, TransactionDigest,
    TransactionEffects, TransactionEvents, Version,
};
use iota_test_transaction_builder::TestTransactionBuilder;
use iota_types::{
    base_types::random_object_ref,
    crypto::{AccountPrivateKey, AuthorityStrongQuorumSignInfo, get_key_pair},
    effects::{TestEffectsBuilder, TransactionEffectsAPI as _, TransactionEffectsExt as _},
    error::IotaError,
    full_checkpoint_content::{CheckpointData, CheckpointTransaction},
    gas_coin::GasCoin,
    messages_checkpoint::{
        CertifiedCheckpointSummary, CheckpointContentsExt, CheckpointSequenceNumber,
        VerifiedCheckpoint,
    },
    object::{MoveStructExt, OBJECT_START_VERSION, Object},
    quorum_driver_types::{
        ExecuteTransactionRequestV1, ExecuteTransactionResponseV1, QuorumDriverError,
    },
    storage::{
        ObjectKey, error::Result as StorageResult, get_transaction_input_objects,
        get_transaction_output_objects,
    },
    traffic_control::ClientIdSource,
    transaction::VerifiedTransaction,
    transaction_executor::{SimulateTransactionResult, TransactionExecutor, VmChecks},
};
use tonic::transport::{Certificate, Channel, ClientTlsConfig};

// ---------------------------------------------------------------------------
// Stream invariant helpers
// ---------------------------------------------------------------------------

/// Assert that every message in `messages` has an encoded size within `limit`
/// bytes.  Used by the chunking tests to enforce the per-message size invariant
/// that `create_batching_stream!` and the checkpoint streaming pipeline must
/// uphold.
pub fn assert_messages_within_limit<M: prost::Message>(messages: &[M], limit: u32) {
    let limit_usize = usize::try_from(limit).unwrap();
    for (i, msg) in messages.iter().enumerate() {
        let size = msg.encoded_len();
        assert!(
            size <= limit_usize,
            "Message {i} has encoded_len {size} which exceeds limit {limit}"
        );
    }
}

/// An operator `max-message-size-bytes` for the message size tests, above the
/// size a client gets when it sets none and above the floor of the operator
/// value, so that [`assert_messages_sized_by_operator_value`] can tell them
/// apart.
pub const OPERATOR_MAX_MESSAGE_SIZE_BYTES: u32 = 8 * 1024 * 1024;

/// A client `max_message_size_bytes` above every operator value.
pub const CLIENT_REQUESTED_MAX_MESSAGE_SIZE_BYTES: u32 = u32::MAX;

/// An operator `max-message-size-bytes` below [`operator_value_floor`].
pub const OPERATOR_MAX_MESSAGE_SIZE_BYTES_BELOW_FLOOR: u32 = 2 * 1024 * 1024;

/// A client `max_message_size_bytes` above the operator values of the message
/// size tests and not above 128 MiB.
pub const CLIENT_MAX_MESSAGE_SIZE_BYTES_UP_TO_128_MIB: u32 = 64 * 1024 * 1024;

/// The smallest message size limit that an operator `max-message-size-bytes`
/// gives the node.
pub fn operator_value_floor() -> u32 {
    GrpcApiConfig {
        max_message_size_bytes: 0,
        ..GrpcApiConfig::default()
    }
    .max_message_size_bytes()
}

/// Asserts that `max_message_size` sized `messages`: no message is larger, and
/// one message is larger than `smaller_limit`, so that no limit up to
/// `smaller_limit` can have sized them.
pub fn assert_messages_sized_by<M: prost::Message>(
    messages: &[M],
    max_message_size: u32,
    smaller_limit: usize,
) {
    assert!(
        usize::try_from(max_message_size).unwrap() > smaller_limit,
        "the limit {max_message_size} must be above {smaller_limit} bytes to tell them apart"
    );
    assert_messages_within_limit(messages, max_message_size);
    let largest = messages.iter().map(|m| m.encoded_len()).max().unwrap_or(0);
    assert!(
        largest > smaller_limit,
        "the largest message has {largest} bytes, not more than {smaller_limit}: the limit \
         {max_message_size} did not size the messages"
    );
}

/// Asserts that the operator value `operator_max_message_size_bytes` sized
/// `messages`: no message is larger, and one message is larger than both the
/// size a client gets when it sets none and the floor of the operator value.
pub fn assert_messages_sized_by_operator_value<M: prost::Message>(
    messages: &[M],
    operator_max_message_size_bytes: u32,
) {
    let other_limit =
        DEFAULT_MAX_MESSAGE_SIZE_BYTES.max(usize::try_from(operator_value_floor()).unwrap());
    assert_messages_sized_by(messages, operator_max_message_size_bytes, other_limit);
}

// ---------------------------------------------------------------------------
// List page helpers
// ---------------------------------------------------------------------------

/// A page of a list response whose items have object ids.
pub trait ListResponsePage: prost::Message + Sized {
    type Item: prost::Message;

    fn items(&self) -> &[Self::Item];

    fn item_id(item: &Self::Item) -> ObjectId;

    fn next_page_token_bytes(&self) -> Option<Bytes>;
}

/// The object id in the reference of `object`.
fn proto_object_reference_id(object: &ProtoObject) -> ObjectId {
    let reference = object
        .reference
        .as_ref()
        .expect("the read mask names the reference");
    ObjectId::from_bytes(&reference.object_id.as_ref().unwrap().object_id).unwrap()
}

impl ListResponsePage for ListOwnedObjectsResponse {
    type Item = ProtoObject;

    fn items(&self) -> &[ProtoObject] {
        &self.objects
    }

    fn item_id(item: &ProtoObject) -> ObjectId {
        proto_object_reference_id(item)
    }

    fn next_page_token_bytes(&self) -> Option<Bytes> {
        self.next_page_token.clone()
    }
}

impl ListResponsePage for ListSmartAccountsByKeyResponse {
    type Item = ProtoObject;

    fn items(&self) -> &[ProtoObject] {
        &self.smart_accounts
    }

    fn item_id(item: &ProtoObject) -> ObjectId {
        proto_object_reference_id(item)
    }

    fn next_page_token_bytes(&self) -> Option<Bytes> {
        self.next_page_token.clone()
    }
}

impl ListResponsePage for ListDynamicFieldsResponse {
    type Item = DynamicField;

    fn items(&self) -> &[DynamicField] {
        &self.dynamic_fields
    }

    fn item_id(item: &DynamicField) -> ObjectId {
        let field_id = item
            .field_id
            .as_ref()
            .expect("the read mask names field_id");
        ObjectId::from_bytes(&field_id.object_id).unwrap()
    }

    fn next_page_token_bytes(&self) -> Option<Bytes> {
        self.next_page_token.clone()
    }
}

/// Lists every page with `list_page(client, page_token)`, starting without a
/// page token, and returns the pages. Fails after `max_pages` pages, so that a
/// page token that does not advance fails the test instead of hanging it.
pub async fn list_every_page<C, R: ListResponsePage>(
    client: &mut C,
    max_pages: usize,
    list_page: impl AsyncFn(&mut C, Option<Bytes>) -> Result<R, tonic::Status>,
) -> Vec<R> {
    let mut pages: Vec<R> = Vec::new();
    while pages.len() < max_pages {
        let page_token = pages.last().and_then(R::next_page_token_bytes);
        if !pages.is_empty() && page_token.is_none() {
            return pages;
        }
        let page = list_page(&mut *client, page_token)
            .await
            .unwrap_or_else(|status| panic!("page {} failed: {status:?}", pages.len()));
        pages.push(page);
    }
    assert!(
        pages.last().unwrap().next_page_token_bytes().is_none(),
        "the page token did not advance within {max_pages} pages"
    );
    pages
}

/// Asserts that `pages` list each of `expected_ids` once and in order, and
/// that `max_message_size` sized them: no page is larger, and one page is
/// larger than `max_message_size` less the largest item with the bytes that
/// frame it, so that the limit and not a smaller one ended the page.
pub fn assert_pages_list_each_item_once_within<R: ListResponsePage>(
    pages: &[R],
    expected_ids: &[ObjectId],
    max_message_size: u32,
) {
    let listed_ids: Vec<ObjectId> = pages
        .iter()
        .flat_map(|page| page.items().iter().map(R::item_id))
        .collect();
    assert_eq!(
        listed_ids, expected_ids,
        "each item must be listed once, in order"
    );
    let largest_framed_item_len = pages
        .iter()
        .flat_map(|page| page.items().iter().map(prost::Message::encoded_len))
        .map(|len| 1 + prost::length_delimiter_len(len) + len)
        .max()
        .unwrap_or(0);
    assert_messages_sized_by(
        pages,
        max_message_size,
        usize::try_from(max_message_size).unwrap() - largest_framed_item_len,
    );
}

/// The ids `[1; 32]` to `[count; 32]`, in order.
pub fn fixed_object_ids(count: u8) -> Vec<ObjectId> {
    (1..=count).map(|i| ObjectId::new([i; 32])).collect()
}

// ---------------------------------------------------------------------------
// Mock helpers
// ---------------------------------------------------------------------------

/// Create a large object (~`padding_bytes` extra) so that a small number of
/// objects exceeds the 1 MB minimum message size.
pub fn create_large_object(padding_bytes_len: usize) -> (ObjectId, Object) {
    let id = ObjectId::random();
    (
        id,
        make_large_gas_coin(Address::random(), id, 100, padding_bytes_len),
    )
}

/// Create a large gas-coin `Object` with `padding` extra bytes in BCS.
pub fn make_large_gas_coin(
    owner: Address,
    object_id: ObjectId,
    balance: u64,
    padding: usize,
) -> Object {
    let mut contents = GasCoin::new(object_id, balance).to_bcs_bytes();
    contents.extend(vec![0u8; padding]);
    let move_struct = MoveStruct::new_from_execution_with_limit(
        StructTag::new_gas_coin(),
        OBJECT_START_VERSION,
        contents,
        u64::try_from(padding).unwrap() + 1024,
    )
    .unwrap();
    Object::new_move(
        move_struct,
        Owner::Address(owner),
        TransactionDigest::GENESIS_MARKER,
    )
}

/// Create a mock `CertifiedCheckpointSummary` for the given sequence number.
pub fn mock_summary(
    sequence_number: u64,
    contents: &CheckpointContents,
) -> CertifiedCheckpointSummary {
    let summary = CheckpointSummary {
        epoch: 0,
        sequence_number,
        network_total_transactions: 0,
        contents_digest: contents.digest(),
        previous_digest: None,
        epoch_rolling_gas_cost_summary: Default::default(),
        timestamp_ms: 0,
        checkpoint_commitments: vec![],
        end_of_epoch_data: None,
        version_specific_data: vec![],
    };
    let sig = AuthorityStrongQuorumSignInfo {
        epoch: 0,
        signature: Default::default(),
        signers_map: Default::default(),
    };
    CertifiedCheckpointSummary::new_from_data_and_sig(summary, sig)
}

// ---------------------------------------------------------------------------
// Checkpoint transaction builders
// ---------------------------------------------------------------------------

/// Input/output object sets matching `effects` (all plain gas coins owned by
/// `sender`). Checkpoint transactions must carry complete object sets — a
/// wildcard read mask derives change fields from them and errors on gaps.
pub fn objects_for_effects(
    sender: Address,
    effects: &TransactionEffects,
) -> (Vec<Object>, Vec<Object>) {
    let owner = Owner::Address(sender);
    let input_objects = effects
        .modified_at_versions()
        .into_iter()
        .map(|modified| {
            Object::with_id_owner_version_for_testing(
                *modified.object_id(),
                modified.version(),
                owner,
            )
        })
        .collect();
    let output_objects = effects
        .all_changed_objects()
        .into_iter()
        .map(|(changed, _)| {
            Object::with_id_owner_version_for_testing(
                changed.reference().object_id,
                changed.reference().version,
                owner,
            )
        })
        .collect();
    (input_objects, output_objects)
}

/// Build `count` copies of one checkpoint transaction, optionally carrying
/// `events_per_tx` events. Every copy has the same digest, so the result only
/// suits tests that need the transactions for their size or their number.
pub fn build_checkpoint_transactions_with_events(
    count: usize,
    events_per_tx: usize,
) -> Vec<CheckpointTransaction> {
    // Key generation and signing are slow, so build one transaction and copy
    // it.
    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas = random_object_ref();
    let transaction = TestTransactionBuilder::new(sender, gas, 1000)
        .transfer(random_object_ref(), sender)
        .build_and_sign(&key);
    let effects = TestEffectsBuilder::new(transaction.data()).build();
    let events = (events_per_tx > 0).then(|| {
        TransactionEvents(vec![
            Event {
                package_id: ObjectId::ZERO,
                module: Identifier::from_static("test_module"),
                sender,
                struct_tag: StructTag::new(
                    Address::ZERO,
                    Identifier::from_static("test_module"),
                    Identifier::from_static("TestEvent"),
                    vec![],
                ),
                contents: vec![0u8; 64], // 64 bytes of dummy content
            };
            events_per_tx
        ])
    });
    let (input_objects, output_objects) = objects_for_effects(sender, &effects);
    vec![
        CheckpointTransaction {
            transaction,
            effects,
            events,
            input_objects,
            output_objects,
        };
        count
    ]
}

/// Replaces the contents of `transaction`'s input and output objects with
/// `len` bytes of a test type, keeping the ids, versions and owners the
/// effects refer to.
pub fn set_object_contents_len(transaction: &mut CheckpointTransaction, len: usize) {
    let object_type = StructTag::new(
        Address::ZERO,
        Identifier::from_static("test_module"),
        Identifier::from_static("TestObject"),
        vec![],
    );
    for object in transaction
        .input_objects
        .iter_mut()
        .chain(transaction.output_objects.iter_mut())
    {
        // A Move object's contents start with its id.
        let mut contents = object.id().into_bytes().to_vec();
        contents.resize(len, 0);
        let data = MoveStruct::new(object_type.clone().into(), object.version(), contents).unwrap();
        *object = Object::new_move(data, object.owner, object.previous_transaction);
    }
}

/// Create a transaction and its effects so `get_transactions` can return it.
pub fn create_test_transaction() -> (
    TransactionDigest,
    Arc<VerifiedTransaction>,
    TransactionEffects,
) {
    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas = random_object_ref();
    let tx = TestTransactionBuilder::new(sender, gas, 1000)
        .transfer(random_object_ref(), sender)
        .build_and_sign(&key);
    let effects = TestEffectsBuilder::new(tx.data()).build();
    let digest = *tx.digest();
    (
        digest,
        Arc::new(VerifiedTransaction::new_unchecked(tx)),
        effects,
    )
}

/// A `TransactionExecutor` for tests whose requests fail validation before
/// reaching the executor.
pub struct UnreachableExecutor;

#[async_trait::async_trait]
impl TransactionExecutor for UnreachableExecutor {
    async fn execute_transaction(
        &self,
        _request: ExecuteTransactionRequestV1,
        _skip_certification: bool,
        _client_addr: Option<std::net::SocketAddr>,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        unreachable!("test requests must fail validation before execution")
    }

    fn simulate_transaction(
        &self,
        _transaction: Transaction,
        _checks: VmChecks,
    ) -> Result<SimulateTransactionResult, IotaError> {
        unreachable!("test requests must fail validation before simulation")
    }

    async fn wait_for_checkpoint_inclusion(
        &self,
        _digests: &[TransactionDigest],
        _timeout: Duration,
    ) -> Result<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>, IotaError> {
        unreachable!("test requests must fail validation before execution")
    }
}

/// A `TransactionExecutor` whose executions never finish. `started` is
/// notified when an execution starts.
#[derive(Default)]
pub struct PendingExecutor {
    pub started: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl TransactionExecutor for PendingExecutor {
    async fn execute_transaction(
        &self,
        _request: ExecuteTransactionRequestV1,
        _skip_certification: bool,
        _client_addr: Option<std::net::SocketAddr>,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        self.started.notify_one();
        std::future::pending().await
    }

    fn simulate_transaction(
        &self,
        _transaction: Transaction,
        _checks: VmChecks,
    ) -> Result<SimulateTransactionResult, IotaError> {
        unreachable!("test requests only execute transactions")
    }

    async fn wait_for_checkpoint_inclusion(
        &self,
        _digests: &[TransactionDigest],
        _timeout: Duration,
    ) -> Result<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>, IotaError> {
        unreachable!("test executions never finish")
    }
}

pub const EXECUTE_TRANSACTIONS_PATH: &str =
    "/iota.grpc.v1.transaction_execution_service.TransactionExecutionService/ExecuteTransactions";

/// An `ExecuteTransactions` request with one transaction that passes the
/// checks of the handler and reaches the executor.
pub fn execute_transactions_request() -> ExecuteTransactionsRequest {
    let (_digest, transaction, _effects) = create_test_transaction();
    let transaction_bcs =
        bcs::to_bytes(&transaction.data().signed_transaction().transaction).unwrap();
    ExecuteTransactionsRequest::default().with_transactions(vec![
        ExecuteTransactionItem::default()
            .with_transaction(
                ProtoTransaction::default().with_bcs(BcsData::default().with_data(transaction_bcs)),
            )
            .with_signatures(UserSignatures::default()),
    ])
}

/// Sends [`execute_transactions_request`] with a `grpc-timeout` of `timeout`
/// and returns the gRPC status code in the response headers (`Ok` if there is
/// none). The client does not end the call itself, so the response comes from
/// the server. Panics if no response comes within 10 s.
pub async fn call_execute_transactions_with_grpc_timeout(
    address: SocketAddr,
    timeout: Duration,
) -> tonic::Code {
    let io = hyper_util::rt::TokioIo::new(tokio::net::TcpStream::connect(address).await.unwrap());
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(hyper_util::rt::TokioExecutor::new(), io)
            .await
            .unwrap();
    tokio::spawn(connection);
    let call = sender.send_request(
        http::Request::post(format!("http://{address}{EXECUTE_TRANSACTIONS_PATH}"))
            .header(http::header::CONTENT_TYPE, "application/grpc")
            .header(http::header::TE, "trailers")
            .header("grpc-timeout", format!("{}m", timeout.as_millis()))
            .body(Full::new(grpc_message(&execute_transactions_request())))
            .unwrap(),
    );
    let response = tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the server must end the call when its deadline passes")
        .unwrap();
    tonic::Status::from_header_map(response.headers())
        .map_or(tonic::Code::Ok, |status| status.code())
}

/// Encodes `message` as one uncompressed gRPC message.
fn grpc_message(message: &impl prost::Message) -> Bytes {
    let encoded = message.encode_to_vec();
    let mut framed = Vec::with_capacity(5 + encoded.len());
    framed.push(0);
    framed.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    framed.extend_from_slice(&encoded);
    framed.into()
}

// ---------------------------------------------------------------------------
// MockGrpcStateReader
// ---------------------------------------------------------------------------

/// A configurable mock `GrpcStateReader` for integration tests.
///
/// All fields default to empty / `None`. Tests set only the fields they need.
///
/// # Checkpoint modes
///
/// - **Fixed mode** (set `summary` + `contents` + `checkpoint_transactions`): every sequence number
///   returns the same summary/contents/transactions. Used by the boundary-size chunking tests.
///
/// - **Set mode** (set `checkpoints`): only sequence numbers present in the set are "available". A
///   mock summary is generated on the fly for each. Used by the checkpoint-streaming integration
///   tests.
#[derive(Default)]
pub struct MockGrpcStateReader {
    // -- Fixed checkpoint mode --
    pub summary: Option<CertifiedCheckpointSummary>,
    pub contents: Option<CheckpointContents>,
    pub checkpoint_transactions: Vec<CheckpointTransaction>,

    // -- Set-based checkpoint mode (for streaming tests) --
    pub checkpoints: Arc<Mutex<HashSet<CheckpointSequenceNumber>>>,

    // -- Objects --
    pub objects: HashMap<ObjectId, Object>,
    /// Objects by version, which `try_get_object_by_key` reads before
    /// `objects`.
    pub object_versions: HashMap<ObjectKey, Object>,
    /// Layouts returned by `get_struct_layout`.
    pub struct_layouts: HashMap<StructTag, move_core_types::annotated_value::MoveTypeLayout>,

    // -- Owned objects (for list_owned_objects pagination tests) --
    /// Pre-sorted in owner index key order. The iterator respects cursor-based
    /// seeking.
    pub owned_objects: Vec<(
        iota_types::storage::AccountOwnedObjectInfo,
        iota_types::storage::OwnedObjectCursor,
    )>,

    // -- Dynamic fields (for list_dynamic_fields pagination tests) --
    /// Pre-sorted in dynamic-field index key order (`parent`, `field_id`).
    /// The iterator respects cursor-based seeking.
    pub dynamic_fields: Vec<iota_types::storage::DynamicFieldKey>,

    // -- Package versions (for list_package_versions pagination tests) --
    /// Pre-sorted in package-version index key order (`original_package_id`,
    /// `version`). The iterator respects cursor-based seeking.
    pub package_versions: Vec<(
        iota_types::storage::PackageVersionKey,
        iota_types::storage::PackageVersionInfo,
    )>,

    // -- Account keys (for list_smart_accounts_by_key tests) --
    /// Pre-sorted by account id. The iterator respects cursor-based seeking.
    pub account_keys: Vec<(
        iota_sdk_move_types::iota_framework::public_key::PublicKey,
        ObjectId,
    )>,

    // -- Display templates, keyed by displayed type (for Display tests) --
    pub displays: HashMap<StructTag, Vec<(String, String)>>,

    // -- Transactions --
    pub transactions: HashMap<TransactionDigest, Arc<VerifiedTransaction>>,
    pub effects: HashMap<TransactionDigest, TransactionEffects>,
    pub events: HashMap<TransactionDigest, TransactionEvents>,
    pub transaction_checkpoints: HashMap<TransactionDigest, CheckpointSequenceNumber>,

    // -- Pruning --
    pub lowest_available_checkpoint: u64,
    /// The objects of `checkpoint_transactions` are pruned: a read that asks
    /// for them looks them up in `object_versions` and `objects`, and fails
    /// on the first one missing.
    pub checkpoint_objects_pruned: bool,

    // -- Page snapshots --
    /// The snapshot that every page iterator reports reading from.
    pub page_snapshot: Option<iota_types::storage::PageSnapshotRef>,
    /// The snapshots the page iterators were asked for, in call order.
    pub requested_page_snapshots: Arc<Mutex<Vec<Option<iota_types::storage::PageSnapshotRef>>>>,
    /// The snapshots extended, in call order.
    pub extended_page_snapshots: Arc<Mutex<Vec<iota_types::storage::PageSnapshotRef>>>,
}

/// Shared empty contents used when generating on-the-fly summaries.
pub(crate) static EMPTY_CHECKPOINT_CONTENTS: std::sync::LazyLock<CheckpointContents> =
    std::sync::LazyLock::new(|| CheckpointContents::new_with_digests_only_for_tests(vec![]));

impl MockGrpcStateReader {
    /// Create a `MockGrpcStateReader` in set mode from a checkpoint range.
    pub fn new_from_iter(iter: impl Iterator<Item = u64>) -> Self {
        Self {
            checkpoints: Arc::new(Mutex::new(iter.collect())),
            ..Default::default()
        }
    }

    /// Whether we are in "set mode" (at least one checkpoint in the set).
    fn is_set_mode(&self) -> bool {
        !self.checkpoints.lock().unwrap().is_empty()
    }

    /// Builder: set the lowest available checkpoint (for pruning tests).
    pub fn with_lowest_available_checkpoint(mut self, seq: u64) -> Self {
        self.lowest_available_checkpoint = seq;
        self
    }
}

// -- ObjectStore impl --
impl iota_types::storage::ObjectStore for MockGrpcStateReader {
    fn try_get_object(&self, object_id: &ObjectId) -> StorageResult<Option<Object>> {
        Ok(self.objects.get(object_id).cloned())
    }

    fn try_get_object_by_key(
        &self,
        object_id: &ObjectId,
        version: Version,
    ) -> StorageResult<Option<Object>> {
        Ok(self
            .object_versions
            .get(&ObjectKey(*object_id, version))
            .or_else(|| self.objects.get(object_id))
            .cloned())
    }
}

// -- ReadStore impl --
impl iota_types::storage::ReadStore for MockGrpcStateReader {
    fn try_get_committee(
        &self,
        _epoch: iota_types::committee::EpochId,
    ) -> StorageResult<Option<Arc<iota_types::committee::Committee>>> {
        Ok(None)
    }

    fn try_get_latest_checkpoint(&self) -> StorageResult<VerifiedCheckpoint> {
        if self.is_set_mode() {
            let guard = self.checkpoints.lock().unwrap();
            if let Some(&max_seq) = guard.iter().max() {
                Ok(VerifiedCheckpoint::new_unchecked(mock_summary(
                    max_seq,
                    &EMPTY_CHECKPOINT_CONTENTS,
                )))
            } else {
                Err(iota_types::storage::error::Error::missing(
                    "No checkpoints available",
                ))
            }
        } else if let Some(ref summary) = self.summary {
            Ok(VerifiedCheckpoint::new_unchecked(summary.clone()))
        } else {
            Err(iota_types::storage::error::Error::missing(
                "No checkpoints available",
            ))
        }
    }

    fn try_get_highest_verified_checkpoint(&self) -> StorageResult<VerifiedCheckpoint> {
        self.try_get_latest_checkpoint()
    }

    fn try_get_highest_synced_checkpoint(&self) -> StorageResult<VerifiedCheckpoint> {
        self.try_get_latest_checkpoint()
    }

    fn try_get_lowest_available_checkpoint(&self) -> StorageResult<CheckpointSequenceNumber> {
        Ok(self.lowest_available_checkpoint)
    }

    fn try_get_checkpoint_by_digest(
        &self,
        _digest: &CheckpointDigest,
    ) -> StorageResult<Option<VerifiedCheckpoint>> {
        Ok(None)
    }

    fn try_get_checkpoint_by_sequence_number(
        &self,
        seq: CheckpointSequenceNumber,
    ) -> StorageResult<Option<VerifiedCheckpoint>> {
        if self.is_set_mode() {
            let guard = self.checkpoints.lock().unwrap();
            if seq == u64::MAX {
                if let Some(&max_seq) = guard.iter().max() {
                    return Ok(Some(VerifiedCheckpoint::new_unchecked(mock_summary(
                        max_seq,
                        &EMPTY_CHECKPOINT_CONTENTS,
                    ))));
                } else {
                    return Ok(None);
                }
            }
            Ok(guard.get(&seq).map(|_| {
                VerifiedCheckpoint::new_unchecked(mock_summary(seq, &EMPTY_CHECKPOINT_CONTENTS))
            }))
        } else {
            Ok(self
                .summary
                .as_ref()
                .map(|s| VerifiedCheckpoint::new_unchecked(s.clone())))
        }
    }

    fn try_get_checkpoint_contents_by_digest(
        &self,
        _digest: &CheckpointContentsDigest,
    ) -> StorageResult<Option<CheckpointContents>> {
        unimplemented!()
    }

    fn try_get_checkpoint_contents_by_sequence_number(
        &self,
        seq: CheckpointSequenceNumber,
    ) -> StorageResult<Option<CheckpointContents>> {
        if self.is_set_mode() {
            let guard = self.checkpoints.lock().unwrap();
            Ok(guard.get(&seq).map(|_| EMPTY_CHECKPOINT_CONTENTS.clone()))
        } else {
            Ok(self.contents.clone())
        }
    }

    fn try_get_transaction(
        &self,
        digest: &TransactionDigest,
    ) -> StorageResult<Option<Arc<VerifiedTransaction>>> {
        Ok(self.transactions.get(digest).cloned())
    }

    fn try_get_transaction_effects(
        &self,
        digest: &TransactionDigest,
    ) -> StorageResult<Option<TransactionEffects>> {
        Ok(self.effects.get(digest).cloned())
    }

    fn try_get_events(
        &self,
        digest: &TransactionDigest,
    ) -> StorageResult<Option<TransactionEvents>> {
        Ok(self.events.get(digest).cloned())
    }

    fn try_get_full_checkpoint_contents_by_sequence_number(
        &self,
        _seq: CheckpointSequenceNumber,
    ) -> StorageResult<Option<iota_types::messages_checkpoint::FullCheckpointContents>> {
        unimplemented!()
    }

    fn try_get_full_checkpoint_contents(
        &self,
        _digest: &CheckpointContentsDigest,
    ) -> StorageResult<Option<iota_types::messages_checkpoint::FullCheckpointContents>> {
        unimplemented!()
    }

    fn get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> CheckpointData {
        CheckpointData {
            checkpoint_summary: checkpoint.into_inner(),
            checkpoint_contents,
            transactions: self.checkpoint_transactions.clone(),
        }
    }

    fn stream_checkpoint_transactions(
        &self,
        _checkpoint_contents: CheckpointContents,
        include_input_objects: bool,
        include_output_objects: bool,
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = anyhow::Result<CheckpointTransaction>> + Send + '_>,
    > {
        let transactions = self.checkpoint_transactions.clone();
        Box::pin(async_stream::stream! {
            for mut tx in transactions {
                if !include_input_objects {
                    tx.input_objects.clear();
                } else if self.checkpoint_objects_pruned {
                    tx.input_objects = get_transaction_input_objects(self, &tx.effects)?;
                }
                if !include_output_objects {
                    tx.output_objects.clear();
                } else if self.checkpoint_objects_pruned {
                    tx.output_objects = get_transaction_output_objects(self, &tx.effects)?;
                }
                yield Ok(tx);
            }
        })
    }
}

// -- iota_node_storage::GrpcStateReader impl --
impl GrpcStateReader for MockGrpcStateReader {
    fn get_lowest_available_checkpoint_objects(&self) -> StorageResult<CheckpointSequenceNumber> {
        Ok(0)
    }

    fn get_chain_identifier(&self) -> StorageResult<iota_types::digests::ChainIdentifier> {
        Ok(iota_types::digests::ChainIdentifier::default())
    }

    fn get_epoch_last_checkpoint(
        &self,
        _epoch: iota_types::committee::EpochId,
    ) -> StorageResult<Option<VerifiedCheckpoint>> {
        Ok(None)
    }

    fn get_epoch_info(
        &self,
        _epoch: iota_types::committee::EpochId,
    ) -> StorageResult<Option<iota_types::storage::EpochInfoV2>> {
        Ok(None)
    }

    fn grpc_indexes(&self) -> Option<&dyn iota_node_storage::GrpcIndexes> {
        Some(self)
    }

    fn get_transaction_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> StorageResult<Option<CheckpointSequenceNumber>> {
        Ok(self.transaction_checkpoints.get(digest).copied())
    }

    fn get_struct_layout(
        &self,
        type_tag: &StructTag,
    ) -> StorageResult<Option<move_core_types::annotated_value::MoveTypeLayout>> {
        Ok(self.struct_layouts.get(type_tag).cloned())
    }
}

// -- GrpcIndexes impl --
impl iota_node_storage::GrpcIndexes for MockGrpcStateReader {
    fn account_owned_objects_info_iter(
        &self,
        owner: Address,
        cursor: Option<&iota_types::storage::OwnedObjectCursor>,
        object_type: Option<StructTag>,
    ) -> StorageResult<Box<dyn Iterator<Item = iota_types::storage::OwnedObjectIteratorItem> + '_>>
    {
        // Find the start index: if a cursor is provided, seek strictly past
        // its position (the cursor is exclusive) within this owner's rows:
        // in the real index the owner is the leading key component.
        let start = if let Some(c) = cursor {
            self.owned_objects
                .iter()
                .position(|(info, oc)| {
                    info.owner == owner
                        && (
                            oc.object_type_identifier,
                            oc.object_type_params,
                            oc.inverted_balance,
                            oc.object_id,
                        ) > (
                            c.object_type_identifier,
                            c.object_type_params,
                            c.inverted_balance,
                            c.object_id,
                        )
                })
                .unwrap_or(self.owned_objects.len())
        } else {
            0
        };

        let owner_filter = owner;
        let type_filter = object_type;
        let iter = self.owned_objects[start..]
            .iter()
            .filter(move |(info, _)| {
                info.owner == owner_filter
                    && type_filter.as_ref().is_none_or(|t| info.object_type == *t)
            })
            .map(|(info, cursor)| {
                Ok((
                    iota_types::storage::AccountOwnedObjectInfo {
                        owner: info.owner,
                        object_id: info.object_id,
                        version: info.version,
                        object_type: info.object_type.clone(),
                    },
                    *cursor,
                ))
            });

        Ok(Box::new(iter))
    }

    fn dynamic_field_iter(
        &self,
        parent: ObjectId,
        cursor: Option<ObjectId>,
    ) -> StorageResult<
        Box<
            dyn Iterator<
                    Item = Result<
                        iota_types::storage::DynamicFieldKey,
                        typed_store_error::TypedStoreError,
                    >,
                > + '_,
        >,
    > {
        // Seek strictly past the cursor position (the cursor is exclusive).
        let iter = self
            .dynamic_fields
            .iter()
            .filter(move |key| key.parent == parent && cursor.is_none_or(|c| key.field_id > c))
            .map(|key| Ok(*key));
        Ok(Box::new(iter))
    }

    fn get_coin_info(
        &self,
        _coin_type: &StructTag,
    ) -> StorageResult<Option<iota_types::storage::CoinInfo>> {
        Ok(None)
    }

    fn account_key_iter_by_id(
        &self,
        key_id: [u8; 32],
        cursor: Option<ObjectId>,
    ) -> StorageResult<Box<dyn Iterator<Item = iota_types::storage::AccountKeyIteratorItem> + '_>>
    {
        use iota_types::account_abstraction::builtin_authenticator_functions::account_key_id;
        // Seek strictly past the cursor position (the cursor is exclusive).
        let iter = self
            .account_keys
            .iter()
            .filter(move |(key, account)| {
                account_key_id(key) == key_id && cursor.is_none_or(|c| *account > c)
            })
            .map(|(_, account)| Ok(*account));
        Ok(Box::new(iter))
    }

    fn package_versions_iter(
        &self,
        original_package_id: ObjectId,
        cursor: Option<u64>,
    ) -> StorageResult<Box<dyn Iterator<Item = iota_types::storage::PackageVersionIteratorItem> + '_>>
    {
        // Seek strictly past the cursor position (the cursor is exclusive).
        let iter = self
            .package_versions
            .iter()
            .filter(move |(key, _)| {
                key.original_package_id == original_package_id
                    && cursor.is_none_or(|c| key.version > c)
            })
            .map(|(key, info)| Ok((key.clone(), info.clone())));
        Ok(Box::new(iter))
    }

    fn get_display_fields(
        &self,
        object_type: &StructTag,
    ) -> StorageResult<Option<Vec<(String, String)>>> {
        Ok(self.displays.get(object_type).cloned())
    }

    fn account_owned_objects_info_page_iter(
        &self,
        owner: Address,
        cursor: Option<&iota_types::storage::OwnedObjectCursor>,
        object_type: Option<StructTag>,
        snapshot: Option<iota_types::storage::PageSnapshotRef>,
    ) -> StorageResult<iota_node_storage::PageIter<'_, iota_types::storage::OwnedObjectIteratorItem>>
    {
        self.requested_page_snapshots.lock().unwrap().push(snapshot);
        Ok(iota_node_storage::PageIter {
            iter: self.account_owned_objects_info_iter(owner, cursor, object_type)?,
            snapshot: self.page_snapshot,
        })
    }

    fn dynamic_field_page_iter(
        &self,
        parent: ObjectId,
        cursor: Option<ObjectId>,
        snapshot: Option<iota_types::storage::PageSnapshotRef>,
    ) -> StorageResult<iota_node_storage::PageIter<'_, iota_types::storage::DynamicFieldIteratorItem>>
    {
        self.requested_page_snapshots.lock().unwrap().push(snapshot);
        Ok(iota_node_storage::PageIter {
            iter: self.dynamic_field_iter(parent, cursor)?,
            snapshot: self.page_snapshot,
        })
    }

    fn extend_page_snapshot(&self, snapshot: iota_types::storage::PageSnapshotRef) {
        self.extended_page_snapshots.lock().unwrap().push(snapshot);
    }
}

// ---------------------------------------------------------------------------
// Server setup helpers
// ---------------------------------------------------------------------------

/// Start a gRPC server backed by the given `MockGrpcStateReader`, with an
/// optional transaction executor and traffic controller.
///
/// Returns the server handle and the `GrpcReader` (callers may need it to
/// create different client types).
pub async fn start_test_server_with(
    state_reader: Arc<MockGrpcStateReader>,
    executor: Option<Arc<dyn iota_types::transaction_executor::TransactionExecutor>>,
    traffic_controller: Option<Arc<iota_traffic_controller::TrafficController>>,
    client_id_source: Option<ClientIdSource>,
    metrics: Option<iota_grpc_server::GrpcServerMetrics>,
    transaction_fallback: Option<Arc<dyn TransactionKeyValueStoreTrait + Send + Sync>>,
    config_customizer: impl FnOnce(&mut GrpcApiConfig),
) -> (GrpcServerHandle, Arc<GrpcReader>) {
    let grpc_reader = Arc::new(
        GrpcReader::new(state_reader, Some("test".to_string()))
            .with_transaction_fallback(transaction_fallback),
    );
    let localhost = local_ip_utils::localhost_for_testing();
    let port = local_ip_utils::get_available_port(&localhost);
    let mut config = GrpcApiConfig {
        address: format!("{localhost}:{port}").parse().unwrap(),
        ..GrpcApiConfig::default()
    };
    config_customizer(&mut config);

    let cancellation_token = tokio_util::sync::CancellationToken::new();
    let server_handle = start_grpc_server(
        grpc_reader.clone(),
        executor,
        config,
        &Default::default(),
        cancellation_token,
        iota_types::digests::ChainIdentifier::default(),
        metrics,
        traffic_controller,
        client_id_source,
    )
    .await
    .expect("Failed to start gRPC server");

    (server_handle, grpc_reader)
}

/// Start a gRPC server backed by the given `MockGrpcStateReader`.
///
/// Returns the server handle and the `GrpcReader` (callers may need it to
/// create different client types).
pub async fn start_test_server(
    state_reader: Arc<MockGrpcStateReader>,
    config_customizer: impl FnOnce(&mut GrpcApiConfig),
) -> (GrpcServerHandle, Arc<GrpcReader>) {
    start_test_server_with(
        state_reader,
        None,
        None,
        None,
        Some(test_metrics()),
        None,
        config_customizer,
    )
    .await
}

/// Lists the first page from a server whose operator `max-message-size-bytes`
/// is one byte less than the encoded size of a first page of
/// `full_page_item_count` items with its `next_page_token`. Returns the page
/// and that operator value.
///
/// `list_page(server, page_size)` lists the first page from `server`, asking
/// for more than any operator value. The store must hold more than
/// `full_page_item_count` items.
pub async fn list_page_when_full_page_exceeds_operator_value<R: ListResponsePage>(
    state_reader: MockGrpcStateReader,
    full_page_item_count: u32,
    list_page: impl AsyncFn(&GrpcServerHandle, u32) -> Result<R, tonic::Status>,
) -> (R, u32) {
    let state_reader = Arc::new(state_reader);

    let (measuring_server, _) = start_test_server(state_reader.clone(), |_| {}).await;
    let full_page = list_page(&measuring_server, full_page_item_count)
        .await
        .unwrap();
    assert_eq!(
        full_page.items().len(),
        usize::try_from(full_page_item_count).unwrap()
    );
    measuring_server.shutdown().await.unwrap();

    let operator_max_message_size_bytes = u32::try_from(full_page.encoded_len() - 1).unwrap();
    let (server, _) = start_test_server(state_reader, |config| {
        config.max_message_size_bytes = operator_max_message_size_bytes;
    })
    .await;
    let page = list_page(&server, full_page_item_count + 1)
        .await
        .unwrap_or_else(|status| panic!("the page must fit the operator value: {status:?}"));
    server.shutdown().await.unwrap();
    (page, operator_max_message_size_bytes)
}

/// The metrics a test server has, as the node gives them to the server.
fn test_metrics() -> iota_grpc_server::GrpcServerMetrics {
    iota_grpc_server::GrpcServerMetrics::new(&prometheus_filtered::Registry::new())
}

/// Like [`start_test_server`], but with `transaction_fallback` as the
/// key-value store serving data the state reader has pruned.
pub async fn start_test_server_with_transaction_fallback(
    state_reader: Arc<MockGrpcStateReader>,
    transaction_fallback: Option<Arc<dyn TransactionKeyValueStoreTrait + Send + Sync>>,
) -> (GrpcServerHandle, Arc<GrpcReader>) {
    start_test_server_with(
        state_reader,
        None,
        None,
        None,
        Some(test_metrics()),
        transaction_fallback,
        |_| {},
    )
    .await
}

/// Like [`start_test_server`], but with the given traffic controller wired
/// into the server's `TrafficControlLayer`, resolving client IPs from
/// `client_id_source`, and an optional transaction executor (required for the
/// `TransactionExecutionService` to be registered).
pub async fn start_test_server_with_traffic_controller(
    state_reader: Arc<MockGrpcStateReader>,
    traffic_controller: Arc<iota_traffic_controller::TrafficController>,
    executor: Option<Arc<dyn iota_types::transaction_executor::TransactionExecutor>>,
    client_id_source: ClientIdSource,
) -> (GrpcServerHandle, Arc<GrpcReader>) {
    start_test_server_with(
        state_reader,
        executor,
        Some(traffic_controller),
        Some(client_id_source),
        Some(test_metrics()),
        None,
        |_| {},
    )
    .await
}

// ---------------------------------------------------------------------------
// Client helpers
// ---------------------------------------------------------------------------

/// Convert an [`Address`] to its gRPC proto message.
pub fn owner_proto(addr: Address) -> ProtoAddress {
    ProtoAddress::default().with_address(addr.into_bytes().to_vec())
}

/// Convert an [`ObjectId`] to its gRPC proto message.
pub fn object_id_proto(id: ObjectId) -> ProtoObjectId {
    ProtoObjectId::default().with_object_id(id.into_bytes().to_vec())
}

/// Connect a channel to the test server.
async fn connect_channel(handle: &GrpcServerHandle) -> Channel {
    Channel::from_shared(format!("http://{}", handle.address()))
        .unwrap()
        .connect()
        .await
        .unwrap()
}

/// Connect a state-service client to the test server.
pub async fn connect_state_client(handle: &GrpcServerHandle) -> StateServiceClient<Channel> {
    StateServiceClient::new(connect_channel(handle).await)
}

/// Connect a state-service client that decodes messages of any size, so that
/// only the server limits the size of a response.
pub async fn connect_state_client_without_decoding_limit(
    handle: &GrpcServerHandle,
) -> StateServiceClient<Channel> {
    connect_state_client(handle)
        .await
        .max_decoding_message_size(usize::MAX)
}

/// Connect a ledger-service client that decodes messages of any size, so that
/// only the server limits the size of a response.
pub async fn connect_ledger_client_without_decoding_limit(
    handle: &GrpcServerHandle,
) -> LedgerServiceClient<Channel> {
    LedgerServiceClient::new(connect_channel(handle).await).max_decoding_message_size(usize::MAX)
}

/// Connect a move-package-service client to the test server.
pub async fn connect_move_package_service_client(
    handle: &GrpcServerHandle,
) -> MovePackageServiceClient<Channel> {
    MovePackageServiceClient::new(connect_channel(handle).await)
}

// ---------------------------------------------------------------------------
// TLS helpers
// ---------------------------------------------------------------------------

/// A self-signed certificate for `localhost`, in files that a server's TLS
/// config points to.
pub struct TestCertificate {
    pub tls_config: TlsConfig,
    certificate_pem: String,
    _dir: tempfile::TempDir,
}

impl TestCertificate {
    pub fn new() -> Self {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        std::fs::write(&cert_path, cert.pem()).unwrap();
        std::fs::write(&key_path, key_pair.serialize_pem()).unwrap();
        let tls_config = serde_json::from_value(serde_json::json!({
            "cert": cert_path,
            "key": key_path,
        }))
        .unwrap();
        Self {
            tls_config,
            certificate_pem: cert.pem(),
            _dir: dir,
        }
    }

    /// Connects to the TLS server at `address`, trusting only this
    /// certificate.
    pub async fn connect(&self, address: std::net::SocketAddr) -> Channel {
        Channel::from_shared(format!("https://{address}"))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(&self.certificate_pem))
                    .domain_name("localhost"),
            )
            .unwrap()
            .connect()
            .await
            .expect("failed to connect to the TLS gRPC server")
    }
}
