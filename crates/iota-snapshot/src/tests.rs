// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    io::{Read, Write},
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use byteorder::{BigEndian, ByteOrder};
use fastcrypto::hash::{HashFunction, MultisetHash, Sha3_256};
use futures::{StreamExt, future::AbortHandle, stream::BoxStream};
use indicatif::{MultiProgress, ProgressDrawTarget};
use iota_config::object_storage_config::{ObjectStoreConfig, ObjectStoreType};
use iota_core::{
    authority::{
        AuthorityStore,
        authority_store_tables::{AuthorityPerpetualTables, LiveObject},
    },
    checkpoints::CheckpointStore,
    epoch_end_db_snapshot::EpochEndDbSnapshotRequest,
    global_state_hasher::GlobalStateHasher,
    rpc_indexes::{
        RpcIndexesStore,
        live_scan::RpcIndexesRestorer,
        schema::{IndexGroup, RPC_INDEXES_DIR},
    },
};
use iota_sdk_types::{
    Address, CheckpointCommitment, CheckpointContents, CheckpointDigest, CheckpointSummary,
    EndOfEpochData, GasCostSummary, ObjectDigest, ObjectId, ObjectReference, Owner,
    TransactionDigest, TransactionEffects, TransactionEvents, Version,
};
use iota_storage::object_store::{ObjectStoreGetExt, util::SUCCESS_MARKER};
use iota_types::{
    committee::{Committee, EpochId},
    crypto::AuthorityKeyPair,
    digests::ChainIdentifier,
    effects::TransactionEffectsExtForTesting,
    global_state_hash::GlobalStateHash,
    iota_system_state::IotaSystemState,
    messages_checkpoint::{
        CertifiedCheckpointSummary, CheckpointContentsExt, ECMHLiveObjectSetDigest,
        SignedCheckpointSummary, VerifiedCheckpoint,
    },
    object::Object,
    storage::EpochInfoV2,
};
use object_store::{
    CopyOptions, DynObjectStore, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult, path::Path as ObjectPath,
};
use prometheus_filtered::Registry;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use crate::{
    EPOCH_INFO_FILE_MAGIC, EpochInfo, EpochInfoV1, EpochInfoV1Entry, FILE_MAX_BYTES,
    FileCompression, FileMetadata, FileType, MAGIC_BYTES, MANIFEST_FILE_MAGIC, Manifest,
    ManifestV2, OBJECT_REF_BYTES, default_insert_concurrency_for_cores,
    progress::LOG_TARGET_PROGRESS,
    reader::{StateAccumulatorSender, StateSnapshotReaderV1},
    restore::{Restore, RestoreWithIndexes},
    uploader::StateSnapshotUploader,
    verify_epoch_info_chain,
    writer::{BoundaryStoppedWaiting, StateSnapshotWriterV1},
};

/// A fresh `CheckpointStore` seeded with fully-populated `epoch_info` rows for
/// `[0..=highest]`, advancing the completeness watermark to `highest`.
fn checkpoint_store_with_epochs(highest: EpochId) -> Arc<CheckpointStore> {
    let store = CheckpointStore::new_for_tests();
    // Omits the start-of-epoch-only `highest + 1` row a live store would carry;
    // the writer only reads `[0, snapshot_epoch]`.
    let rows = (0..=highest).map(fully_populated_epoch_info).collect();
    store.insert_epoch_info(rows).expect("seeding epoch_info");
    store
}

/// A fresh, empty `CheckpointStore` with no completeness watermark set,
/// driving the writer's precondition into the "no rows" failure branch.
fn empty_checkpoint_store() -> Arc<CheckpointStore> {
    CheckpointStore::new_for_tests()
}

/// Test-fixture system state, reused as a row's decoded `system_state` and as
/// the raw payload in `test_next_epoch_start_system_state_objects`.
/// Distinctive field values make a writer bug that swaps or zeroes a field
/// surface as a specific mismatch rather than silently passing.
fn test_system_state() -> IotaSystemState {
    // Distinctive `epoch` + `protocol_version` so a bug that swaps fields
    // or zeroes them surfaces as a specific mismatch.
    let mut state = IotaSystemState::for_testing(0x1234_5678, 0x9ABC_DEF0);
    // Set distinctive non-zero values `for_testing` zeroes.
    let IotaSystemState::V1(inner) = &mut state else {
        unreachable!("for_testing builds a V1 system state");
    };
    inner.reference_gas_price = 0x0BAD_F00D;
    inner.epoch_start_timestamp_ms = 0x00C0_FFEE;
    state
}

/// One validator set for the whole test process, shared by every fixture:
/// summaries signed in one helper must verify against committees built in
/// another. (`new_simple_test_committee` is fixed-seed deterministic; the
/// `OnceLock` just makes the sharing explicit and skips repeated keygen.)
fn test_validator_set() -> &'static (Committee, Vec<AuthorityKeyPair>) {
    static SET: OnceLock<(Committee, Vec<AuthorityKeyPair>)> = OnceLock::new();
    SET.get_or_init(Committee::new_simple_test_committee)
}

/// The fixed validator set's committee at `epoch` (the set never rotates in
/// these fixtures, only the epoch advances).
fn test_committee_at(epoch: EpochId) -> Committee {
    let (genesis_committee, _) = test_validator_set();
    Committee::new(
        epoch,
        genesis_committee.voting_rights.iter().cloned().collect(),
    )
}

/// An end-of-epoch summary for `epoch`, handing the fixed validator set
/// forward to `epoch + 1`.
fn end_of_epoch_summary(epoch: EpochId) -> CheckpointSummary {
    CheckpointSummary {
        epoch,
        sequence_number: 0,
        network_total_transactions: 0,
        contents_digest: Default::default(),
        previous_digest: None,
        epoch_rolling_gas_cost_summary: GasCostSummary::default(),
        end_of_epoch_data: Some(EndOfEpochData {
            next_epoch_committee: test_validator_set().0.committee_members(),
            next_epoch_protocol_version: 1,
            epoch_commitments: Vec::new(),
            epoch_supply_change: 0,
        }),
        timestamp_ms: 0,
        version_specific_data: Vec::new(),
        checkpoint_commitments: Vec::new(),
    }
}

/// Certify `summary` with the fixed validator set (all four sign — a quorum).
fn certify_summary(summary: CheckpointSummary) -> CertifiedCheckpointSummary {
    let (_, keys) = test_validator_set();
    let committee = test_committee_at(summary.epoch);
    let signatures = keys
        .iter()
        .map(|key| {
            SignedCheckpointSummary::sign(
                summary.epoch,
                &summary,
                key,
                (&key.verifying_key()).into(),
            )
        })
        .collect();
    CertifiedCheckpointSummary::new(summary, signatures, &committee)
        .expect("test summary must certify under the test committee")
}

fn fully_populated_checkpoint_summary(epoch: EpochId) -> CertifiedCheckpointSummary {
    certify_summary(end_of_epoch_summary(epoch))
}

/// Seeds `store` with a certified end-of-epoch-0 checkpoint (sequence 0)
/// carrying `digest` as the epoch's ECMH live-object-set commitment. The
/// uploader reads this one checkpoint three ways: as the genesis checkpoint
/// (for the chain identifier), as epoch 0's last checkpoint, and as the
/// source of the epoch's state commitment.
fn insert_end_of_epoch_zero_checkpoint(store: &CheckpointStore, digest: ECMHLiveObjectSetDigest) {
    let mut summary = end_of_epoch_summary(0);
    summary
        .end_of_epoch_data
        .as_mut()
        .expect("end-of-epoch fixture carries EndOfEpochData")
        .epoch_commitments = vec![CheckpointCommitment::EcmhLiveObjectSet {
        digest: digest.digest,
    }];
    let verified = VerifiedCheckpoint::new_unchecked(certify_summary(summary));
    store
        .insert_verified_checkpoint(&verified)
        .expect("inserting end-of-epoch checkpoint");
}

/// The signal the epoch boundary waits on, with its receiver kept alive in a
/// task: the writer abandons an epoch nobody is waiting for.
fn db_snapshot_taken() -> oneshot::Sender<()> {
    let (sender, receiver) = oneshot::channel();
    tokio::spawn(async move {
        let _ = receiver.await;
    });
    sender
}

/// An uploader over file-backed local and remote stores rooted in the given
/// directories.
fn test_uploader(
    staging_dir: &std::path::Path,
    remote_dir: &std::path::Path,
    checkpoint_store: Arc<CheckpointStore>,
    perpetual_tables: Arc<AuthorityPerpetualTables>,
) -> Arc<StateSnapshotUploader> {
    test_uploader_with_remote(
        staging_dir,
        file_store(remote_dir),
        checkpoint_store,
        perpetual_tables,
    )
}

/// An uploader over a file-backed local store and the given remote store.
fn test_uploader_with_remote(
    staging_dir: &std::path::Path,
    remote: Arc<DynObjectStore>,
    checkpoint_store: Arc<CheckpointStore>,
    perpetual_tables: Arc<AuthorityPerpetualTables>,
) -> Arc<StateSnapshotUploader> {
    StateSnapshotUploader::with_snapshot_store(
        staging_dir,
        remote,
        1,
        60,
        &Registry::default(),
        checkpoint_store,
        perpetual_tables,
    )
    .expect("constructing test uploader")
}

fn file_store(dir: &std::path::Path) -> Arc<DynObjectStore> {
    ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(dir.to_path_buf()),
        ..Default::default()
    }
    .make()
    .expect("constructing a file-backed object store")
}

/// A remote store that passes every call through to `inner`, except that
/// listing fails while `fail_listing` is set.
#[derive(Debug)]
struct ListingFailsStore {
    inner: Arc<DynObjectStore>,
    fail_listing: AtomicBool,
}

impl ListingFailsStore {
    fn listing_error() -> object_store::Error {
        object_store::Error::Generic {
            store: "ListingFailsStore",
            source: "listing refused by the test".into(),
        }
    }

    fn fails_listing(&self) -> bool {
        self.fail_listing.load(Ordering::Relaxed)
    }
}

impl std::fmt::Display for ListingFailsStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ListingFailsStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for ListingFailsStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &ObjectPath,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &ObjectPath,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<ObjectPath>>,
    ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        if self.fails_listing() {
            return futures::stream::once(async { Err(Self::listing_error()) }).boxed();
        }
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> object_store::Result<ListResult> {
        if self.fails_listing() {
            return Err(Self::listing_error());
        }
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// Placeholder closing-checkpoint contents for the row/entry fixtures. These
/// fixtures drive the writer/reader round-trip and the on-disk BCS layout,
/// neither of which inspects the proof bundle — full proof-chain verification
/// is exercised against real boundaries in `iota-e2e-tests`.
fn test_checkpoint_contents() -> CheckpointContents {
    CheckpointContents::new_with_digests_only_for_tests(std::iter::empty())
}

/// Placeholder epoch-change effects for the row/entry fixtures.
fn test_end_of_epoch_tx_effects() -> TransactionEffects {
    TransactionEffects::new_empty_v1_for_testing(TransactionDigest::ZERO)
}

/// Placeholder raw start-state object bytes for the row/entry fixtures —
/// a recognizable, distinct payload so a misordered field surfaces.
fn test_next_epoch_start_system_state_objects() -> Vec<Vec<u8>> {
    vec![bcs::to_bytes(&test_system_state()).expect("test_system_state must BCS-encode")]
}

fn fully_populated_epoch_info(epoch: EpochId) -> EpochInfoV2 {
    EpochInfoV2 {
        epoch,
        start_checkpoint: 0,
        start_timestamp_ms: 0,
        system_state: test_system_state(),
        epoch_close_proof: Some(fully_populated_snapshot_epoch_entry(epoch)),
    }
}

/// The close-of-epoch proof embedded in [`fully_populated_epoch_info`] and
/// written to the `EPOCH_INFO` file; used by tests that exercise the on-disk
/// `EpochInfoV1Entry` directly (BCS round-trip of the file body).
fn fully_populated_snapshot_epoch_entry(epoch: EpochId) -> EpochInfoV1Entry {
    EpochInfoV1Entry {
        last_checkpoint_summary: fully_populated_checkpoint_summary(epoch),
        last_checkpoint_contents: test_checkpoint_contents(),
        end_of_epoch_tx_effects: test_end_of_epoch_tx_effects(),
        end_of_epoch_tx_events: TransactionEvents::default(),
        next_epoch_start_system_state_objects: test_next_epoch_start_system_state_objects(),
    }
}

pub fn insert_keys(
    db: &AuthorityPerpetualTables,
    total_unique_object_ids: u64,
) -> Result<(), anyhow::Error> {
    insert_keys_from(db, ObjectId::ZERO, total_unique_object_ids)?;
    Ok(())
}

/// Inserts `count` immutable objects with consecutive ids starting at `from`,
/// and returns the first id it did not use, so a caller can add a further
/// block of objects that does not overlap this one.
pub fn insert_keys_from(
    db: &AuthorityPerpetualTables,
    from: ObjectId,
    count: u64,
) -> Result<ObjectId, anyhow::Error> {
    let mut id = from;
    for _ in 0..count {
        let object = Object::immutable_with_id_for_testing(id);
        // Use a concrete `Some(0)` so the snapshot writer's V1-rejection
        // check passes. The exact value is irrelevant for the round-trip
        // tests, which compare object references rather than checkpoints.
        db.insert_store_object_v2_test_only(object, Some(0))?;
        id = id.next_lexicographical();
    }
    Ok(id)
}

fn compare_live_objects(
    db1: &AuthorityPerpetualTables,
    db2: &AuthorityPerpetualTables,
) -> Result<(), anyhow::Error> {
    let mut object_set_1 = HashSet::new();
    let mut object_set_2 = HashSet::new();
    for live_object in db1.iter_live_object_set() {
        object_set_1.insert(live_object?.object_reference());
    }
    for live_object in db2.iter_live_object_set() {
        object_set_2.insert(live_object?.object_reference());
    }
    assert_eq!(object_set_1, object_set_2);
    Ok(())
}

fn accumulate_live_object_set(perpetual_db: &AuthorityPerpetualTables) -> GlobalStateHash {
    let mut acc = GlobalStateHash::default();
    perpetual_db.iter_live_object_set().for_each(|live_object| {
        GlobalStateHasher::accumulate_live_object(&mut acc, &live_object.unwrap());
    });
    acc
}

/// Writes a snapshot with `num_objects` live objects to a temp remote store,
/// reads it back into a fresh perpetual DB, and asserts the live object set
/// round-trips.
async fn snapshot_round_trip(
    tmp_dir: &std::path::Path,
    num_objects: u64,
    file_compression: FileCompression,
) -> Result<(), anyhow::Error> {
    let snapshot = write_snapshot(tmp_dir, num_objects, file_compression, FILE_MAX_BYTES).await?;

    // On-disk size assertion: with no compression the uploaded `.ref` file
    // is exactly `MAGIC_BYTES + num_objects * OBJECT_REF_BYTES`. A bug that
    // wrote records of the wrong size would still pass the round-trip if
    // writer and reader agreed on the wrong size. Reads from the remote
    // store, since `sync_file_to_remote` removes the local copy after upload.
    if file_compression == FileCompression::None && num_objects > 0 {
        let ref_file = snapshot.remote_dir.join("epoch_0").join("1_1.ref");
        let actual_size = fs::metadata(&ref_file)?.len() as usize;
        let expected_size = MAGIC_BYTES + (num_objects as usize) * OBJECT_REF_BYTES;
        assert_eq!(
            actual_size, expected_size,
            "ref-file on-disk size mismatch: expected {expected_size}, got {actual_size}"
        );
    }

    // Lock the EPOCH_INFO file's on-disk shape: 4-byte big-endian magic
    // followed by `bcs(EpochInfo)`. The restore tool consumes this via
    // `read_epoch_info`, so a writer bug (bad magic/filename/encoding) would
    // otherwise only surface post-deploy. Gated on `None` compression so the
    // raw on-disk bytes are readable directly.
    if file_compression == FileCompression::None {
        let epoch_info_file = snapshot.remote_dir.join("epoch_0").join("EPOCH_INFO");
        let bytes = fs::read(&epoch_info_file)?;
        assert!(
            bytes.len() >= MAGIC_BYTES,
            "EPOCH_INFO file is shorter than the magic header: {} bytes",
            bytes.len()
        );
        let magic = BigEndian::read_u32(&bytes[..MAGIC_BYTES]);
        assert_eq!(
            magic, EPOCH_INFO_FILE_MAGIC,
            "EPOCH_INFO magic mismatch: got {magic:#x}, expected {EPOCH_INFO_FILE_MAGIC:#x}"
        );
        let decoded: EpochInfo = bcs::from_bytes(&bytes[MAGIC_BYTES..])?;
        let EpochInfo::V1(decoded_v1) = decoded;
        // Seeded with only epoch 0, so EPOCH_INFO must carry exactly one entry.
        assert_eq!(
            decoded_v1.entries.len(),
            1,
            "expected `entries` of length 1 for snapshot at epoch 0"
        );
        let entry = &decoded_v1.entries[0];
        // Bit-identical round-trip of the raw start-state object bytes. The
        // writer copies the proof bundle's `next_epoch_start_system_state_objects`
        // verbatim; the assertion locks that the bytes on disk equal the
        // fixture's. A writer bug that truncated, padded, or re-encoded the
        // field would change these bytes and fail here, even though the outer
        // BCS round-trip would still succeed.
        assert_eq!(
            entry.next_epoch_start_system_state_objects,
            test_next_epoch_start_system_state_objects(),
            "next_epoch_start_system_state_objects did not round-trip bit-identical \
             through the snapshot"
        );
    }

    let mut snapshot_reader = snapshot.reader(snapshot.store(), 1).await?;
    let restored_perpetual_db = AuthorityPerpetualTables::open(&tmp_dir.join("restored_db"), None);
    let (_, accumulated_objects) =
        read_with_partial_hashes(&mut snapshot_reader, &restored_perpetual_db).await?;
    assert_eq!(accumulated_objects, num_objects);
    compare_live_objects(&snapshot.source_db, &restored_perpetual_db)?;

    // Snapshot is at epoch 0, so EPOCH_INFO has exactly one entry, which must
    // round-trip into an `EpochInfoV2`.
    let epoch_info = snapshot_reader
        .read_epoch_info()
        .await
        .expect("read_epoch_info");
    assert_eq!(
        epoch_info.entries().len(),
        1,
        "expected one entry per epoch"
    );
    for (i, entry) in epoch_info.entries().iter().enumerate() {
        assert_eq!(entry.last_checkpoint_summary.epoch(), i as u64);
    }
    Ok(())
}

/// Writes the EPOCH_INFO file for `[0, snapshot_epoch]`, reads it back, and
/// asserts every entry round-trips well-formed (one per epoch, in order, with a
/// populated proof bundle) — the writer/reader half of the restore path.
async fn epoch_info_round_trip(
    tmp_dir: &std::path::Path,
    snapshot_epoch: EpochId,
) -> Result<(), anyhow::Error> {
    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("local_dir")),
        ..Default::default()
    };
    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("remote_dir")),
        ..Default::default()
    };

    // 1. CREATE: write the EPOCH_INFO file for epochs `[0, snapshot_epoch]`. The path is
    //    object-independent, so an empty perpetual DB suffices.
    let snapshot_writer = StateSnapshotWriterV1::new(
        &local_store_config,
        &remote_store_config,
        checkpoint_store_with_epochs(snapshot_epoch),
        ChainIdentifier::default(),
        FileCompression::Zstd,
        NonZeroUsize::new(1).unwrap(),
    )
    .await?;
    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(&tmp_dir.join("db"), None));
    insert_keys(&perpetual_db, 0)?;
    let root_accumulator =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db).digest());
    snapshot_writer
        .write_internal(
            snapshot_epoch,
            perpetual_db,
            root_accumulator,
            db_snapshot_taken(),
        )
        .await?;

    // 2. LOAD via `read_epoch_info` (the formal-snapshot restore's EPOCH_INFO-first step): the
    //    reader downloads only the MANIFEST, and `read_epoch_info` then the one EPOCH_INFO file,
    //    verifying sha3 + magic.
    let local_store_read_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("local_dir_read")),
        ..Default::default()
    };
    let snapshot_reader = StateSnapshotReaderV1::new(
        snapshot_epoch,
        &remote_store_config,
        &local_store_read_config,
        NonZeroUsize::new(1).unwrap(),
        MultiProgress::new(),
        false, // skip_reset_local_store
    )
    .await?;
    let epoch_info = snapshot_reader.read_epoch_info().await?;
    assert_eq!(
        snapshot_reader.chain_id(),
        ChainIdentifier::default(),
        "manifest chain_id must round-trip through the snapshot"
    );
    let expected_len = (snapshot_epoch + 1) as usize;
    assert_eq!(
        epoch_info.entries().len(),
        expected_len,
        "EPOCH_INFO must carry one entry per epoch in [0, {snapshot_epoch}]"
    );

    // 3. ASSERT the on-disk entries round-trip well-formed: one per epoch in order, each carrying
    //    its summary and a populated proof bundle. The chain-verified seed into the
    //    CheckpointStore's `epoch_info` (which derives each row's start state from the previous
    //    entry) needs a real boundary and is exercised in `iota-e2e-tests`.
    for (epoch, entry) in epoch_info.entries().iter().enumerate() {
        let epoch = epoch as EpochId;
        assert_eq!(
            entry.last_checkpoint_summary.epoch(),
            epoch,
            "epoch {epoch}: round-tripped summary carries the wrong epoch"
        );
        assert!(
            !entry.next_epoch_start_system_state_objects.is_empty(),
            "epoch {epoch}: next_epoch_start_system_state_objects is empty"
        );
    }
    Ok(())
}

/// Runs the snapshot writer against `stub` and returns the resulting
/// error. Used by the watermark-precondition sub-cases below; collapses
/// the local/remote-store + empty perpetual-DB boilerplate. The watermark
/// check is the first thing `write_internal` does, so the DB content is
/// irrelevant to these cases — an empty DB suffices.
async fn writer_with_stub_returns_err(
    tmp_dir: &std::path::Path,
    snapshot_epoch: u64,
    stub: Arc<CheckpointStore>,
) -> anyhow::Error {
    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("local_dir")),
        ..Default::default()
    };
    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("remote_dir")),
        ..Default::default()
    };
    let snapshot_writer = StateSnapshotWriterV1::new(
        &local_store_config,
        &remote_store_config,
        stub,
        ChainIdentifier::default(),
        FileCompression::None,
        NonZeroUsize::new(1).unwrap(),
    )
    .await
    .expect("snapshot writer setup");
    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(&tmp_dir.join("db"), None));
    let root_accumulator =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db).digest());
    snapshot_writer
        .write_internal(
            snapshot_epoch,
            perpetual_db,
            root_accumulator,
            db_snapshot_taken(),
        )
        .await
        .expect_err("snapshot writer must reject when watermark is insufficient")
}

/// Populated case with compression — exercises the production path.
#[tokio::test]
async fn snapshot_round_trip_populated_zstd() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    snapshot_round_trip(dir.path(), 1000, FileCompression::Zstd).await
}

/// EPOCH_INFO write → read entry round-trip across two epochs.
#[tokio::test]
async fn snapshot_epoch_info_round_trip() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    epoch_info_round_trip(dir.path(), 2).await
}

/// Restoring through [`RestoreWithIndexes`] must build the RPC index store's
/// live-state tables from the same object stream that fills the perpetual
/// tables: the restored live object set matches the source, address-owned
/// objects come back owner-indexed, and the finalize step leaves the store
/// initialized.
#[tokio::test]
async fn snapshot_restore_builds_index_stores() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let tmp_dir = dir.path();

    // A handful of address-owned objects, so the owner index has something
    // to prove (the immutable objects of the other round-trip tests are
    // intentionally not owner-indexed).
    let owner = Address::from_u16(7);
    let mut owned_ids = HashSet::new();
    let snapshot = write_snapshot_of(tmp_dir, FileCompression::Zstd, FILE_MAX_BYTES, |db| {
        let mut id = ObjectId::ZERO;
        for _ in 0..4 {
            db.insert_store_object_v2_test_only(
                Object::with_id_owner_for_testing(id, owner),
                Some(0),
            )?;
            owned_ids.insert(id);
            id = id.next_lexicographical();
        }
        Ok(())
    })
    .await?;
    let mut snapshot_reader = snapshot.reader(snapshot.store(), 1).await?;

    let restored_perpetual_db = Arc::new(AuthorityPerpetualTables::open(
        &tmp_dir.join("restored_db"),
        None,
    ));
    let index_groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    let restorer = Arc::new(RpcIndexesRestorer::open(
        tmp_dir.join(RPC_INDEXES_DIR),
        index_groups.clone(),
        NonZeroUsize::MIN,
    )?);
    let (_abort_handle, abort_registration) = AbortHandle::new_pair();
    snapshot_reader
        .read_to_db(
            &RestoreWithIndexes::new(
                restored_perpetual_db.clone(),
                Some(restorer.clone()),
                NonZeroUsize::MIN,
            ),
            abort_registration,
            None,
        )
        .await?;

    // The tee must not disturb the perpetual-tables restore.
    compare_live_objects(&snapshot.source_db, &restored_perpetual_db)?;

    Arc::into_inner(restorer)
        .expect("the restore target is gone")
        .finalize(0, &*restored_perpetual_db)
        .await?;

    // The restore tool's smoke test must accept a healthy restore.
    RpcIndexesRestorer::verify_restored(
        &tmp_dir.join(RPC_INDEXES_DIR),
        None,
        0,
        owned_ids.len() as u64,
    )
    .await?;

    let reopened =
        RpcIndexesStore::new_without_init(tmp_dir.join(RPC_INDEXES_DIR), None, index_groups);
    let restored_owned_ids: HashSet<ObjectId> = reopened
        .get_owner_objects(
            owner,
            None,
            None,
            10,
            None,
            usize::MAX,
            &restored_perpetual_db,
        )?
        .objects
        .into_iter()
        .map(|(object, _)| object.id())
        .collect();
    assert_eq!(restored_owned_ids, owned_ids);
    Ok(())
}

/// Empty-DB case.
#[tokio::test]
async fn snapshot_round_trip_empty() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    snapshot_round_trip(dir.path(), 0, FileCompression::Zstd).await
}

/// Uncompressed case so the ref-file on-disk size assertion can run directly
/// against the staged file.
#[tokio::test]
async fn snapshot_round_trip_uncompressed() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    snapshot_round_trip(dir.path(), 100, FileCompression::None).await
}

/// Per-object `previous_transaction_checkpoint` round-trip end-to-end:
/// stamped on `StoreObjectV2` at insert time, surfaced by `LiveSetIter`,
/// BCS-encoded into `LiveObject` records in the `.obj` files, decoded by
/// `LiveObjectIter`, and re-stamped onto the restored DB by
/// `bulk_insert_live_objects`. Without this, a regression that e.g.
/// reverted the restore path to stamping `None` would still pass
/// `snapshot_round_trip` (which only compares `object_reference`s) — this
/// test is the focused canary for the per-object checkpoint contract.
#[tokio::test]
async fn snapshot_round_trip_per_object_checkpoint() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let tmp_dir = dir.path();

    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("local_dir")),
        ..Default::default()
    };
    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("remote_dir")),
        ..Default::default()
    };

    let snapshot_writer = StateSnapshotWriterV1::new(
        &local_store_config,
        &remote_store_config,
        checkpoint_store_with_epochs(0),
        ChainIdentifier::default(),
        FileCompression::None,
        NonZeroUsize::new(1).unwrap(),
    )
    .await?;

    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(&tmp_dir.join("db"), None));

    // Insert objects with distinct, recognizable per-object checkpoints.
    // The pattern avoids `0` (the default a buggy restore might stamp).
    // Each object gets a unique value so a swap or off-by-one bug surfaces
    // as a specific mismatch rather than a uniform clobber.
    const NUM_OBJECTS: u64 = 32;
    const CHECKPOINT_BASE: u64 = 0xC0FF_EE00_0000_0000;
    let mut expected: HashMap<ObjectId, Option<u64>> = HashMap::new();
    let mut id = ObjectId::ZERO;
    for i in 0..NUM_OBJECTS {
        let object = Object::immutable_with_id_for_testing(id);
        let checkpoint = CHECKPOINT_BASE | i;
        perpetual_db.insert_store_object_v2_test_only(object, Some(checkpoint))?;
        expected.insert(id, Some(checkpoint));
        id = id.next_lexicographical();
    }

    let root_accumulator =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db).digest());
    snapshot_writer
        .write_internal(
            0,
            perpetual_db.clone(),
            root_accumulator,
            db_snapshot_taken(),
        )
        .await?;

    let local_store_restore_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("local_dir_restore")),
        ..Default::default()
    };
    let mut snapshot_reader = StateSnapshotReaderV1::new(
        0,
        &remote_store_config,
        &local_store_restore_config,
        NonZeroUsize::new(1).unwrap(),
        MultiProgress::new(),
        false,
    )
    .await?;
    let restored_perpetual_db = AuthorityPerpetualTables::open(&tmp_dir.join("restored_db"), None);
    let (_abort_handle, abort_registration) = AbortHandle::new_pair();
    snapshot_reader
        .read(&restored_perpetual_db, abort_registration, None)
        .await?;

    // Read every restored row through `LiveSetIter` and compare against
    // the values written before the snapshot was taken.
    let restored: HashMap<ObjectId, Option<u64>> = restored_perpetual_db
        .iter_live_object_set()
        .map(|live_object| {
            let live_object = live_object.unwrap();
            (
                live_object.object_id(),
                live_object.previous_transaction_checkpoint,
            )
        })
        .collect();
    assert_eq!(
        restored, expected,
        "per-object previous_transaction_checkpoint did not round-trip through the snapshot"
    );
    Ok(())
}

/// Asserts that the snapshot writer rejects a perpetual DB that still
/// contains rows lifted from pre-V2 on-disk format
/// (`previous_transaction_checkpoint == None`). Pre-V2 rows never recorded the
/// containing checkpoint and there is no way to recover it; emitting them into
/// the snapshot file would force downstream consumers to handle unknown
/// checkpoints forever. The writer must fail loudly so an operator who hasn't
/// synced from genesis under V2 sees the problem at publish time, not after
/// the bad snapshot has been uploaded. This test inserts the V2 row with
/// `None` directly to isolate the writer's rejection check; the end-to-end
/// V1->lift->reject pipeline is covered by
/// `snapshot_writer_rejects_literal_v1_row`.
#[tokio::test]
async fn snapshot_writer_rejects_lifted_v1_row() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let tmp_dir = dir.path();

    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("local_dir")),
        ..Default::default()
    };
    let remote_dir = tmp_dir.join("remote_dir");
    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(remote_dir.clone()),
        ..Default::default()
    };

    let snapshot_writer = StateSnapshotWriterV1::new(
        &local_store_config,
        &remote_store_config,
        checkpoint_store_with_epochs(0),
        ChainIdentifier::default(),
        FileCompression::None,
        NonZeroUsize::new(1).unwrap(),
    )
    .await?;

    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(&tmp_dir.join("db"), None));
    // Mix a normal V2 row (Some(seq)) with a lifted-V1 row (None) so the
    // assertion is genuinely about the lifted row triggering the error,
    // not about the DB being empty.
    perpetual_db.insert_store_object_v2_test_only(
        Object::immutable_with_id_for_testing(ObjectId::ZERO),
        Some(42),
    )?;
    let lifted_id = ObjectId::ZERO.next_lexicographical();
    perpetual_db
        .insert_store_object_v2_test_only(Object::immutable_with_id_for_testing(lifted_id), None)?;

    let root_accumulator =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db).digest());
    let err = snapshot_writer
        .write_internal(0, perpetual_db, root_accumulator, db_snapshot_taken())
        .await
        .expect_err("writer must reject a DB containing a lifted V1 row");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("lifted from a pre-V2 store row"),
        "unexpected error chain for lifted V1 row: {msg}"
    );
    // No `.obj` or `.ref` files should reach the remote store: the writer
    // bails out before `LiveObjectSetWriterV1::done()` is called (which is
    // the only path that pushes `FileMetadata` onto the upload channel).
    assert_no_bucket_files(&remote_dir);
    Ok(())
}

/// End-to-end variant of `snapshot_writer_rejects_lifted_v1_row`: inserts a
/// literal `StoreObjectWrapper::V1` row directly into the perpetual `objects`
/// map (bypassing `get_store_object`, which always produces V2), then runs
/// the snapshot writer. The on-read `migrate()` step must lift the row to
/// `StoreObjectV2(None)`, `LiveSetIter` must surface the `None`, and the
/// writer must reject the publish — covering the full V1->lift->reject
/// pipeline as a single assertion.
#[tokio::test]
async fn snapshot_writer_rejects_literal_v1_row() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let tmp_dir = dir.path();

    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("local_dir")),
        ..Default::default()
    };
    let remote_dir = tmp_dir.join("remote_dir");
    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(remote_dir.clone()),
        ..Default::default()
    };

    let snapshot_writer = StateSnapshotWriterV1::new(
        &local_store_config,
        &remote_store_config,
        checkpoint_store_with_epochs(0),
        ChainIdentifier::default(),
        FileCompression::None,
        NonZeroUsize::new(1).unwrap(),
    )
    .await?;

    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(&tmp_dir.join("db"), None));
    // Single literal V1 row. The writer must fail end-to-end.
    perpetual_db
        .insert_store_object_v1_test_only(Object::immutable_with_id_for_testing(ObjectId::ZERO))?;

    let root_accumulator =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db).digest());
    let err = snapshot_writer
        .write_internal(0, perpetual_db, root_accumulator, db_snapshot_taken())
        .await
        .expect_err("writer must reject a DB containing a literal V1 row");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("lifted from a pre-V2 store row"),
        "unexpected error chain for literal V1 row: {msg}"
    );
    assert_no_bucket_files(&remote_dir);
    Ok(())
}

/// Watermark precondition: absent watermark rejects the snapshot. Matched
/// against the full anyhow chain via `{err:#}` because `write_internal` wraps
/// the inner error with a context message.
#[tokio::test]
async fn snapshot_writer_rejects_absent_watermark() {
    let dir = iota_common::tempdir();
    let err = writer_with_stub_returns_err(dir.path(), 0, empty_checkpoint_store()).await;
    let msg = format!("{err:#}");
    assert!(
        msg.contains("epoch_info completeness watermark is absent"),
        "absent-watermark error chain did not match: {msg}"
    );
}

/// Watermark precondition: `Some(h)` with `h < snapshot_epoch` rejects the
/// snapshot. The "watermark is at epoch N, but snapshot_epoch is M" wording is
/// itself part of the operator-facing contract — pin both sides so a rewording
/// that drops one is caught here.
#[tokio::test]
async fn snapshot_writer_rejects_watermark_below_snapshot_epoch() {
    let dir = iota_common::tempdir();
    let err = writer_with_stub_returns_err(dir.path(), 5, checkpoint_store_with_epochs(3)).await;
    let msg = format!("{err:#}");
    assert!(
        msg.contains("epoch_info completeness watermark is at epoch 3"),
        "too-low watermark error chain did not match (epoch 3): {msg}"
    );
    assert!(
        msg.contains("snapshot_epoch is 5"),
        "too-low watermark error chain did not match (snapshot_epoch 5): {msg}"
    );
}

/// Recursively scans `root` and asserts no `.obj` or `.ref` files exist.
fn assert_no_bucket_files(root: &std::path::Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                assert!(
                    ext != "obj" && ext != "ref",
                    "writer emitted a bucket file despite rejecting the input: {}",
                    path.display()
                );
            }
        }
    }
}

/// Negative test: a V2 manifest without an `EPOCH_INFO` entry must be
/// rejected up-front by `StateSnapshotReaderV1::new`. Locks the contract that
/// the manifest's EPOCH_INFO entry is required.
#[tokio::test]
async fn test_v2_manifest_missing_epoch_info_is_rejected() {
    let tmp_dir = iota_common::tempdir();
    let remote_root = tmp_dir.path().join("remote_dir");
    let epoch_dir = remote_root.join("epoch_0");
    fs::create_dir_all(&epoch_dir).unwrap();

    // Manifest with file_metadata containing a bogus reference entry but no
    // EPOCH_INFO. The reader should reject this up-front.
    let manifest = Manifest::V2(ManifestV2 {
        snapshot_version: 2,
        address_length: ObjectId::LENGTH as u64,
        file_metadata: vec![FileMetadata {
            file_type: FileType::Reference,
            bucket_num: 1,
            part_num: 1,
            file_compression: FileCompression::None,
            sha3_digest: [0u8; 32],
        }],
        epoch: 0,
        chain_id: ChainIdentifier::default(),
    });
    let manifest_path = epoch_dir.join("MANIFEST");
    write_manifest_file(&manifest_path, &manifest).unwrap();

    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(remote_root),
        ..Default::default()
    };
    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.path().join("local_dir_restore")),
        ..Default::default()
    };

    let result = StateSnapshotReaderV1::new(
        0,
        &remote_store_config,
        &local_store_config,
        NonZeroUsize::new(1).unwrap(),
        MultiProgress::new(),
        false,
    )
    .await;
    let err = result
        .err()
        .expect("missing EPOCH_INFO must be rejected by the reader");
    assert!(
        err.to_string()
            .contains("V2 manifest missing required EPOCH_INFO entry"),
        "expected EPOCH_INFO-missing error, got: {err}"
    );
}

/// Writes a freestanding MANIFEST file in the same on-disk format as
/// `StateSnapshotWriterV1::write_manifest`: 4-byte big-endian magic, BCS
/// payload, 32-byte sha3 trailer over (magic + bcs).
fn write_manifest_file(path: &std::path::Path, manifest: &Manifest) -> std::io::Result<()> {
    let mut magic_buf = [0u8; MAGIC_BYTES];
    BigEndian::write_u32(&mut magic_buf, MANIFEST_FILE_MAGIC);
    let body = bcs::to_bytes(manifest).expect("manifest serialization");
    let mut hasher = Sha3_256::default();
    hasher.update(magic_buf);
    hasher.update(&body);
    let sha3 = hasher.finalize().digest;

    let mut f = fs::File::create(path)?;
    f.write_all(&magic_buf)?;
    f.write_all(&body)?;
    f.write_all(&sha3)?;
    f.sync_data()?;
    Ok(())
}

/// Locks the on-disk format of the `EPOCH_INFO` file body: BCS-encoding
/// `EpochInfo::V1` must use variant tag `0`, and `entries` must round-trip
/// with its length and per-slot ordering preserved.
///
/// The end-to-end payload (writer → BCS → file → BCS → reader) is covered
/// by `snapshot_round_trip`'s EPOCH_INFO assertion. This test exercises
/// the discriminant and `Vec` framing in isolation so an on-disk-format
/// regression that decouples from the writer (e.g. someone adds an
/// `EpochInfoV2` variant before `V1`) is caught even if the writer path
/// is healthy.
#[test]
fn epoch_info_v1_bcs_round_trip() {
    // Three entries with distinct epoch numbers so a Vec-reordering bug
    // surfaces as a per-slot mismatch below.
    let epoch_info = EpochInfo::V1(EpochInfoV1 {
        entries: vec![
            fully_populated_snapshot_epoch_entry(0),
            fully_populated_snapshot_epoch_entry(1),
            fully_populated_snapshot_epoch_entry(2),
        ],
    });
    let bytes = bcs::to_bytes(&epoch_info).unwrap();
    assert_eq!(
        bytes[0], 0,
        "EpochInfo::V1 must remain at BCS discriminant 0"
    );

    let decoded: EpochInfo = bcs::from_bytes(&bytes).unwrap();
    let EpochInfo::V1(decoded_v1) = decoded;
    assert_eq!(decoded_v1.entries.len(), 3);
    // Per-entry summary carries the epoch number, so this asserts the
    // Vec ordering is preserved across BCS round-trip.
    for (i, entry) in decoded_v1.entries.iter().enumerate() {
        assert_eq!(entry.last_checkpoint_summary.epoch(), i as EpochId);
    }
}

/// Locks the BCS field order of `EpochInfoV1Entry` against silent
/// reordering. BCS encodes struct fields in declaration order, so
/// swapping any two fields would silently change the on-disk EPOCH_INFO
/// file layout and break every existing snapshot consumer.
///
/// Asserts that `bcs(entry)` equals the concatenation of the per-field BCS
/// encodings in declaration order. This both verifies the relative order of
/// the fields and detects any encoding-shape change in the inner types.
#[test]
fn snapshot_epoch_info_field_order_is_locked() {
    let entry = EpochInfoV1Entry {
        last_checkpoint_summary: fully_populated_checkpoint_summary(0),
        last_checkpoint_contents: test_checkpoint_contents(),
        end_of_epoch_tx_effects: test_end_of_epoch_tx_effects(),
        end_of_epoch_tx_events: TransactionEvents::default(),
        // Distinct payload so a misordered field would be obvious.
        next_epoch_start_system_state_objects: vec![vec![0xAA, 0xBB, 0xCC, 0xDD]],
    };

    let entry_bytes = bcs::to_bytes(&entry).expect("entry serialization");

    let mut expected = Vec::with_capacity(entry_bytes.len());
    expected.extend_from_slice(
        &bcs::to_bytes(&entry.last_checkpoint_summary).expect("summary serialization"),
    );
    expected.extend_from_slice(
        &bcs::to_bytes(&entry.last_checkpoint_contents).expect("contents serialization"),
    );
    expected.extend_from_slice(
        &bcs::to_bytes(&entry.end_of_epoch_tx_effects).expect("effects serialization"),
    );
    expected.extend_from_slice(
        &bcs::to_bytes(&entry.end_of_epoch_tx_events).expect("events serialization"),
    );
    expected.extend_from_slice(
        &bcs::to_bytes(&entry.next_epoch_start_system_state_objects)
            .expect("objects serialization"),
    );

    assert_eq!(
        entry_bytes, expected,
        "EpochInfoV1Entry BCS layout changed; re-anchor this test only if \
         the schema change is deliberate and reviewers have signed off"
    );
}

/// A valid `EPOCH_INFO` for epochs `[0, snapshot_epoch]`, certified by the
/// fixed test validator set with the committee handed forward at every close.
fn signed_epoch_info(snapshot_epoch: EpochId) -> EpochInfo {
    EpochInfo::V1(EpochInfoV1 {
        entries: (0..=snapshot_epoch)
            .map(fully_populated_snapshot_epoch_entry)
            .collect(),
    })
}

/// A wrong-network snapshot is rejected on the chain id, before any per-entry
/// work — so this case needs no valid proof bundle. The committee-chain walk,
/// proof-bundle anchoring, and per-link tamper cases require a real epoch
/// boundary and are covered in `iota-e2e-tests`.
#[test]
fn verify_epoch_info_chain_rejects_wrong_chain_id() {
    let err = verify_epoch_info_chain(
        signed_epoch_info(1),
        1,
        test_committee_at(0),
        test_system_state(),
        ChainIdentifier::default(),
        ChainIdentifier::from(CheckpointDigest::new([7; 32])),
    )
    .expect_err("a foreign chain id must be rejected");
    assert!(err.to_string().contains("chain_id"), "got: {err}");
}

/// Entries must be the contiguous epochs from 0: a first entry that is not
/// epoch 0 is rejected at the contiguity check, before any per-entry proof
/// work — so this needs no valid proof bundle.
#[test]
fn verify_epoch_info_chain_rejects_non_contiguous_entries() {
    let EpochInfo::V1(mut info) = signed_epoch_info(2);
    info.entries.remove(0); // entries now start at epoch 1, not 0
    let err = verify_epoch_info_chain(
        EpochInfo::V1(info),
        1,
        test_committee_at(0),
        test_system_state(),
        ChainIdentifier::default(),
        ChainIdentifier::default(),
    )
    .expect_err("non-contiguous entries must be rejected");
    assert!(
        err.to_string().contains("carries a summary for epoch"),
        "got: {err}"
    );
}

/// An empty `EPOCH_INFO` covers no epoch at all. It is rejected on the entry
/// count, before any per-entry proof work, so it needs no valid proof bundle.
#[test]
fn verify_epoch_info_chain_rejects_empty_entries() {
    let err = verify_epoch_info_chain(
        EpochInfo::V1(EpochInfoV1 { entries: vec![] }),
        0,
        test_committee_at(0),
        test_system_state(),
        ChainIdentifier::default(),
        ChainIdentifier::default(),
    )
    .expect_err("an empty EPOCH_INFO must be rejected");
    assert!(err.to_string().contains("carries 0 entries"), "got: {err}");
}

/// Entries that stop before the requested epoch would restore an earlier epoch:
/// they are rejected on the entry count, before any per-entry proof work.
#[test]
fn verify_epoch_info_chain_rejects_truncated_entries() {
    let err = verify_epoch_info_chain(
        signed_epoch_info(1),
        2,
        test_committee_at(0),
        test_system_state(),
        ChainIdentifier::default(),
        ChainIdentifier::default(),
    )
    .expect_err("entries that stop before the requested epoch must be rejected");
    assert!(err.to_string().contains("carries 2 entries"), "got: {err}");
}

/// Entries that run past the requested epoch would restore a later epoch: they
/// are rejected on the entry count, before any per-entry proof work.
#[test]
fn verify_epoch_info_chain_rejects_entries_past_the_requested_epoch() {
    let err = verify_epoch_info_chain(
        signed_epoch_info(2),
        1,
        test_committee_at(0),
        test_system_state(),
        ChainIdentifier::default(),
        ChainIdentifier::default(),
    )
    .expect_err("entries that run past the requested epoch must be rejected");
    assert!(err.to_string().contains("carries 3 entries"), "got: {err}");
}

/// `epoch_info_v2_row` derives every non-stored `EpochInfoV2` field: the
/// `epoch` from the signed summary, the `end_*` from the embedded entry, the
/// system-state fields from the start system state. The chain-verify path that
/// feeds it real entries is exercised in `iota-e2e-tests`.
#[test]
fn epoch_info_v2_row_derives_fields() {
    use iota_types::iota_system_state::IotaSystemStateTrait;

    let entry = fully_populated_snapshot_epoch_entry(3);
    let system_state = test_system_state();
    let start_checkpoint = 7;
    let row = crate::epoch_info_v2_row(entry.clone(), system_state.clone(), start_checkpoint);

    assert_eq!(row.epoch, 3, "epoch comes from the entry's signed summary");
    assert_eq!(row.start_checkpoint, start_checkpoint);
    // `end_*` derived from the signed last-checkpoint summary.
    assert_eq!(
        row.end_checkpoint(),
        Some(entry.last_checkpoint_summary.data().sequence_number()),
    );
    assert_eq!(
        row.end_timestamp_ms(),
        Some(entry.last_checkpoint_summary.data().timestamp_ms),
    );
    // System-state fields derived from the start system state.
    assert_eq!(row.protocol_version(), system_state.protocol_version());
    assert_eq!(
        row.reference_gas_price(),
        system_state.reference_gas_price()
    );
    assert_eq!(
        row.start_timestamp_ms,
        system_state.epoch_start_timestamp_ms()
    );
}

/// An open (not-yet-indexed) row has no `epoch_close_proof`, so it is not
/// finalized and its `end_*` helpers return `None`. The finalized values are
/// covered by `epoch_info_v2_row_derives_fields`.
#[test]
fn open_row_has_no_end_fields() {
    let open = EpochInfoV2 {
        epoch_close_proof: None,
        ..fully_populated_epoch_info(2)
    };
    assert!(!open.is_finalized());
    assert_eq!(open.end_checkpoint(), None);
    assert_eq!(open.end_timestamp_ms(), None);
}

/// A remote epoch directory that cannot be cleared fails the epoch, and the
/// same epoch writes cleanly on the next attempt.
#[tokio::test]
async fn a_failed_remote_clear_fails_the_epoch_and_leaves_it_retryable() -> Result<(), anyhow::Error>
{
    let dir = iota_common::tempdir();
    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(
        &dir.path().join("store"),
        None,
    ));
    insert_keys(&perpetual_db, 10)?;
    let ecmh_digest =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db).digest());

    let checkpoint_store = checkpoint_store_with_epochs(0);
    insert_end_of_epoch_zero_checkpoint(&checkpoint_store, ecmh_digest);

    let remote_dir = dir.path().join("remote");
    fs::create_dir_all(&remote_dir)?;
    let remote = Arc::new(ListingFailsStore {
        inner: file_store(&remote_dir),
        fail_listing: AtomicBool::new(true),
    });
    let uploader = test_uploader_with_remote(
        &dir.path().join("staging"),
        remote.clone(),
        checkpoint_store,
        perpetual_db.clone(),
    );
    let request = || EpochEndDbSnapshotRequest {
        epoch: 0,
        db_snapshot_taken: db_snapshot_taken(),
        permit: Arc::new(Semaphore::new(1))
            .try_acquire_owned()
            .expect("a fresh permit"),
    };

    let err = uploader
        .write_state_snapshot(request())
        .await
        .expect_err("a snapshot whose remote directory could not be cleared must fail");
    assert!(
        format!("{err:#}").contains("clear the remote dir"),
        "{err:#}"
    );

    remote.fail_listing.store(false, Ordering::Relaxed);
    uploader.write_state_snapshot(request()).await?;
    assert!(
        remote_dir.join("epoch_0").join(SUCCESS_MARKER).exists(),
        "the retry must publish the snapshot",
    );
    Ok(())
}

/// The writer abandons an epoch whose boundary has stopped waiting for the
/// database snapshot.
#[tokio::test]
async fn a_writer_abandons_an_epoch_no_boundary_is_waiting_for() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(
        &dir.path().join("store"),
        None,
    ));
    insert_keys(&perpetual_db, 10)?;
    let ecmh_digest =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db).digest());

    let checkpoint_store = checkpoint_store_with_epochs(0);
    insert_end_of_epoch_zero_checkpoint(&checkpoint_store, ecmh_digest);

    // A snapshot of this epoch published earlier, for example by another run.
    let remote_dir = dir.path().join("remote");
    let published = remote_dir.join("epoch_0");
    fs::create_dir_all(&published)?;
    fs::write(published.join(SUCCESS_MARKER), b"from an earlier run")?;

    let uploader = test_uploader(
        &dir.path().join("staging"),
        &remote_dir,
        checkpoint_store,
        perpetual_db.clone(),
    );

    // The boundary gave up: the receiver is gone before the writer starts.
    let (db_snapshot_taken, db_snapshot_is_taken) = oneshot::channel();
    drop(db_snapshot_is_taken);

    let err = uploader
        .write_state_snapshot(EpochEndDbSnapshotRequest {
            epoch: 0,
            db_snapshot_taken,
            permit: Arc::new(Semaphore::new(1))
                .try_acquire_owned()
                .expect("a fresh permit"),
        })
        .await
        .expect_err("a snapshot nobody is waiting for must not be written");
    assert!(err.is::<BoundaryStoppedWaiting>(), "{err:#}");

    assert_eq!(
        fs::read(published.join(SUCCESS_MARKER))?,
        b"from an earlier run",
        "an abandoned epoch must leave the published snapshot alone",
    );
    Ok(())
}

/// The uploader writes and uploads the snapshot of the epoch it is handed,
/// and signals the boundary once its database snapshot exists.
#[tokio::test]
async fn uploader_writes_the_snapshot_of_a_requested_epoch() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(
        &dir.path().join("store"),
        None,
    ));
    let next_id = insert_keys_from(&perpetual_db, ObjectId::ZERO, 10)?;
    let ecmh_digest =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db).digest());

    let checkpoint_store = checkpoint_store_with_epochs(0);
    insert_end_of_epoch_zero_checkpoint(&checkpoint_store, ecmh_digest);

    let remote_dir = dir.path().join("remote");
    let uploader = test_uploader(
        &dir.path().join("staging"),
        &remote_dir,
        checkpoint_store,
        perpetual_db.clone(),
    );

    let (db_snapshot_taken, db_snapshot_is_taken) = oneshot::channel();
    let writing = tokio::spawn({
        let uploader = uploader.clone();
        async move {
            uploader
                .write_state_snapshot(EpochEndDbSnapshotRequest {
                    epoch: 0,
                    db_snapshot_taken,
                    permit: Arc::new(Semaphore::new(1))
                        .try_acquire_owned()
                        .expect("a fresh permit"),
                })
                .await
        }
    });

    // Awaited while the write is still in flight, so it shows the signal is
    // sent rather than only that the sender was not dropped.
    db_snapshot_is_taken
        .await
        .expect("the writer must signal once the database snapshot exists");

    // Writes made while the writer holds its snapshot must not reach the
    // scan, which has to match the commitment taken before them. This races
    // with the scan, so it is only a smoke test.
    insert_keys_from(&perpetual_db, next_id, 10)?;

    writing.await??;
    assert!(
        remote_dir.join("epoch_0").join(SUCCESS_MARKER).exists(),
        "snapshot upload must leave a _SUCCESS marker in the remote epoch dir"
    );
    Ok(())
}

/// A snapshot written to a file-backed remote store.
struct WrittenSnapshot {
    remote_dir: PathBuf,
    restore_dir: PathBuf,
    source_db: Arc<AuthorityPerpetualTables>,
    num_objects: u64,
    num_partitions: usize,
}

impl WrittenSnapshot {
    /// The remote store the snapshot was written to.
    fn store(&self) -> Arc<dyn ObjectStoreGetExt> {
        Arc::new(file_store(&self.remote_dir))
    }

    /// Like [`Self::store`], observed and shaped by the test.
    fn observed_store(&self) -> ObservedStore {
        ObservedStore::new(file_store(&self.remote_dir))
    }

    /// A reader that downloads the snapshot from `remote`, with
    /// `num_parallel_downloads` downloads at once.
    async fn reader(
        &self,
        remote: Arc<dyn ObjectStoreGetExt>,
        num_parallel_downloads: usize,
    ) -> Result<StateSnapshotReaderV1, anyhow::Error> {
        self.reader_with_reset(remote, num_parallel_downloads, false)
            .await
    }

    /// Like [`Self::reader`]; with `skip_reset_local_store`, the reader
    /// continues an earlier read from the same staging directory.
    async fn reader_with_reset(
        &self,
        remote: Arc<dyn ObjectStoreGetExt>,
        num_parallel_downloads: usize,
        skip_reset_local_store: bool,
    ) -> Result<StateSnapshotReaderV1, anyhow::Error> {
        let local_store_restore_config = ObjectStoreConfig {
            object_store: Some(ObjectStoreType::File),
            directory: Some(self.restore_dir.clone()),
            ..Default::default()
        };
        StateSnapshotReaderV1::new_from_store(
            0,
            remote,
            &local_store_restore_config,
            NonZeroUsize::new(num_parallel_downloads).unwrap(),
            MultiProgress::with_draw_target(ProgressDrawTarget::hidden()),
            skip_reset_local_store,
        )
        .await
    }
}

/// Writes a snapshot of `num_objects` immutable objects, cutting object files
/// at `file_max_bytes`, into `tmp_dir/remote_dir`.
async fn write_snapshot(
    tmp_dir: &std::path::Path,
    num_objects: u64,
    file_compression: FileCompression,
    file_max_bytes: usize,
) -> Result<WrittenSnapshot, anyhow::Error> {
    write_snapshot_of(tmp_dir, file_compression, file_max_bytes, |db| {
        insert_keys(db, num_objects)
    })
    .await
}

/// Like [`write_snapshot`], with the objects put into the source tables by
/// `populate`.
async fn write_snapshot_of(
    tmp_dir: &std::path::Path,
    file_compression: FileCompression,
    file_max_bytes: usize,
    populate: impl FnOnce(&AuthorityPerpetualTables) -> Result<(), anyhow::Error>,
) -> Result<WrittenSnapshot, anyhow::Error> {
    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(tmp_dir.join("local_dir")),
        ..Default::default()
    };
    let remote_dir = tmp_dir.join("remote_dir");
    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(remote_dir.clone()),
        ..Default::default()
    };
    let snapshot_writer = StateSnapshotWriterV1::new(
        &local_store_config,
        &remote_store_config,
        checkpoint_store_with_epochs(0),
        ChainIdentifier::default(),
        file_compression,
        NonZeroUsize::new(1).unwrap(),
    )
    .await?
    .with_file_max_bytes(file_max_bytes);
    let source_db = Arc::new(AuthorityPerpetualTables::open(&tmp_dir.join("db"), None));
    populate(&source_db)?;
    let root_accumulator =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&source_db).digest());
    snapshot_writer
        .write_internal(0, source_db.clone(), root_accumulator, db_snapshot_taken())
        .await?;

    Ok(WrittenSnapshot {
        num_objects: source_db.iter_live_object_set().count() as u64,
        num_partitions: object_file_paths(&remote_dir)?.len(),
        remote_dir,
        restore_dir: tmp_dir.join("local_dir_restore"),
        source_db,
    })
}

/// The paths of the object files of the snapshot in `remote_dir`.
fn object_file_paths(remote_dir: &std::path::Path) -> Result<Vec<PathBuf>, anyhow::Error> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(remote_dir.join("epoch_0"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "obj") {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// Writes a snapshot of 60 immutable objects in several partitions, none of
/// them without objects.
async fn write_several_partitions_snapshot(
    tmp_dir: &std::path::Path,
) -> Result<WrittenSnapshot, anyhow::Error> {
    write_several_partitions_snapshot_of(tmp_dir, |db| insert_keys(db, 60)).await
}

/// Like [`write_several_partitions_snapshot`], with the objects put into the
/// source tables by `populate`.
async fn write_several_partitions_snapshot_of(
    tmp_dir: &std::path::Path,
    populate: impl FnOnce(&AuthorityPerpetualTables) -> Result<(), anyhow::Error>,
) -> Result<WrittenSnapshot, anyhow::Error> {
    /// Small enough that a few dozen test objects span several object files.
    const SMALL_FILE_MAX_BYTES: usize = 1024;
    let snapshot = write_snapshot_of(
        tmp_dir,
        FileCompression::Zstd,
        SMALL_FILE_MAX_BYTES,
        populate,
    )
    .await?;
    assert!(
        snapshot.num_partitions >= 6,
        "the fixture must span several partitions, got {}",
        snapshot.num_partitions
    );
    // A file with nothing but its header has no digest entry, which the
    // reader does not handle. The size is checked after decompression.
    for path in object_file_paths(&snapshot.remote_dir)? {
        let mut contents = Vec::new();
        FileCompression::Zstd
            .decompress(&path)?
            .read_to_end(&mut contents)?;
        assert!(
            contents.len() > MAGIC_BYTES,
            "the fixture wrote an object file without objects: {path:?}"
        );
    }
    Ok(snapshot)
}

/// Reads the snapshot into `restore_target` and returns the union of the
/// partial state hashes the reader reported, with the number of objects they
/// cover.
async fn read_with_partial_hashes(
    reader: &mut StateSnapshotReaderV1,
    restore_target: &impl Restore,
) -> Result<(GlobalStateHash, u64), anyhow::Error> {
    read_counting_partial_hashes(reader, restore_target, Arc::default()).await
}

/// Like [`read_with_partial_hashes`], and counts the partial hashes in
/// `num_partials_seen` as they arrive.
async fn read_counting_partial_hashes(
    reader: &mut StateSnapshotReaderV1,
    restore_target: &impl Restore,
    num_partials_seen: Arc<AtomicUsize>,
) -> Result<(GlobalStateHash, u64), anyhow::Error> {
    let (_abort_handle, abort_registration) = AbortHandle::new_pair();
    let (partials_sender, mut partials_receiver) = mpsc::channel(1);
    let (completion_sender, completion_receiver) = oneshot::channel();
    let accumulator = tokio::spawn(async move {
        let mut union = GlobalStateHash::default();
        let mut num_objects = 0u64;
        while let Some((partial, partial_num_objects)) = partials_receiver.recv().await {
            num_partials_seen.fetch_add(1, Ordering::SeqCst);
            union.union(&partial);
            num_objects += partial_num_objects;
        }
        (union, num_objects)
    });
    reader
        .read_to_db(
            restore_target,
            abort_registration,
            Some(StateAccumulatorSender {
                partials: partials_sender,
                completion: completion_sender,
            }),
        )
        .await?;
    completion_receiver.await?;
    Ok(accumulator.await?)
}

/// Restores a snapshot of several partitions with `num_parallel_downloads`
/// downloads at once, and checks the restored objects and the partial state
/// hashes.
async fn several_partitions_round_trip(num_parallel_downloads: usize) -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let snapshot = write_several_partitions_snapshot(dir.path()).await?;
    let mut reader = snapshot
        .reader(snapshot.store(), num_parallel_downloads)
        .await?;
    let restored_db = AuthorityPerpetualTables::open(&dir.path().join("restored_db"), None);
    let (partial_hashes, partial_num_objects) =
        read_with_partial_hashes(&mut reader, &restored_db).await?;

    compare_live_objects(&snapshot.source_db, &restored_db)?;
    assert_eq!(partial_num_objects, snapshot.num_objects);
    assert_eq!(
        partial_hashes.digest(),
        accumulate_live_object_set(&snapshot.source_db).digest(),
        "the union of the partial hashes must equal the hash of the live object set"
    );
    Ok(())
}

#[tokio::test]
async fn several_partitions_round_trip_with_one_download() -> Result<(), anyhow::Error> {
    several_partitions_round_trip(1).await
}

#[tokio::test]
async fn several_partitions_round_trip_with_three_downloads() -> Result<(), anyhow::Error> {
    several_partitions_round_trip(3).await
}

/// How long a test waits for something before it fails.
const WAIT_LIMIT: Duration = Duration::from_secs(10);

/// How often a test checks whether what it waits for has happened.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// A remote store that serves every file from `inner`, counts the downloads
/// of each file, and counts and shapes the downloads of object files (`.obj`):
/// it can delay them, hold every download after the first `gate_after` ones
/// until [`Self::open_gate`], fail one of them, or panic in every one of them.
struct ObservedStore {
    inner: Arc<DynObjectStore>,
    delay: Duration,
    gate_after: Option<usize>,
    gate: watch::Sender<bool>,
    fail_download: Option<usize>,
    // For each file that fails with a transient error: the index of a download
    // of it, and how many of its attempts fail.
    transient_failures: Vec<(usize, usize)>,
    fail_every_download: bool,
    fail_every_download_after_its_bytes: bool,
    // For each path suffix: how many attempts of each file with it fail, and
    // the HTTP status they fail with, if any.
    failing_attempts_of: Vec<(&'static str, usize, Option<http::StatusCode>)>,
    // The path of each file of `transient_failures`, and how many of its
    // attempts fail.
    transiently_failing_paths: Mutex<HashMap<String, usize>>,
    // An object file download that would make more than this many run at once
    // fails with HTTP 429.
    throttle_above: Option<usize>,
    num_throttled: AtomicUsize,
    // The most object file downloads in flight at the start of one that started
    // after the gate opened, when throttling is on.
    max_num_downloads_in_flight_after_gate_opened: AtomicUsize,
    // Every download attempt of every file, in the order they started.
    download_log: Mutex<Vec<String>>,
    download_failed: AtomicBool,
    panic_on_download: bool,
    // Served from memory instead of `inner`, keyed by path.
    preloaded_files: Option<HashMap<String, bytes::Bytes>>,
    before_first_download: Option<Box<dyn Fn() + Send + Sync>>,
    num_downloads_started: AtomicUsize,
    num_downloads_finished: AtomicUsize,
    num_downloads_in_flight: AtomicUsize,
    max_num_downloads_in_flight: AtomicUsize,
    // Downloaded, and not yet through `Restore::insert_partition`.
    num_held_partitions: AtomicUsize,
    max_num_held_partitions: AtomicUsize,
}

impl ObservedStore {
    fn new(inner: Arc<DynObjectStore>) -> Self {
        Self {
            inner,
            delay: Duration::ZERO,
            gate_after: None,
            gate: watch::Sender::new(true),
            fail_download: None,
            transient_failures: Vec::new(),
            fail_every_download: false,
            fail_every_download_after_its_bytes: false,
            failing_attempts_of: Vec::new(),
            transiently_failing_paths: Mutex::new(HashMap::new()),
            throttle_above: None,
            num_throttled: AtomicUsize::new(0),
            max_num_downloads_in_flight_after_gate_opened: AtomicUsize::new(0),
            download_log: Mutex::new(Vec::new()),
            download_failed: AtomicBool::new(false),
            panic_on_download: false,
            preloaded_files: None,
            before_first_download: None,
            num_downloads_started: AtomicUsize::new(0),
            num_downloads_finished: AtomicUsize::new(0),
            num_downloads_in_flight: AtomicUsize::new(0),
            max_num_downloads_in_flight: AtomicUsize::new(0),
            num_held_partitions: AtomicUsize::new(0),
            max_num_held_partitions: AtomicUsize::new(0),
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn with_gate_after(mut self, num_downloads: usize) -> Self {
        self.gate_after = Some(num_downloads);
        self.gate = watch::Sender::new(false);
        self
    }

    /// The download that starts as number `index` (from 0) fails with a
    /// permanent error.
    fn with_failing_download(mut self, index: usize) -> Self {
        self.fail_download = Some(index);
        self
    }

    /// The first `count` attempts of the file whose download starts as number
    /// `index` (from 0) fail with a transient error. Each call adds one such
    /// file.
    fn with_transient_failures(mut self, index: usize, count: usize) -> Self {
        self.transient_failures.push((index, count));
        self
    }

    /// The files whose attempts [`Self::with_transient_failures`] makes fail.
    fn transiently_failing_paths(&self) -> BTreeSet<String> {
        self.transiently_failing_paths
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    /// Every attempt of every object file download fails with a transient
    /// error.
    fn with_every_download_failing(mut self) -> Self {
        self.fail_every_download = true;
        self
    }

    /// Every attempt of every object file download receives the bytes of the
    /// file and then fails with a transient error.
    fn with_every_download_failing_after_its_bytes(mut self) -> Self {
        self.fail_every_download_after_its_bytes = true;
        self
    }

    /// The first `count` download attempts of each file whose path ends with
    /// `suffix` fail at once: with HTTP `status` if it is given, otherwise
    /// with a transient error. Unlike the other settings, this one also
    /// applies to files that are not object files.
    fn with_failing_attempts_of(
        mut self,
        suffix: &'static str,
        count: usize,
        status: Option<http::StatusCode>,
    ) -> Self {
        self.failing_attempts_of.push((suffix, count, status));
        self
    }

    /// A download attempt of an object file that would make more than
    /// `max_in_flight` of them run at once fails at once with HTTP 429, before
    /// the gate.
    fn with_throttling_above(mut self, max_in_flight: usize) -> Self {
        self.throttle_above = Some(max_in_flight);
        self
    }

    /// How many download attempts [`Self::with_throttling_above`] failed.
    fn num_throttled(&self) -> usize {
        self.num_throttled.load(Ordering::SeqCst)
    }

    /// The most object file downloads in flight at the start of a download
    /// that started after the gate opened, itself included, when
    /// [`Self::with_throttling_above`] is set.
    fn max_num_downloads_in_flight_after_gate_opened(&self) -> usize {
        self.max_num_downloads_in_flight_after_gate_opened
            .load(Ordering::SeqCst)
    }

    /// Every download attempt of every file, in the order they started.
    fn download_log(&self) -> Vec<String> {
        self.download_log.lock().unwrap().clone()
    }

    /// How many download attempts of `path` started.
    fn num_downloads_of(&self, path: &str) -> usize {
        self.download_log
            .lock()
            .unwrap()
            .iter()
            .filter(|logged| *logged == path)
            .count()
    }

    /// Every download attempt of an object file, in the order they started.
    fn object_file_download_log(&self) -> Vec<String> {
        self.download_log()
            .into_iter()
            .filter(|path| path.ends_with(".obj"))
            .collect()
    }

    /// How many download attempts of object files started.
    fn num_object_file_downloads(&self) -> usize {
        self.download_log
            .lock()
            .unwrap()
            .iter()
            .filter(|logged| logged.ends_with(".obj"))
            .count()
    }

    fn with_panic_on_download(mut self) -> Self {
        self.panic_on_download = true;
        self
    }

    fn with_preloaded_files(mut self, files: HashMap<String, bytes::Bytes>) -> Self {
        self.preloaded_files = Some(files);
        self
    }

    /// `hook` runs when the first download starts, on the thread that polls it.
    #[cfg(not(msim))]
    fn with_before_first_download(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.before_first_download = Some(Box::new(hook));
        self
    }

    fn download_failed(&self) -> bool {
        self.download_failed.load(Ordering::SeqCst)
    }

    fn open_gate(&self) {
        self.gate.send_replace(true);
    }

    fn num_downloads_finished(&self) -> usize {
        self.num_downloads_finished.load(Ordering::SeqCst)
    }

    fn num_held_partitions(&self) -> usize {
        self.num_held_partitions.load(Ordering::SeqCst)
    }

    fn num_downloads_in_flight(&self) -> usize {
        self.num_downloads_in_flight.load(Ordering::SeqCst)
    }

    fn max_num_downloads_in_flight(&self) -> usize {
        self.max_num_downloads_in_flight.load(Ordering::SeqCst)
    }

    fn max_num_held_partitions(&self) -> usize {
        self.max_num_held_partitions.load(Ordering::SeqCst)
    }

    fn partition_inserted(&self) {
        self.num_held_partitions.fetch_sub(1, Ordering::SeqCst);
    }
}

impl std::fmt::Display for ObservedStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ObservedStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStoreGetExt for ObservedStore {
    async fn get_bytes(&self, src: &ObjectPath) -> anyhow::Result<bytes::Bytes> {
        self.get_bytes_with_progress(src, &|_| {}).await
    }

    async fn get_bytes_with_progress(
        &self,
        src: &ObjectPath,
        on_bytes: &(dyn Fn(u64) + Send + Sync),
    ) -> anyhow::Result<bytes::Bytes> {
        let inner: &dyn ObjectStoreGetExt = &self.inner;
        let num_earlier_attempts = {
            let mut download_log = self.download_log.lock().unwrap();
            let num_earlier_attempts = download_log
                .iter()
                .filter(|logged| *logged == src.as_ref())
                .count();
            download_log.push(src.to_string());
            num_earlier_attempts
        };
        if let Some(&(_, _, status)) = self.failing_attempts_of.iter().find(|(suffix, count, _)| {
            src.as_ref().ends_with(suffix) && num_earlier_attempts < *count
        }) {
            return Err(match status {
                Some(status) => status_error(src, status),
                None => anyhow::anyhow!("connection reset by the test"),
            });
        }
        if !src.as_ref().ends_with(".obj") {
            return inner.get_bytes_with_progress(src, on_bytes).await;
        }
        let _in_flight = InProgress::start(
            &self.num_downloads_in_flight,
            &self.max_num_downloads_in_flight,
        );
        assert!(
            !self.panic_on_download,
            "download panic injected by the test"
        );
        let started = self.num_downloads_started.fetch_add(1, Ordering::SeqCst);
        if started == 0 {
            if let Some(hook) = &self.before_first_download {
                hook();
            }
        }
        if let Some(max_in_flight) = self.throttle_above {
            let num_in_flight = self.num_downloads_in_flight();
            if *self.gate.borrow() {
                self.max_num_downloads_in_flight_after_gate_opened
                    .fetch_max(num_in_flight, Ordering::SeqCst);
            }
            if num_in_flight > max_in_flight {
                self.num_throttled.fetch_add(1, Ordering::SeqCst);
                return Err(status_error(src, http::StatusCode::TOO_MANY_REQUESTS));
            }
        }
        if self.fail_download == Some(started) {
            self.download_failed.store(true, Ordering::SeqCst);
            return Err(status_error(src, http::StatusCode::NOT_FOUND));
        }
        if self.fail_every_download {
            return Err(anyhow::anyhow!("connection reset by the test"));
        }
        {
            let mut failing_paths = self.transiently_failing_paths.lock().unwrap();
            if let Some(&(_, count)) = self
                .transient_failures
                .iter()
                .find(|&&(index, _)| index == started)
            {
                failing_paths.insert(src.to_string(), count);
            }
            if failing_paths
                .get(src.as_ref())
                .is_some_and(|&count| num_earlier_attempts < count)
            {
                return Err(anyhow::anyhow!("connection reset by the test"));
            }
        }
        if self.gate_after.is_some_and(|after| started >= after) {
            self.gate
                .subscribe()
                .wait_for(|open| *open)
                .await
                .expect("the gate sender lives as long as the store");
        }
        tokio::time::sleep(self.delay).await;
        let bytes = match &self.preloaded_files {
            Some(files) => {
                let bytes = files[src.as_ref()].clone();
                on_bytes(bytes.len() as u64);
                bytes
            }
            None => inner.get_bytes_with_progress(src, on_bytes).await?,
        };
        if self.fail_every_download_after_its_bytes {
            return Err(anyhow::anyhow!(
                "connection reset by the test after the bytes"
            ));
        }
        self.num_downloads_finished.fetch_add(1, Ordering::SeqCst);
        let num_held = self.num_held_partitions.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_num_held_partitions
            .fetch_max(num_held, Ordering::SeqCst);
        Ok(bytes)
    }

    async fn exists(&self, src: &ObjectPath) -> anyhow::Result<bool> {
        let inner: &dyn ObjectStoreGetExt = &self.inner;
        inner.exists(src).await
    }

    async fn object_size(&self, src: &ObjectPath) -> anyhow::Result<u64> {
        let inner: &dyn ObjectStoreGetExt = &self.inner;
        inner.object_size(src).await
    }
}

/// Counts one more in `current` until dropped, also when its holder is
/// cancelled, and raises `max` to the highest count.
struct InProgress<'a>(&'a AtomicUsize);

impl<'a> InProgress<'a> {
    fn start(current: &'a AtomicUsize, max: &AtomicUsize) -> Self {
        let num_in_progress = current.fetch_add(1, Ordering::SeqCst) + 1;
        max.fetch_max(num_in_progress, Ordering::SeqCst);
        Self(current)
    }
}

impl Drop for InProgress<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The error of a download that the server answers with `status`. As in the
/// errors of the HTTP store, its cause is the status error of `reqwest`.
fn status_error(src: &ObjectPath, status: http::StatusCode) -> anyhow::Error {
    let response =
        reqwest::Response::from(http::Response::builder().status(status).body("").unwrap());
    let status_error = response.error_for_status().unwrap_err();
    anyhow::Error::new(status_error).context(format!("failed to get file {src}"))
}

async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    wait_until_described(what, String::new, condition).await;
}

/// Like [`wait_until`]; `describe_state` adds what the test sees when the wait
/// times out.
async fn wait_until_described(
    what: &str,
    describe_state: impl Fn() -> String,
    condition: impl Fn() -> bool,
) {
    tokio::time::timeout(WAIT_LIMIT, async {
        while !condition() {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}{}", describe_state()));
}

/// Like [`wait_until`], for a thread that must not yield to the runtime.
#[cfg(not(msim))]
fn wait_until_blocking(what: &str, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + WAIT_LIMIT;
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// How the other inserts of [`InsertHook::FailOverlapped`] end after the first
/// one failed.
#[derive(Clone, Copy)]
enum OtherInsertsOutcome {
    Success,
    Error,
    Panic,
}

/// What [`HookedRestore`] does before its first inserts.
#[derive(Clone, Copy)]
enum InsertHook {
    None,
    /// Opens the store's gate, then waits for an object file download to
    /// finish.
    OpenGateAndAwaitDownload,
    /// Like `OpenGateAndAwaitDownload`, but blocks the thread instead of
    /// awaiting.
    #[cfg(not(msim))]
    OpenGateAndBlockForDownload,
    /// Before each of the first `num_inserts` inserts: waits until that many
    /// inserts are in progress and `num_held_partitions` downloaded partitions
    /// are held, the ones in the inserts included.
    AwaitOverlap {
        num_inserts: usize,
        num_held_partitions: usize,
    },
    /// Like `AwaitOverlap` with no held partitions, then the first insert
    /// fails. The others go on only after that failure, and only when no
    /// download is in flight. `outcome_of_others` says how they end.
    FailOverlapped {
        num_inserts: usize,
        outcome_of_others: OtherInsertsOutcome,
    },
    /// Every one of the first inserts waits until a download has failed, opens
    /// the store's gate, and ends a little later.
    HoldUntilDownloadFailed {
        num_inserts: usize,
    },
    /// The first insert yields to the runtime once, then fails.
    FailAfterYield,
    /// The first insert fails.
    FailFirst,
}

impl InsertHook {
    /// How many of the first inserts the hook acts on.
    fn num_affected_inserts(self) -> usize {
        match self {
            InsertHook::AwaitOverlap { num_inserts, .. }
            | InsertHook::FailOverlapped { num_inserts, .. }
            | InsertHook::HoldUntilDownloadFailed { num_inserts } => num_inserts,
            _ => 1,
        }
    }
}

/// Restores into a real restore target (by default the perpetual tables), with
/// a hook before the first inserts. It reports what the restore target
/// supports, unless [`Self::with_max_concurrent_inserts`] says otherwise.
struct HookedRestore<R = AuthorityPerpetualTables> {
    inner: Arc<R>,
    store: Arc<ObservedStore>,
    hook: InsertHook,
    max_concurrent_inserts: Option<NonZeroUsize>,
    num_inserts: AtomicUsize,
    num_inserts_in_progress: AtomicUsize,
    max_num_inserts_in_progress: AtomicUsize,
    // Inserts that returned `Ok`.
    num_completed_inserts: AtomicUsize,
    // The object files of the inserts that returned `Ok`.
    inserted_partitions: Mutex<Vec<FileMetadata>>,
    failed: AtomicBool,
    num_inserts_started_after_failure: AtomicUsize,
    overlap_seen: AtomicBool,
    num_downloads_in_flight_at_first_insert: AtomicUsize,
    num_downloads_in_flight_at_failure: AtomicUsize,
}

impl<R: Restore> HookedRestore<R> {
    fn new(inner: Arc<R>, store: Arc<ObservedStore>, hook: InsertHook) -> Self {
        Self {
            inner,
            store,
            hook,
            max_concurrent_inserts: None,
            num_inserts: AtomicUsize::new(0),
            num_inserts_in_progress: AtomicUsize::new(0),
            max_num_inserts_in_progress: AtomicUsize::new(0),
            num_completed_inserts: AtomicUsize::new(0),
            inserted_partitions: Mutex::new(Vec::new()),
            failed: AtomicBool::new(false),
            num_inserts_started_after_failure: AtomicUsize::new(0),
            overlap_seen: AtomicBool::new(false),
            num_downloads_in_flight_at_first_insert: AtomicUsize::new(0),
            num_downloads_in_flight_at_failure: AtomicUsize::new(0),
        }
    }

    fn with_max_concurrent_inserts(mut self, num_inserts: usize) -> Self {
        self.max_concurrent_inserts = Some(NonZeroUsize::new(num_inserts).unwrap());
        self
    }

    fn num_inserts_in_progress(&self) -> usize {
        self.num_inserts_in_progress.load(Ordering::SeqCst)
    }

    fn max_num_inserts_in_progress(&self) -> usize {
        self.max_num_inserts_in_progress.load(Ordering::SeqCst)
    }

    async fn await_overlap(&self, num_inserts: usize, num_held_partitions: usize) {
        wait_until_described(
            &format!("{num_inserts} inserts in progress and {num_held_partitions} partitions held"),
            || {
                format!(
                    ", only {} and {}",
                    self.num_inserts_in_progress(),
                    self.store.num_held_partitions()
                )
            },
            || {
                self.overlap_seen.load(Ordering::SeqCst)
                    || (self.num_inserts_in_progress() >= num_inserts
                        && self.store.num_held_partitions() >= num_held_partitions)
            },
        )
        .await;
        // Once any insert has seen the overlap, the others may go on: the first
        // ones to finish would otherwise end it for the rest.
        self.overlap_seen.store(true, Ordering::SeqCst);
    }
}

impl<R: Restore + Send + Sync> Restore for HookedRestore<R> {
    async fn insert_partition(
        &self,
        file_metadata: FileMetadata,
        bytes: bytes::Bytes,
        expected_checksum: &[u8; 32],
    ) -> anyhow::Result<()> {
        let index = self.num_inserts.fetch_add(1, Ordering::SeqCst);
        let first = index == 0;
        let partition = file_metadata.clone();
        if self.failed.load(Ordering::SeqCst) {
            self.num_inserts_started_after_failure
                .fetch_add(1, Ordering::SeqCst);
        }
        let _in_progress = InProgress::start(
            &self.num_inserts_in_progress,
            &self.max_num_inserts_in_progress,
        );
        let result = async {
            if first {
                self.num_downloads_in_flight_at_first_insert
                    .store(self.store.num_downloads_in_flight(), Ordering::SeqCst);
            }
            let hook = if index < self.hook.num_affected_inserts() {
                self.hook
            } else {
                InsertHook::None
            };
            match hook {
                InsertHook::None => {}
                InsertHook::OpenGateAndAwaitDownload => {
                    let num_finished_before = self.store.num_downloads_finished();
                    self.store.open_gate();
                    wait_until("a download to finish during the insert", || {
                        self.store.num_downloads_finished() > num_finished_before
                    })
                    .await;
                }
                #[cfg(not(msim))]
                InsertHook::OpenGateAndBlockForDownload => {
                    let num_finished_before = self.store.num_downloads_finished();
                    self.store.open_gate();
                    wait_until_blocking(
                        "a download to finish while the insert blocks its thread",
                        || self.store.num_downloads_finished() > num_finished_before,
                    );
                }
                InsertHook::AwaitOverlap {
                    num_inserts,
                    num_held_partitions,
                } => self.await_overlap(num_inserts, num_held_partitions).await,
                InsertHook::FailOverlapped {
                    num_inserts,
                    outcome_of_others,
                } => {
                    self.await_overlap(num_inserts, 0).await;
                    if first {
                        self.num_downloads_in_flight_at_failure
                            .store(self.store.num_downloads_in_flight(), Ordering::SeqCst);
                        self.failed.store(true, Ordering::SeqCst);
                        anyhow::bail!("insert refused by the test");
                    }
                    // The others end only after the reader has stopped the downloads.
                    wait_until("the downloads to stop after the failure", || {
                        self.failed.load(Ordering::SeqCst)
                            && self.store.num_downloads_in_flight() == 0
                    })
                    .await;
                    match outcome_of_others {
                        OtherInsertsOutcome::Success => {}
                        OtherInsertsOutcome::Error => {
                            anyhow::bail!("later failure in the test")
                        }
                        OtherInsertsOutcome::Panic => panic!("insert panics in the test"),
                    }
                }
                InsertHook::HoldUntilDownloadFailed { .. } => {
                    wait_until("a download to fail", || self.store.download_failed()).await;
                    self.store.open_gate();
                    tokio::time::sleep(POLL_INTERVAL * 4).await;
                }
                InsertHook::FailAfterYield => {
                    // Wakes its own task at once, unlike `tokio::task::yield_now`,
                    // which defers the wake-up: the insert is then ready to run
                    // again before the reader's next poll.
                    let mut yielded = false;
                    std::future::poll_fn(|cx| {
                        if yielded {
                            return std::task::Poll::Ready(());
                        }
                        yielded = true;
                        cx.waker().wake_by_ref();
                        std::task::Poll::Pending
                    })
                    .await;
                    self.failed.store(true, Ordering::SeqCst);
                    anyhow::bail!("insert refused by the test");
                }
                InsertHook::FailFirst => {
                    self.failed.store(true, Ordering::SeqCst);
                    anyhow::bail!("insert refused by the test");
                }
            }
            self.inner
                .insert_partition(file_metadata, bytes, expected_checksum)
                .await
        }
        .await;
        self.store.partition_inserted();
        if result.is_ok() {
            self.num_completed_inserts.fetch_add(1, Ordering::SeqCst);
            self.inserted_partitions.lock().unwrap().push(partition);
        }
        result
    }

    fn max_concurrent_inserts(&self) -> NonZeroUsize {
        self.max_concurrent_inserts
            .unwrap_or_else(|| self.inner.max_concurrent_inserts())
    }

    async fn partition_is_inserted(&self, last_object: &ObjectReference) -> anyhow::Result<bool> {
        self.inner.partition_is_inserted(last_object).await
    }
}

/// A snapshot of several partitions, a reader that downloads it through an
/// [`ObservedStore`], and an empty database to restore into.
struct RestoreFixture {
    snapshot: WrittenSnapshot,
    store: Arc<ObservedStore>,
    reader: StateSnapshotReaderV1,
    restored_db: Arc<AuthorityPerpetualTables>,
    // Last, so that the temporary directory is removed after the databases in
    // the other fields have closed.
    _dir: tempfile::TempDir,
}

impl RestoreFixture {
    /// `configure_store` sets up the store the reader downloads from.
    async fn new(
        configure_store: impl FnOnce(ObservedStore) -> ObservedStore,
        num_parallel_downloads: usize,
    ) -> Result<Self, anyhow::Error> {
        let dir = iota_common::tempdir();
        let snapshot = write_several_partitions_snapshot(dir.path()).await?;
        let store = Arc::new(configure_store(snapshot.observed_store()));
        let reader = snapshot
            .reader(store.clone(), num_parallel_downloads)
            .await?;
        let restored_db = Arc::new(AuthorityPerpetualTables::open(
            &dir.path().join("restored_db"),
            None,
        ));
        Ok(Self {
            snapshot,
            store,
            reader,
            restored_db,
            _dir: dir,
        })
    }

    fn restore_target(&self, hook: InsertHook) -> HookedRestore {
        HookedRestore::new(self.restored_db.clone(), self.store.clone(), hook)
    }

    async fn read(&mut self, restore_target: &impl Restore) -> Result<(), anyhow::Error> {
        let (_abort_handle, abort_registration) = AbortHandle::new_pair();
        self.reader
            .read_to_db(restore_target, abort_registration, None)
            .await
    }

    fn assert_restored(&self) -> Result<(), anyhow::Error> {
        compare_live_objects(&self.snapshot.source_db, &self.restored_db)
    }
}

async fn downloads_progress_while_inserting(hook: InsertHook) -> Result<(), anyhow::Error> {
    // The first download passes; the others wait until the first insert
    // starts, so they cannot have finished before it.
    let mut fixture = RestoreFixture::new(|store| store.with_gate_after(1), 2).await?;
    let restore_target = fixture.restore_target(hook);
    fixture.read(&restore_target).await?;
    fixture.assert_restored()
}

/// While a partition is inserted, the other downloads must keep running; the
/// insert waits with an `.await`.
#[tokio::test]
async fn downloads_progress_while_a_partition_is_inserted() -> Result<(), anyhow::Error> {
    downloads_progress_while_inserting(InsertHook::OpenGateAndAwaitDownload).await
}

/// Same, but the insert blocks the thread that polls `read_to_db` (the
/// `block_on` thread of the runtime) instead of awaiting, while the downloads
/// run on the worker threads. It does not cover an insert that runs on a
/// worker thread.
#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downloads_progress_while_a_partition_is_inserted_on_a_blocked_thread()
-> Result<(), anyhow::Error> {
    downloads_progress_while_inserting(InsertHook::OpenGateAndBlockForDownload).await
}

/// At most N downloads run at once, at most K inserts run at once, and at
/// most N + K downloaded partitions are held in memory (N waiting, K in
/// inserts). The first K inserts wait until the bounds are reached, so a
/// larger count would show in the maxima.
#[tokio::test]
async fn n_downloads_k_inserts_and_n_plus_k_held_partitions_are_the_most_at_once()
-> Result<(), anyhow::Error> {
    const NUM_PARALLEL_DOWNLOADS: usize = 2;
    for max_concurrent_inserts in [1, 3] {
        let mut fixture = RestoreFixture::new(
            |store| store.with_delay(Duration::from_millis(5)),
            NUM_PARALLEL_DOWNLOADS,
        )
        .await?;
        let restore_target = fixture
            .restore_target(InsertHook::AwaitOverlap {
                num_inserts: max_concurrent_inserts,
                num_held_partitions: NUM_PARALLEL_DOWNLOADS + max_concurrent_inserts,
            })
            .with_max_concurrent_inserts(max_concurrent_inserts);
        fixture.read(&restore_target).await?;
        fixture.assert_restored()?;
        assert_eq!(
            fixture.store.max_num_downloads_in_flight(),
            NUM_PARALLEL_DOWNLOADS,
            "downloads in flight, K = {max_concurrent_inserts}"
        );
        assert_eq!(
            restore_target.max_num_inserts_in_progress(),
            max_concurrent_inserts,
            "inserts in progress, K = {max_concurrent_inserts}"
        );
        assert_eq!(
            fixture.store.max_num_held_partitions(),
            NUM_PARALLEL_DOWNLOADS + max_concurrent_inserts,
            "held partitions, K = {max_concurrent_inserts}"
        );
    }
    Ok(())
}

/// Two inserts run at the same time when the target allows it. Each of the
/// first two inserts waits until both are in progress.
#[tokio::test]
async fn inserts_run_at_the_same_time_when_the_target_allows_it() -> Result<(), anyhow::Error> {
    let mut fixture = RestoreFixture::new(|store| store, 2).await?;
    let restore_target = fixture
        .restore_target(InsertHook::AwaitOverlap {
            num_inserts: 2,
            num_held_partitions: 0,
        })
        .with_max_concurrent_inserts(2);
    fixture.read(&restore_target).await?;
    fixture.assert_restored()
}

/// A target that keeps the default of the trait gets one insert at a time,
/// although the next downloads have finished and could be inserted. The first
/// insert waits until they have.
#[tokio::test]
async fn a_target_with_the_default_max_concurrent_inserts_gets_one_insert_at_a_time()
-> Result<(), anyhow::Error> {
    const NUM_PARALLEL_DOWNLOADS: usize = 3;
    let mut fixture = RestoreFixture::new(|store| store, NUM_PARALLEL_DOWNLOADS).await?;
    let restore_target = fixture.restore_target(InsertHook::AwaitOverlap {
        num_inserts: 1,
        num_held_partitions: NUM_PARALLEL_DOWNLOADS + 1,
    });
    assert_eq!(restore_target.max_concurrent_inserts().get(), 1);
    fixture.read(&restore_target).await?;
    fixture.assert_restored()?;
    assert_eq!(restore_target.max_num_inserts_in_progress(), 1);
    Ok(())
}

/// After a failure, an insert that was taken but has not started must not
/// start. The inserts are taken from downloads that finish at once, and the
/// first one fails after it has yielded. Which branch of the reader's
/// `select!` is polled first is random, so one run hits the case only some of
/// the time: the scenario repeats.
///
/// The test cannot see whether a run reached the case (an insert was taken
/// and had not started when the failure was recorded): that is inside the
/// reader, and a taken insert that stops returns before it calls the restore
/// target.
#[tokio::test]
async fn no_insert_starts_after_a_failure() -> Result<(), anyhow::Error> {
    const NUM_RUNS: usize = 30;
    let dir = iota_common::tempdir();
    let snapshot = write_several_partitions_snapshot(dir.path()).await?;
    let object_files = preloaded_object_files(&snapshot)?;
    let mut num_runs_with_a_late_start = 0;
    for run in 0..NUM_RUNS {
        let store = Arc::new(
            snapshot
                .observed_store()
                .with_preloaded_files(object_files.clone()),
        );
        let mut reader = snapshot.reader(store.clone(), 2).await?;
        let restored_db = Arc::new(AuthorityPerpetualTables::open(
            &dir.path().join(format!("restored_db_{run}")),
            None,
        ));
        let restore_target = HookedRestore::new(restored_db, store, InsertHook::FailAfterYield)
            .with_max_concurrent_inserts(2);
        let (_abort_handle, abort_registration) = AbortHandle::new_pair();
        let error = reader
            .read_to_db(&restore_target, abort_registration, None)
            .await
            .expect_err("the insert fails");
        assert!(format!("{error:#}").contains("insert refused by the test"));
        if restore_target
            .num_inserts_started_after_failure
            .load(Ordering::SeqCst)
            > 0
        {
            num_runs_with_a_late_start += 1;
        }
    }
    assert_eq!(
        num_runs_with_a_late_start, 0,
        "in {num_runs_with_a_late_start} of {NUM_RUNS} runs an insert started after the failure"
    );
    Ok(())
}

/// A fixture and a restore target of three inserts at once. The first insert
/// fails while the other two run; `outcome_of_others` says how those end.
async fn fixture_with_a_failed_insert_and_two_running(
    outcome_of_others: OtherInsertsOutcome,
) -> Result<(RestoreFixture, HookedRestore), anyhow::Error> {
    let fixture = RestoreFixture::new(|store| store.with_gate_after(3), 2).await?;
    let restore_target = fixture
        .restore_target(InsertHook::FailOverlapped {
            num_inserts: 3,
            outcome_of_others,
        })
        .with_max_concurrent_inserts(3);
    Ok((fixture, restore_target))
}

/// Writes to `log_path` the log lines of this thread that `iota-tool` shows
/// without `--verbose`, until the returned guard is dropped.
pub(crate) fn capture_default_tool_logs(
    log_path: &std::path::Path,
) -> Result<tracing::subscriber::DefaultGuard, anyhow::Error> {
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(format!(
            "off,{LOG_TARGET_PROGRESS}=info"
        )))
        .with_writer(Arc::new(fs::File::create(log_path)?))
        .with_ansi(false)
        .finish();
    Ok(tracing::subscriber::set_default(subscriber))
}

/// The messages of the lines in `logs` that [`capture_default_tool_logs`]
/// wrote, without the time, level and target in front of them.
pub(crate) fn operator_lines(logs: &str) -> Vec<String> {
    let prefix = format!("{LOG_TARGET_PROGRESS}: ");
    logs.lines()
        .filter_map(|line| {
            line.split_once(&prefix)
                .map(|(_, message)| message.to_owned())
        })
        .collect()
}

/// A failed insert while others run: the read returns the error with the
/// context of the object file, no insert is in progress by then, and the
/// inserts that ran have run to their end. The reader stops the downloads
/// before it waits for the running inserts: those end only after no download
/// is in flight any more. Three downloads pass the gate, the later ones are in
/// flight when the insert fails.
#[tokio::test]
async fn a_failed_insert_stops_the_downloads_and_waits_for_the_running_inserts()
-> Result<(), anyhow::Error> {
    let (mut fixture, restore_target) =
        fixture_with_a_failed_insert_and_two_running(OtherInsertsOutcome::Success).await?;
    let error = fixture
        .read(&restore_target)
        .await
        .expect_err("the insert fails");
    let message = format!("{error:#}");
    assert!(message.contains("insert refused by the test"), "{message}");
    assert!(
        message.contains("failed to insert object file"),
        "{message}"
    );
    assert!(
        restore_target
            .num_downloads_in_flight_at_failure
            .load(Ordering::SeqCst)
            > 0,
        "downloads must have been in flight when the insert failed"
    );
    assert_eq!(
        restore_target.num_inserts_in_progress(),
        0,
        "no insert runs after the error"
    );
    // A dropped insert would also leave none in progress, so count the ones
    // that ran to their end: all but the failed one.
    assert_eq!(
        restore_target.num_completed_inserts.load(Ordering::SeqCst),
        restore_target.num_inserts.load(Ordering::SeqCst) - 1,
        "the running inserts must finish before the error is returned"
    );
    assert_eq!(restore_target.max_num_inserts_in_progress(), 3);
    assert_eq!(
        restore_target.num_inserts.load(Ordering::SeqCst),
        3,
        "no insert starts after the error"
    );
    assert_eq!(fixture.store.num_downloads_in_flight(), 0);
    Ok(())
}

/// A panic of a running insert ends the restore before the read returns the
/// first error. So the reader reports that error before it waits for the
/// running inserts, in a way that `iota-tool` shows without `--verbose`.
#[tokio::test]
async fn the_first_error_is_reported_before_a_running_insert_panics() -> Result<(), anyhow::Error> {
    use futures::FutureExt;
    let log_dir = iota_common::tempdir();
    let log_path = log_dir.path().join("log");
    let _log_guard = capture_default_tool_logs(&log_path)?;
    let (mut fixture, restore_target) =
        fixture_with_a_failed_insert_and_two_running(OtherInsertsOutcome::Panic).await?;
    std::panic::AssertUnwindSafe(fixture.read(&restore_target))
        .catch_unwind()
        .await
        .expect_err("a running insert panics");
    let logs = fs::read_to_string(&log_path)?;
    assert!(logs.contains("insert refused by the test"), "{logs}");
    Ok(())
}

/// When the failure comes with no insert taken, the reader has nothing to wait
/// for: it does not show the error itself, so the caller reports it once.
#[tokio::test]
async fn a_failure_with_no_insert_taken_is_not_reported_by_the_reader() -> Result<(), anyhow::Error>
{
    let log_dir = iota_common::tempdir();
    let log_path = log_dir.path().join("log");
    let _log_guard = capture_default_tool_logs(&log_path)?;
    let mut fixture = RestoreFixture::new(|store| store, 2).await?;
    let restore_target = fixture.restore_target(InsertHook::FailFirst);
    fixture
        .read(&restore_target)
        .await
        .expect_err("the insert fails");
    let logs = fs::read_to_string(&log_path)?;
    assert!(!logs.is_empty(), "the capture must hold the progress lines");
    assert!(!logs.contains("insert refused by the test"), "{logs}");
    Ok(())
}

/// Other inserts fail after the first failure: the read returns the first
/// error, not a later one.
#[tokio::test]
async fn the_read_returns_the_first_error_when_other_inserts_fail_later()
-> Result<(), anyhow::Error> {
    let (mut fixture, restore_target) =
        fixture_with_a_failed_insert_and_two_running(OtherInsertsOutcome::Error).await?;
    let error = fixture
        .read(&restore_target)
        .await
        .expect_err("the inserts fail");
    let message = format!("{error:#}");
    assert!(message.contains("insert refused by the test"), "{message}");
    assert!(!message.contains("later failure in the test"), "{message}");
    assert_eq!(restore_target.num_inserts.load(Ordering::SeqCst), 3);
    assert_eq!(
        restore_target.num_completed_inserts.load(Ordering::SeqCst),
        0,
        "the other two inserts must not end with success"
    );
    Ok(())
}

/// A download that fails with a permanent error while an insert runs: the read
/// returns the download error, only after the running insert ran to its end,
/// and no insert starts after the failure. The first download passes, the
/// second is held at the gate, the third fails at once.
#[tokio::test]
async fn a_failed_download_waits_for_the_running_inserts() -> Result<(), anyhow::Error> {
    let log_dir = iota_common::tempdir();
    let log_path = log_dir.path().join("log");
    let _log_guard = capture_default_tool_logs(&log_path)?;
    let mut fixture =
        RestoreFixture::new(|store| store.with_gate_after(1).with_failing_download(2), 2).await?;
    let restore_target = fixture
        .restore_target(InsertHook::HoldUntilDownloadFailed { num_inserts: 2 })
        .with_max_concurrent_inserts(2);
    let error = tokio::time::timeout(WAIT_LIMIT, fixture.read(&restore_target))
        .await
        .expect("the restore must end after a failed download")
        .expect_err("a failed download ends the restore with an error");
    let message = format!("{error:#}");
    assert!(
        message.contains("failed to download") && message.contains("404"),
        "unexpected error: {message}"
    );
    assert_eq!(restore_target.num_inserts.load(Ordering::SeqCst), 1);
    // One insert runs when the download fails, so the reader shows the error before the wait.
    let logs = fs::read_to_string(&log_path)?;
    assert!(
        logs.contains("waiting for the running inserts: failed to download"),
        "{logs}"
    );
    assert_eq!(
        restore_target.num_completed_inserts.load(Ordering::SeqCst),
        1,
        "the running insert must finish before the error is returned"
    );
    assert_eq!(restore_target.num_inserts_in_progress(), 0);
    assert_eq!(fixture.store.num_downloads_in_flight(), 0);
    Ok(())
}

/// Dropping the `read_to_db` future must stop the downloads.
#[tokio::test]
async fn dropping_the_read_future_stops_the_downloads() -> Result<(), anyhow::Error> {
    const NUM_PARALLEL_DOWNLOADS: usize = 3;
    // Every download waits at the closed gate.
    let mut fixture =
        RestoreFixture::new(|store| store.with_gate_after(0), NUM_PARALLEL_DOWNLOADS).await?;
    let store = fixture.store.clone();
    let restore_target = fixture.restore_target(InsertHook::None);
    let mut read = Box::pin(fixture.read(&restore_target));
    tokio::select! {
        result = &mut read => panic!("the restore ended while the downloads were held: {result:?}"),
        () = wait_until("the downloads to start", || {
            store.num_downloads_in_flight() == NUM_PARALLEL_DOWNLOADS
        }) => {}
    }
    drop(read);
    wait_until(
        "the downloads to stop after the read future was dropped",
        || store.num_downloads_in_flight() == 0,
    )
    .await;
    Ok(())
}

/// A failed insert must stop the downloads that are still running.
#[tokio::test]
async fn a_failed_insert_stops_the_downloads() -> Result<(), anyhow::Error> {
    // The first download passes, the others stay at the closed gate.
    let mut fixture = RestoreFixture::new(|store| store.with_gate_after(1), 3).await?;
    let restore_target = fixture.restore_target(InsertHook::FailFirst);
    let error = fixture
        .read(&restore_target)
        .await
        .expect_err("the insert fails");
    assert!(format!("{error:#}").contains("insert refused by the test"));
    assert!(
        restore_target
            .num_downloads_in_flight_at_first_insert
            .load(Ordering::SeqCst)
            > 0,
        "other downloads must have been running when the insert failed"
    );
    wait_until("the downloads to stop after the failed insert", || {
        fixture.store.num_downloads_in_flight() == 0
    })
    .await;
    Ok(())
}

/// A download that fails with a permanent error ends the restore with that
/// error and stops the other downloads. The restore must not go on without the
/// partition.
#[tokio::test]
async fn a_failed_download_ends_the_restore_and_stops_the_other_downloads()
-> Result<(), anyhow::Error> {
    // The first download passes, the second fails, the third stays at the
    // closed gate.
    let mut fixture =
        RestoreFixture::new(|store| store.with_gate_after(2).with_failing_download(1), 3).await?;
    let restore_target = fixture.restore_target(InsertHook::None);
    let error = tokio::time::timeout(WAIT_LIMIT, fixture.read(&restore_target))
        .await
        .expect("the restore must end after a failed download")
        .expect_err("a failed download ends the restore with an error");
    let message = format!("{error:#}");
    assert!(
        message.contains("failed to download") && message.contains("404"),
        "unexpected error: {message}"
    );
    wait_until("the downloads to stop after the failed download", || {
        fixture.store.num_downloads_in_flight() == 0
    })
    .await;
    Ok(())
}

/// A panic in a download reaches the caller of `read_to_db`.
#[tokio::test]
async fn a_panic_in_a_download_reaches_the_caller() -> Result<(), anyhow::Error> {
    use futures::FutureExt;
    let mut fixture = RestoreFixture::new(|store| store.with_panic_on_download(), 2).await?;
    let restore_target = fixture.restore_target(InsertHook::None);
    let outcome = std::panic::AssertUnwindSafe(fixture.read(&restore_target))
        .catch_unwind()
        .await;
    let payload = outcome.expect_err("the panic must reach the caller");
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains("download panic injected by the test"),
        "unexpected panic payload: {message:?}"
    );
    Ok(())
}

/// `RestoreWithIndexes::insert_partition` must do its work on the blocking
/// pool, not on a runtime thread. The runtime below has one blocking thread,
/// which the test keeps busy, and the test yields to the runtime while it
/// polls the insert again: an insert on the blocking pool stays pending, while
/// an insert in a task on the runtime finishes.
#[cfg(not(msim))]
#[test]
fn restore_with_indexes_inserts_on_the_blocking_pool() -> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    let _runtime_context = runtime.enter();
    let (blocker_started_sender, blocker_started_receiver) = std::sync::mpsc::channel::<()>();
    // Declared after the runtime, so a failed assertion drops it first and
    // frees the blocking thread that the runtime waits for.
    let (release_blocker_sender, release_blocker_receiver) = std::sync::mpsc::channel::<()>();

    let snapshot = runtime.block_on(write_snapshot(
        dir.path(),
        10,
        FileCompression::None,
        usize::MAX,
    ))?;
    assert_eq!(snapshot.num_partitions, 1);
    // The uncompressed object file of the only partition holds every object.
    let bytes = bytes::Bytes::from(fs::read(
        snapshot.remote_dir.join("epoch_0").join("1_1.obj"),
    )?);
    // `insert_partition` does not read the digest of the file.
    let unchecked_file_digest = [0; 32];
    let file_metadata = FileMetadata {
        file_type: FileType::Object,
        bucket_num: 1,
        part_num: 1,
        file_compression: FileCompression::None,
        sha3_digest: unchecked_file_digest,
    };
    let live_objects: Vec<_> = snapshot
        .source_db
        .iter_live_object_set()
        .collect::<Result<_, _>>()?;
    let partition_checksum = partition_checksum_of(&live_objects);

    let restored_db = Arc::new(AuthorityPerpetualTables::open(
        &dir.path().join("restored_db"),
        None,
    ));
    let restorer = Arc::new(RpcIndexesRestorer::open(
        dir.path().join(RPC_INDEXES_DIR),
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
        NonZeroUsize::MIN,
    )?);
    let restore_target =
        RestoreWithIndexes::new(restored_db.clone(), Some(restorer), NonZeroUsize::MIN);

    let _blocker = runtime.spawn_blocking(move || {
        blocker_started_sender.send(()).ok();
        release_blocker_receiver.recv().ok();
    });
    runtime.block_on(async {
        blocker_started_receiver
            .recv_timeout(WAIT_LIMIT)
            .expect("the blocking thread must start");
        let mut insert = std::pin::pin!(restore_target.insert_partition(
            file_metadata,
            bytes,
            &partition_checksum
        ));
        for _ in 0..10 {
            assert!(
                futures::poll!(insert.as_mut()).is_pending(),
                "insert_partition finished on a runtime thread while the blocking pool was busy"
            );
            tokio::task::yield_now().await;
        }
        release_blocker_sender.send(()).unwrap();
        tokio::time::timeout(WAIT_LIMIT, insert)
            .await
            .expect("insert_partition must finish once the blocking thread is free")
    })?;
    compare_live_objects(&snapshot.source_db, &restored_db)?;
    Ok(())
}

/// The object files of the snapshot, keyed by their path in the store, to serve
/// from memory.
fn preloaded_object_files(
    snapshot: &WrittenSnapshot,
) -> Result<HashMap<String, bytes::Bytes>, anyhow::Error> {
    let mut object_files = HashMap::new();
    for path in object_file_paths(&snapshot.remote_dir)? {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        object_files.insert(
            format!("epoch_0/{name}"),
            bytes::Bytes::from(fs::read(path)?),
        );
    }
    Ok(object_files)
}

/// A snapshot of several partitions and a restore target, on a runtime with
/// one blocking thread. When the first `.obj` download starts, the store
/// occupies that thread until `release_blocker_sender` sends. The object files
/// are served from memory, so the downloads do not need the thread.
#[cfg(not(msim))]
struct BusyBlockingPoolFixture {
    // Dropped before the runtime, so a failed assertion frees the blocking
    // thread that the runtime waits for.
    release_blocker_sender: std::sync::mpsc::Sender<()>,
    store: Arc<ObservedStore>,
    restore_target: HookedRestore,
    snapshot: WrittenSnapshot,
    runtime: tokio::runtime::Runtime,
    // Last, so that the temporary directory is removed after the databases
    // have closed and the jobs on the blocking pool have ended.
    _dir: tempfile::TempDir,
}

#[cfg(not(msim))]
impl BusyBlockingPoolFixture {
    fn new(hook: InsertHook) -> Result<Self, anyhow::Error> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()?;
        let dir = iota_common::tempdir();
        let snapshot = runtime.block_on(write_several_partitions_snapshot(dir.path()))?;

        let (release_blocker_sender, release_blocker_receiver) = std::sync::mpsc::channel::<()>();
        let release_blocker_receiver = std::sync::Mutex::new(Some(release_blocker_receiver));
        let occupy_blocking_thread = move || {
            let release_blocker_receiver = release_blocker_receiver
                .lock()
                .unwrap()
                .take()
                .expect("the hook runs once");
            let (blocker_started_sender, blocker_started_receiver) =
                std::sync::mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || {
                blocker_started_sender.send(()).ok();
                release_blocker_receiver.recv().ok();
            });
            blocker_started_receiver
                .recv_timeout(WAIT_LIMIT)
                .expect("the blocking thread must start");
        };
        let store = Arc::new(
            snapshot
                .observed_store()
                .with_preloaded_files(preloaded_object_files(&snapshot)?)
                .with_before_first_download(occupy_blocking_thread),
        );
        let restored_db = {
            let _runtime_context = runtime.enter();
            Arc::new(AuthorityPerpetualTables::open(
                &dir.path().join("restored_db"),
                None,
            ))
        };
        let restore_target = HookedRestore::new(restored_db, store.clone(), hook);
        Ok(Self {
            release_blocker_sender,
            store,
            restore_target,
            snapshot,
            runtime,
            _dir: dir,
        })
    }
}

/// While the blocking pool is busy, the only partial state hashes that may
/// arrive are those of the partitions whose hashing took the blocking thread
/// before the test occupied it. That is never all of them.
///
/// This proves that hashing a partition and sending its partial hash wait for
/// the pool. It does not prove that opening and decoding the `.ref` file do:
/// the test stays green if that part runs on the async side.
#[cfg(not(msim))]
#[test]
fn state_hashes_of_ref_files_are_computed_on_the_blocking_pool() -> Result<(), anyhow::Error> {
    const NUM_PARALLEL_DOWNLOADS: usize = 2;
    let fixture = BusyBlockingPoolFixture::new(InsertHook::None)?;
    let BusyBlockingPoolFixture {
        release_blocker_sender,
        store,
        restore_target,
        snapshot,
        runtime,
        ..
    } = &fixture;

    let (partial_hashes, num_objects) = runtime.block_on(async {
        let mut reader = snapshot
            .reader(store.clone(), NUM_PARALLEL_DOWNLOADS)
            .await?;
        let num_partials_seen = Arc::new(AtomicUsize::new(0));
        let read =
            read_counting_partial_hashes(&mut reader, restore_target, num_partials_seen.clone());
        let controller = async {
            wait_until("every partition to be inserted", || {
                restore_target.num_inserts.load(Ordering::SeqCst) == snapshot.num_partitions
            })
            .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let num_partials = num_partials_seen.load(Ordering::SeqCst);
            assert!(
                num_partials < snapshot.num_partitions,
                "all {num_partials} partial hashes arrived while the blocking pool was busy"
            );
            release_blocker_sender.send(()).unwrap();
        };
        let (read_result, ()) = tokio::join!(read, controller);
        read_result
    })?;

    assert_eq!(num_objects, snapshot.num_objects);
    assert_eq!(
        partial_hashes.digest(),
        accumulate_live_object_set(&snapshot.source_db).digest()
    );
    Ok(())
}

/// After `read_to_db` has returned an error, no partial state hash may arrive,
/// and every sender of partial hashes must be dropped, also for the partitions
/// whose hashing still waits for the blocking thread. The completion must not
/// be sent. The first insert fails while the test occupies the only blocking
/// thread, and the test frees the thread after `read_to_db` has returned.
///
/// The test does not check that a hashing job waits for the thread when the
/// error is returned: that depends on the order in which the runtime polls
/// the tasks.
#[cfg(not(msim))]
#[test]
fn a_failed_restore_stops_the_state_hash_computation() -> Result<(), anyhow::Error> {
    let fixture = BusyBlockingPoolFixture::new(InsertHook::FailFirst)?;
    let BusyBlockingPoolFixture {
        release_blocker_sender,
        store,
        restore_target,
        snapshot,
        runtime,
        ..
    } = &fixture;

    runtime.block_on(async {
        let mut reader = snapshot.reader(store.clone(), 2).await?;
        let (_abort_handle, abort_registration) = AbortHandle::new_pair();
        let (partials_sender, mut partials_receiver) = mpsc::channel(1);
        let (completion_sender, completion_receiver) = oneshot::channel();
        let error = reader
            .read_to_db(
                restore_target,
                abort_registration,
                Some(StateAccumulatorSender {
                    partials: partials_sender,
                    completion: completion_sender,
                }),
            )
            .await
            .expect_err("the insert fails");
        assert!(format!("{error:#}").contains("insert refused by the test"));
        // Partial hashes sent before the error may still be in the channel.
        while partials_receiver.try_recv().is_ok() {}
        release_blocker_sender.send(()).unwrap();
        let after_error = tokio::time::timeout(WAIT_LIMIT, partials_receiver.recv())
            .await
            .expect("every sender of partial hashes must be dropped after the error");
        assert!(
            after_error.is_none(),
            "a partial hash arrived after read_to_db returned an error"
        );
        let completion = tokio::time::timeout(WAIT_LIMIT, completion_receiver)
            .await
            .expect("the completion sender must be dropped after the error");
        assert!(
            completion.is_err(),
            "the completion was sent although the restore failed"
        );
        Ok(())
    })
}

/// The checksum of a partition that holds `live_objects`: the sha3 hash of
/// their object digests, in their order.
fn partition_checksum_of<'a>(live_objects: impl IntoIterator<Item = &'a LiveObject>) -> [u8; 32] {
    let mut hasher = Sha3_256::default();
    for live_object in live_objects {
        hasher.update(live_object.object_reference().digest.bytes());
    }
    hasher.finalize().digest
}

/// A partition whose objects do not match the expected checksum is an error,
/// and nothing of it is written: no object and no live owned object marker.
#[tokio::test]
async fn a_partition_with_a_wrong_checksum_is_an_error_and_writes_nothing()
-> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let db = AuthorityPerpetualTables::open(&dir.path().join("db"), None);
    let live_objects: Vec<_> =
        std::iter::successors(Some(ObjectId::ZERO), |id| Some(id.next_lexicographical()))
            .take(3)
            .map(|id| LiveObject {
                object: Object::with_id_owner_for_testing(id, Address::from_u16(7)),
                previous_transaction_checkpoint: Some(0),
            })
            .collect();
    let checksum = partition_checksum_of(&live_objects);
    let mut wrong_checksum = checksum;
    wrong_checksum[0] ^= 1;

    AuthorityStore::bulk_insert_live_objects(
        &db,
        live_objects.clone().into_iter(),
        &wrong_checksum,
    )
    .expect_err("a wrong checksum must be an error");
    assert_eq!(db.iter_live_object_set().count(), 0);
    assert!(db.live_owned_object_markers_test_only()?.is_empty());

    // The same objects with their checksum are written, so the error above
    // comes from the checksum.
    AuthorityStore::bulk_insert_live_objects(&db, live_objects.into_iter(), &checksum)?;
    assert_eq!(db.iter_live_object_set().count(), 3);
    assert_eq!(db.live_owned_object_markers_test_only()?.len(), 3);
    Ok(())
}

/// Puts immutable, address-owned, child and shared objects into `db`. Returns
/// the references of the objects that a restore must give a live owned object
/// marker: all but the child objects.
fn insert_objects_of_every_kind_of_owner(
    db: &AuthorityPerpetualTables,
) -> Result<HashSet<ObjectReference>, anyhow::Error> {
    let mut expected_markers = HashSet::new();
    let mut id = ObjectId::ZERO;
    for i in 0..60u16 {
        let (owner, gets_marker) = match i % 3 {
            0 => (Owner::Immutable, true),
            1 => (Owner::Address(Address::from_u16(7)), true),
            // Owned by an object, so it is a child object.
            _ => (Owner::Object(ObjectId::ZERO), false),
        };
        // Each object has a version of its own, so that a marker with a
        // wrong version does not match.
        let version = Version::from_u64(u64::from(i) + 1);
        let object = Object::with_id_owner_version_for_testing(id, version, owner);
        db.insert_store_object_v2_test_only(object.clone(), Some(0))?;
        if gets_marker {
            expected_markers.insert(object.object_ref());
        }
        id = id.next_lexicographical();
    }
    // Shared objects get a marker too.
    for _ in 0..3 {
        let version = Version::from_u64(1);
        let object = Object::with_id_owner_version_for_testing(id, version, Owner::Shared(version));
        db.insert_store_object_v2_test_only(object.clone(), Some(0))?;
        expected_markers.insert(object.object_ref());
        id = id.next_lexicographical();
    }
    Ok(expected_markers)
}

/// The restore must give every live object that is not a child object a live
/// owned object marker, and no other object one. Compares with what the test
/// put into the source.
#[tokio::test]
async fn restored_live_owned_object_markers_match_the_source_objects() -> Result<(), anyhow::Error>
{
    let dir = iota_common::tempdir();
    let mut expected_markers = HashSet::new();
    let snapshot = write_several_partitions_snapshot_of(dir.path(), |db| {
        expected_markers = insert_objects_of_every_kind_of_owner(db)?;
        Ok(())
    })
    .await?;
    let mut reader = snapshot.reader(snapshot.store(), 2).await?;
    let restored_db = AuthorityPerpetualTables::open(&dir.path().join("restored_db"), None);
    read_with_partial_hashes(&mut reader, &restored_db).await?;

    let markers: HashSet<_> = restored_db
        .live_owned_object_markers_test_only()?
        .into_iter()
        .collect();
    assert_eq!(markers, expected_markers);
    Ok(())
}

/// The result of [`restore_with_rpc_indexes`].
struct IndexedRestore {
    db: Arc<AuthorityPerpetualTables>,
    index_dir: PathBuf,
    partial_hashes: GlobalStateHash,
    max_num_inserts_in_progress: usize,
}

/// Opens a restorer for both index groups in `index_dir`.
fn open_rpc_indexes_restorer(
    index_dir: PathBuf,
    partitions_at_once: usize,
) -> Arc<RpcIndexesRestorer> {
    Arc::new(
        RpcIndexesRestorer::open(
            index_dir,
            BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
            NonZeroUsize::new(partitions_at_once).unwrap(),
        )
        .unwrap(),
    )
}

/// Restores `snapshot` under `tmp_dir` through the real `RestoreWithIndexes`
/// and a real `RpcIndexesRestorer`, both sized for `max_concurrent_inserts`
/// partitions at once. With more than one insert at once, each of the first
/// two inserts waits until two are in progress.
async fn restore_with_rpc_indexes(
    snapshot: &WrittenSnapshot,
    tmp_dir: &std::path::Path,
    max_concurrent_inserts: usize,
) -> Result<IndexedRestore, anyhow::Error> {
    const NUM_PARALLEL_DOWNLOADS: usize = 4;
    let max_concurrent_inserts = NonZeroUsize::new(max_concurrent_inserts).unwrap();
    let store = Arc::new(snapshot.observed_store());
    let mut reader = snapshot
        .reader(store.clone(), NUM_PARALLEL_DOWNLOADS)
        .await?;
    let db = Arc::new(AuthorityPerpetualTables::open(&tmp_dir.join("db"), None));
    let index_dir = tmp_dir.join(RPC_INDEXES_DIR);
    let restorer = open_rpc_indexes_restorer(index_dir.clone(), max_concurrent_inserts.get());
    let restore_target = Arc::new(RestoreWithIndexes::new(
        db.clone(),
        Some(restorer.clone()),
        max_concurrent_inserts,
    ));
    assert_eq!(
        restore_target.max_concurrent_inserts(),
        max_concurrent_inserts
    );
    let hook = if max_concurrent_inserts.get() > 1 {
        InsertHook::AwaitOverlap {
            num_inserts: 2,
            num_held_partitions: 0,
        }
    } else {
        InsertHook::None
    };
    let hooked_restore_target = HookedRestore::new(restore_target, store, hook);
    let (partial_hashes, _) = read_with_partial_hashes(&mut reader, &hooked_restore_target).await?;
    let max_num_inserts_in_progress = hooked_restore_target.max_num_inserts_in_progress();
    drop(hooked_restore_target);
    Arc::into_inner(restorer)
        .expect("the restore target is gone")
        .finalize(0, &*db)
        .await?;
    Ok(IndexedRestore {
        db,
        index_dir,
        partial_hashes,
        max_num_inserts_in_progress,
    })
}

/// The object ids that the owner index of the restored index store lists for
/// each owner.
fn owner_index_rows(
    restored: &IndexedRestore,
    owners: &[Address],
) -> Result<Vec<(Address, BTreeSet<ObjectId>)>, anyhow::Error> {
    let store = RpcIndexesStore::new_without_init(
        restored.index_dir.clone(),
        None,
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
    );
    owners
        .iter()
        .map(|owner| {
            let ids = store
                .get_owner_objects(*owner, None, None, 1000, None, usize::MAX, &restored.db)?
                .objects
                .into_iter()
                .map(|(object, _)| object.id())
                .collect();
            Ok((*owner, ids))
        })
        .collect()
}

fn live_owned_object_marker_rows(
    restored: &IndexedRestore,
) -> Result<BTreeSet<ObjectReference>, anyhow::Error> {
    Ok(restored
        .db
        .live_owned_object_markers_test_only()?
        .into_iter()
        .collect())
}

fn object_rows(restored: &IndexedRestore) -> Result<BTreeSet<ObjectReference>, anyhow::Error> {
    restored
        .db
        .iter_live_object_set()
        .map(|live_object| Ok(live_object?.object_reference()))
        .collect()
}

/// Restoring with four inserts at once gives the same rows as restoring with
/// one: objects, live object markers, state hash and owner index rows. Each
/// side is also compared with what the test put into the source, because two
/// restores that both miss a row would agree with each other.
#[tokio::test]
async fn restoring_four_partitions_at_once_gives_the_rows_of_one_at_a_time()
-> Result<(), anyhow::Error> {
    let dir = iota_common::tempdir();
    let owners = [1u16, 2, 3].map(Address::from_u16);
    let mut expected_owner_rows: Vec<(Address, BTreeSet<ObjectId>)> = owners
        .iter()
        .map(|owner| (*owner, BTreeSet::new()))
        .collect();
    let mut expected_objects = BTreeSet::new();
    let mut expected_markers = BTreeSet::new();
    let snapshot = write_several_partitions_snapshot_of(dir.path(), |db| {
        let mut id = ObjectId::ZERO;
        for i in 0..60usize {
            let is_child_object = i % 10 == 5;
            let object = if is_child_object {
                // Owned by an object, so a child object without a marker.
                Object::with_object_owner_for_testing(id, ObjectId::ZERO)
            } else if i % 4 == 0 {
                Object::immutable_with_id_for_testing(id)
            } else {
                let owner_index = i % 3;
                expected_owner_rows[owner_index].1.insert(id);
                Object::with_id_owner_for_testing(id, owners[owner_index])
            };
            db.insert_store_object_v2_test_only(object.clone(), Some(0))?;
            expected_objects.insert(object.object_ref());
            if !is_child_object {
                expected_markers.insert(object.object_ref());
            }
            id = id.next_lexicographical();
        }
        Ok(())
    })
    .await?;

    let one_at_a_time = restore_with_rpc_indexes(&snapshot, &dir.path().join("k1"), 1).await?;
    let four_at_once = restore_with_rpc_indexes(&snapshot, &dir.path().join("k4"), 4).await?;
    assert_eq!(one_at_a_time.max_num_inserts_in_progress, 1);
    assert!(
        four_at_once.max_num_inserts_in_progress >= 2,
        "no two inserts overlapped with four inserts at once"
    );

    let source_hash = accumulate_live_object_set(&snapshot.source_db).digest();
    assert_eq!(one_at_a_time.partial_hashes.digest(), source_hash);
    assert_eq!(four_at_once.partial_hashes.digest(), source_hash);

    let one_at_a_time_rows = (
        object_rows(&one_at_a_time)?,
        live_owned_object_marker_rows(&one_at_a_time)?,
        owner_index_rows(&one_at_a_time, &owners)?,
    );
    let four_at_once_rows = (
        object_rows(&four_at_once)?,
        live_owned_object_marker_rows(&four_at_once)?,
        owner_index_rows(&four_at_once, &owners)?,
    );
    assert_eq!(one_at_a_time_rows, four_at_once_rows);
    assert_eq!(one_at_a_time_rows.0, expected_objects);
    assert_eq!(one_at_a_time_rows.2, expected_owner_rows);
    assert!(expected_owner_rows.iter().all(|(_, ids)| !ids.is_empty()));
    assert_eq!(one_at_a_time_rows.1, expected_markers);
    assert!(!expected_markers.is_empty());
    Ok(())
}

/// A restorer opened for fewer partitions at once than the inserts the restore
/// target is asked for is a programming error.
#[tokio::test]
#[should_panic(expected = "partitions at once")]
async fn a_restore_target_with_a_restorer_opened_for_fewer_partitions_at_once_panics() {
    let dir = iota_common::tempdir();
    let db = Arc::new(AuthorityPerpetualTables::open(&dir.path().join("db"), None));
    let restorer = open_rpc_indexes_restorer(dir.path().join(RPC_INDEXES_DIR), 2);
    RestoreWithIndexes::new(db, Some(restorer), NonZeroUsize::new(3).unwrap());
}

/// The default number of inserts at once is the number of logical cores minus
/// one, at least 1 and at most 4.
#[test]
fn the_default_insert_concurrency_is_the_cores_minus_one_from_1_to_4() {
    for (cores, expected) in [(1, 1), (2, 1), (3, 2), (4, 3), (5, 4), (32, 4)] {
        assert_eq!(
            default_insert_concurrency_for_cores(cores).get(),
            expected,
            "{cores} cores"
        );
    }
}

#[tokio::test]
async fn the_restore_target_returns_the_number_of_concurrent_inserts_it_was_given() {
    let dir = iota_common::tempdir();
    let db = Arc::new(AuthorityPerpetualTables::open(&dir.path().join("db"), None));
    let restorer = open_rpc_indexes_restorer(dir.path().join(RPC_INDEXES_DIR), 4);
    let max_concurrent_inserts = NonZeroUsize::new(3).unwrap();
    assert_eq!(
        RestoreWithIndexes::new(db.clone(), Some(restorer), max_concurrent_inserts)
            .max_concurrent_inserts(),
        max_concurrent_inserts
    );
    assert_eq!(
        RestoreWithIndexes::new(db, None, max_concurrent_inserts).max_concurrent_inserts(),
        max_concurrent_inserts
    );
}

/// The pauses between two attempts of a file in the restore tests below, which
/// run in real time.
const TEST_RETRY_PAUSE: Duration = Duration::from_millis(1);

/// A download that fails with a transient error is retried after a pause, and
/// the restore completes. With one download at a time, no other file starts
/// while the failed one waits for its next attempt.
#[tokio::test]
async fn a_failed_download_is_retried_and_the_restore_completes() {
    let mut fixture = RestoreFixture::new(|store| store.with_transient_failures(0, 1), 1)
        .await
        .unwrap();
    fixture.reader = fixture
        .reader
        .clone()
        .with_download_retry_pauses(TEST_RETRY_PAUSE);
    let restore_target = fixture.restore_target(InsertHook::None);
    fixture.read(&restore_target).await.unwrap();
    fixture.assert_restored().unwrap();

    let object_file_downloads = fixture.store.object_file_download_log();
    assert_eq!(
        object_file_downloads.len(),
        fixture.snapshot.num_partitions + 1
    );
    assert_eq!(
        object_file_downloads[0], object_file_downloads[1],
        "the failed file must be downloaded again before any other file"
    );
}

/// A download that keeps failing ends the restore once its attempts and the
/// pauses between them used up the retry timeout. With one download at a
/// time, no other object file is tried meanwhile.
#[tokio::test]
async fn a_download_that_keeps_failing_ends_the_restore_when_its_retry_time_is_used_up() {
    let mut fixture = RestoreFixture::new(|store| store.with_transient_failures(0, usize::MAX), 1)
        .await
        .unwrap();
    fixture.reader = fixture
        .reader
        .clone()
        .with_download_retry_timeout(Duration::from_millis(500))
        .with_download_retry_pauses(TEST_RETRY_PAUSE);
    let restore_target = fixture.restore_target(InsertHook::None);
    let error = tokio::time::timeout(WAIT_LIMIT, fixture.read(&restore_target))
        .await
        .expect("the restore must end after the retries of a download ran out")
        .expect_err("a download that keeps failing ends the restore with an error");
    let message = format!("{error:#}");
    assert!(
        message.contains("failed to download") && message.contains("connection reset by the test"),
        "unexpected error: {message}"
    );
    let object_file_downloads = fixture.store.object_file_download_log();
    assert!(
        object_file_downloads.len() >= 2,
        "{object_file_downloads:?}"
    );
    assert!(
        object_file_downloads
            .iter()
            .all(|path| *path == object_file_downloads[0]),
        "no other object file may be tried: {object_file_downloads:?}"
    );
}

/// When every object file download fails, the restore ends once the first
/// file used up its retry time, and no more object files are tried than
/// downloads run at once.
#[tokio::test]
async fn downloads_that_keep_failing_end_the_restore() {
    const NUM_PARALLEL_DOWNLOADS: usize = 3;
    let mut fixture = RestoreFixture::new(
        |store| store.with_every_download_failing(),
        NUM_PARALLEL_DOWNLOADS,
    )
    .await
    .unwrap();
    fixture.reader = fixture
        .reader
        .clone()
        .with_download_retry_timeout(Duration::from_millis(500))
        .with_download_retry_pauses(TEST_RETRY_PAUSE);
    let restore_target = fixture.restore_target(InsertHook::None);
    let error = tokio::time::timeout(WAIT_LIMIT, fixture.read(&restore_target))
        .await
        .expect("the restore must end when the downloads keep failing")
        .expect_err("downloads that keep failing end the restore with an error");
    let message = format!("{error:#}");
    assert!(
        message.contains("connection reset by the test"),
        "unexpected error: {message}"
    );
    let attempted_files: BTreeSet<String> = fixture
        .store
        .object_file_download_log()
        .into_iter()
        .collect();
    assert!(
        attempted_files.len() <= NUM_PARALLEL_DOWNLOADS,
        "{attempted_files:?}"
    );
}

/// When the server throttles, the number of parallel downloads bounds the
/// downloads that run at the server. The store throttles an object file
/// download that would make more than two run at once. Of the first five
/// downloads, two wait at the gate, and the other three are throttled. The
/// first throttled one lowers the number of parallel downloads from five to
/// two. The throttled
/// files wait for their next attempts, and the running and waiting files
/// together reach the maximum of five, so no file starts until the gate opens.
/// From then on, no more than two downloads run at once.
#[tokio::test]
async fn after_throttled_downloads_no_more_downloads_run_at_once_than_the_reduced_limit() {
    const NUM_PARALLEL_DOWNLOADS: usize = 5;
    const MAX_DOWNLOADS_AT_THE_SERVER: usize = 2;
    const REDUCED_LIMIT: usize = 2;
    // The downloads that are throttled before the gate opens.
    const NUM_THROTTLED_FILES: usize = NUM_PARALLEL_DOWNLOADS - MAX_DOWNLOADS_AT_THE_SERVER;
    let log_dir = iota_common::tempdir();
    let log_path = log_dir.path().join("log");
    let _log_guard = capture_default_tool_logs(&log_path).unwrap();
    let mut fixture = RestoreFixture::new(
        |store| {
            store
                .with_gate_after(0)
                .with_throttling_above(MAX_DOWNLOADS_AT_THE_SERVER)
        },
        NUM_PARALLEL_DOWNLOADS,
    )
    .await
    .unwrap();
    // Ten successful downloads at the reduced limit raise it again. All but
    // the two downloads at the gate start at the reduced limit.
    assert!(
        fixture.snapshot.num_partitions - 2 < 10,
        "with {} partitions the limit can grow back",
        fixture.snapshot.num_partitions
    );
    fixture.reader = fixture
        .reader
        .clone()
        .with_download_retry_pauses(TEST_RETRY_PAUSE);
    let store = fixture.store.clone();
    let restore_target = fixture.restore_target(InsertHook::None);
    let (result, ()) = tokio::join!(fixture.read(&restore_target), async {
        wait_until("the lower limit", || {
            fs::read_to_string(&log_path)
                .unwrap()
                .contains("Parallel downloads reduced from 5 to 2")
        })
        .await;
        store.open_gate();
    });

    let max_in_flight = store.max_num_downloads_in_flight_after_gate_opened();
    assert!(
        max_in_flight <= REDUCED_LIMIT,
        "{max_in_flight} downloads ran at once after the limit went down to {REDUCED_LIMIT}"
    );
    assert!(
        max_in_flight > 0,
        "no download started after the limit went down"
    );
    // A throttled file may be retried, and throttled again, before the last
    // of the other files is throttled.
    assert!(store.num_throttled() >= NUM_THROTTLED_FILES);
    result.unwrap();
    fixture.assert_restored().unwrap();
    let logs = fs::read_to_string(&log_path).unwrap();
    assert!(
        logs.contains("Parallel downloads reduced from 5 to 2"),
        "{logs}"
    );
}

/// Failed downloads of different files, with successful ones between them,
/// do not end the restore: each failed file is retried after a pause. With one
/// download at a time, the first file fails once and is retried, and so is
/// the second. `iota-tool` shows the operator, without `--verbose`, each
/// failed attempt and that the file is tried again.
#[tokio::test]
async fn downloads_that_fail_with_successes_between_them_do_not_end_the_restore() {
    let log_dir = iota_common::tempdir();
    let log_path = log_dir.path().join("log");
    let _log_guard = capture_default_tool_logs(&log_path).unwrap();
    let mut fixture = RestoreFixture::new(
        |store| {
            store
                .with_transient_failures(0, 1)
                .with_transient_failures(2, 1)
        },
        1,
    )
    .await
    .unwrap();
    fixture.reader = fixture
        .reader
        .clone()
        .with_download_retry_pauses(TEST_RETRY_PAUSE);
    let restore_target = fixture.restore_target(InsertHook::None);
    fixture.read(&restore_target).await.unwrap();
    fixture.assert_restored().unwrap();

    let failed_files = fixture.store.transiently_failing_paths();
    let downloads = fixture.store.object_file_download_log();
    assert_eq!(failed_files.len(), 2, "{failed_files:?}");
    assert_eq!(
        downloads.len(),
        fixture.snapshot.num_partitions + 2,
        "{downloads:?}"
    );
    let logs = fs::read_to_string(&log_path).unwrap();
    for failed_file in &failed_files {
        assert_eq!(
            fixture.store.num_downloads_of(failed_file),
            2,
            "{failed_file}: {downloads:?}"
        );
        let line_start = format!("Download of {failed_file} failed, next attempt in");
        assert_eq!(logs.matches(&line_start).count(), 1, "{line_start}: {logs}");
    }
    assert!(!logs.contains("its retries ran out"), "{logs}");
}

/// The reference files and the object files share one limit of parallel
/// downloads. The first attempt of every reference file is throttled, which
/// lowers the limit from two to one. Fewer than ten reference files are
/// downloaded at that limit, so it is back at two only after the first object
/// files, which come after the checksums of the reference files.
#[tokio::test]
async fn a_limit_that_throttled_reference_files_lowered_holds_for_the_object_files() {
    let log_dir = iota_common::tempdir();
    let log_path = log_dir.path().join("log");
    let _log_guard = capture_default_tool_logs(&log_path).unwrap();
    let mut fixture = RestoreFixture::new(
        |store| {
            store.with_failing_attempts_of(".ref", 1, Some(http::StatusCode::TOO_MANY_REQUESTS))
        },
        2,
    )
    .await
    .unwrap();
    assert!(
        fixture.snapshot.num_partitions < 10,
        "with {} reference files the limit grows back before the object files",
        fixture.snapshot.num_partitions
    );
    fixture.reader = fixture
        .reader
        .clone()
        .with_download_retry_pauses(TEST_RETRY_PAUSE);
    let restore_target = fixture.restore_target(InsertHook::None);
    fixture.read(&restore_target).await.unwrap();
    fixture.assert_restored().unwrap();

    let lines = operator_lines(&fs::read_to_string(&log_path).unwrap());
    let ref_files: BTreeSet<String> = fixture
        .store
        .download_log()
        .into_iter()
        .filter(|path| path.ends_with(".ref"))
        .collect();
    assert_eq!(ref_files.len(), fixture.snapshot.num_partitions);
    for ref_file in &ref_files {
        assert_eq!(fixture.store.num_downloads_of(ref_file), 2, "{ref_file}");
        let line_start = format!("Download of {ref_file} failed, next attempt in");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with(&line_start))
                .count(),
            1,
            "{line_start}: {lines:#?}"
        );
    }
    assert_eq!(
        fixture.store.num_object_file_downloads(),
        fixture.snapshot.num_partitions
    );
    let limit_lines: Vec<&String> = lines
        .iter()
        .filter(|line| line.starts_with("Parallel downloads"))
        .collect();
    assert_eq!(
        limit_lines,
        [
            "Parallel downloads reduced from 2 to 1, the download server asks for fewer requests",
            "Parallel downloads are back at 2",
        ],
        "{lines:#?}"
    );
    let position_of = |ends_with: &str| {
        lines
            .iter()
            .position(|line| line.ends_with(ends_with))
            .unwrap_or_else(|| panic!("no line ends with {ends_with:?}: {lines:#?}"))
    };
    assert!(
        position_of("Checksumming complete") < position_of("Parallel downloads are back at 2"),
        "{lines:#?}"
    );
}

/// A fixture whose store fails every download attempt of each file whose path
/// ends with `suffix`, read one download at a time with a retry timeout of
/// 250 ms.
async fn fixture_with_every_attempt_failing_of(suffix: &'static str) -> RestoreFixture {
    let mut fixture = RestoreFixture::new(
        |store| store.with_failing_attempts_of(suffix, usize::MAX, None),
        1,
    )
    .await
    .unwrap();
    fixture.reader = fixture
        .reader
        .clone()
        .with_download_retry_timeout(Duration::from_millis(250))
        .with_download_retry_pauses(TEST_RETRY_PAUSE);
    fixture
}

/// The files that `store` was asked for, except the MANIFEST, which the
/// reader downloads when it is made.
fn files_downloaded_after_the_manifest(store: &ObservedStore) -> BTreeSet<String> {
    store
        .download_log()
        .into_iter()
        .filter(|path| path != "epoch_0/MANIFEST")
        .collect()
}

/// Checks what the caller and the operator see after the attempts of `path`
/// kept failing until they ended the read with `error`: each failed attempt
/// gives a line, and the last one tells why the read ends. On a real clock the
/// time between two attempts is longer than a pause of 1 ms, so the time
/// without progress can end the read before the retry time of the file does.
fn assert_ended_by_a_file_that_keeps_failing(
    store: &ObservedStore,
    path: &str,
    error: &anyhow::Error,
    logs: &str,
) {
    let message = format!("{error:#}");
    assert!(
        message.starts_with(&format!("failed to download {path}"))
            && message.ends_with("connection reset by the test"),
        "{message}"
    );
    let num_attempts = store.num_downloads_of(path);
    assert!(num_attempts >= 2, "{num_attempts} attempts");
    let lines = operator_lines(logs);
    let download_lines: Vec<&String> = lines
        .iter()
        .filter(|line| line.starts_with("Download of "))
        .collect();
    assert_eq!(download_lines.len(), num_attempts, "{lines:#?}");
    let (last_line, retry_lines) = download_lines.split_last().unwrap();
    for line in retry_lines {
        assert!(
            line.starts_with(&format!("Download of {path} failed, next attempt in ")),
            "{lines:#?}"
        );
    }
    assert!(
        last_line.starts_with(&format!(
            "Download of {path} failed, its retries ran out after "
        )) || last_line.starts_with(&format!(
            "Download of {path} failed, and no download made progress for "
        )),
        "{lines:#?}"
    );
}

/// The retry timeout of the reader holds for the reference files: one that
/// keeps failing ends the restore after that long, and no object file is
/// downloaded.
#[tokio::test]
async fn a_reference_file_that_keeps_failing_ends_the_restore_after_the_retry_timeout() {
    let log_dir = iota_common::tempdir();
    let log_path = log_dir.path().join("log");
    let _log_guard = capture_default_tool_logs(&log_path).unwrap();
    let mut fixture = fixture_with_every_attempt_failing_of(".ref").await;
    let restore_target = fixture.restore_target(InsertHook::None);
    let error = tokio::time::timeout(WAIT_LIMIT, fixture.read(&restore_target))
        .await
        .expect("the restore must end once the retries of a reference file ran out")
        .expect_err("a reference file that keeps failing ends the restore with an error");

    let downloaded_files = files_downloaded_after_the_manifest(&fixture.store);
    assert_eq!(downloaded_files.len(), 1, "{downloaded_files:?}");
    let ref_file = downloaded_files.first().unwrap();
    assert!(ref_file.ends_with(".ref"), "{ref_file}");
    assert_ended_by_a_file_that_keeps_failing(
        &fixture.store,
        ref_file,
        &error,
        &fs::read_to_string(&log_path).unwrap(),
    );
}

/// The retry timeout of the reader holds for EPOCH_INFO: when it keeps
/// failing, its read ends after that long.
#[tokio::test]
async fn an_epoch_info_file_that_keeps_failing_ends_its_read_after_the_retry_timeout() {
    let log_dir = iota_common::tempdir();
    let log_path = log_dir.path().join("log");
    let _log_guard = capture_default_tool_logs(&log_path).unwrap();
    let fixture = fixture_with_every_attempt_failing_of("EPOCH_INFO").await;
    let error = tokio::time::timeout(WAIT_LIMIT, fixture.reader.read_epoch_info())
        .await
        .expect("the read must end once the retries of EPOCH_INFO ran out")
        .expect_err("an EPOCH_INFO file that keeps failing ends its read with an error");

    assert_eq!(
        files_downloaded_after_the_manifest(&fixture.store),
        BTreeSet::from(["epoch_0/EPOCH_INFO".to_owned()])
    );
    assert_ended_by_a_file_that_keeps_failing(
        &fixture.store,
        "epoch_0/EPOCH_INFO",
        &error,
        &fs::read_to_string(&log_path).unwrap(),
    );
}

/// Bytes that failed attempts of object files receive count as progress, so
/// the restore goes on until a file used up its own retry time. The second of
/// two downloads at once is throttled, which lowers the limit to one, and the
/// two files take turns. Every attempt that is not throttled receives the file
/// and then fails, after 50 ms. No download succeeds for longer than the retry
/// timeout of 150 ms.
#[tokio::test]
async fn bytes_of_failed_object_file_attempts_keep_the_restore_going_until_a_files_retry_time_is_used_up()
 {
    let log_dir = iota_common::tempdir();
    let log_path = log_dir.path().join("log");
    let _log_guard = capture_default_tool_logs(&log_path).unwrap();
    let mut fixture = RestoreFixture::new(
        |store| {
            store
                .with_throttling_above(1)
                .with_delay(Duration::from_millis(50))
                .with_every_download_failing_after_its_bytes()
        },
        2,
    )
    .await
    .unwrap();
    fixture.reader = fixture
        .reader
        .clone()
        .with_download_retry_timeout(Duration::from_millis(150))
        .with_download_retry_pauses(TEST_RETRY_PAUSE);
    let restore_target = fixture.restore_target(InsertHook::None);
    let error = tokio::time::timeout(WAIT_LIMIT, fixture.read(&restore_target))
        .await
        .expect("the restore must end once the retries of a file ran out")
        .expect_err("object files that keep failing end the restore with an error");

    let message = format!("{error:#}");
    assert!(
        message.starts_with("failed to download epoch_0/")
            && message.ends_with(".obj: connection reset by the test after the bytes"),
        "{message}"
    );
    let attempts = fixture.store.object_file_download_log();
    assert_eq!(
        attempts.iter().collect::<BTreeSet<_>>().len(),
        2,
        "{attempts:?}"
    );
    let lines = operator_lines(&fs::read_to_string(&log_path).unwrap());
    let download_lines: Vec<&String> = lines
        .iter()
        .filter(|line| line.starts_with("Download of "))
        .collect();
    assert_eq!(download_lines.len(), attempts.len(), "{lines:#?}");
    let (last_line, retry_lines) = download_lines.split_last().unwrap();
    assert!(
        retry_lines
            .iter()
            .all(|line| line.contains(" failed, next attempt in ")),
        "{lines:#?}"
    );
    assert!(
        last_line.contains(" failed, its retries ran out after "),
        "{lines:#?}"
    );
}

/// The `.ref` files that a read left in `restore_dir`.
fn local_ref_files(restore_dir: &std::path::Path) -> Vec<PathBuf> {
    fs::read_dir(restore_dir.join("epoch_0"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "ref"))
        .collect()
}

/// A read that continues an interrupted read into the same database
/// downloads no reference file again and only the object files of the
/// partitions the database does not hold yet. Its state hashes still cover
/// every partition.
#[tokio::test]
async fn a_second_read_downloads_only_the_partitions_that_are_not_inserted() {
    // One download and one insert at a time: the fourth download fails after
    // the first two partitions are inserted.
    let mut fixture = RestoreFixture::new(|store| store.with_failing_download(3), 1)
        .await
        .unwrap();
    let restore_target = fixture.restore_target(InsertHook::None);
    fixture
        .read(&restore_target)
        .await
        .expect_err("the failed download ends the first read");
    let num_inserted = restore_target.num_completed_inserts.load(Ordering::SeqCst);
    assert!(num_inserted >= 2, "only {num_inserted} partitions inserted");
    drop(restore_target);

    let store = Arc::new(fixture.snapshot.observed_store());
    let mut reader = fixture
        .snapshot
        .reader_with_reset(store.clone(), 2, true)
        .await
        .unwrap();
    let restore_target =
        HookedRestore::new(fixture.restored_db.clone(), store.clone(), InsertHook::None);
    let (partial_hashes, partial_num_objects) =
        read_with_partial_hashes(&mut reader, &restore_target)
            .await
            .unwrap();

    fixture.assert_restored().unwrap();
    assert_eq!(
        store.num_object_file_downloads(),
        fixture.snapshot.num_partitions - num_inserted
    );
    assert!(
        !store
            .download_log()
            .iter()
            .any(|path| path.ends_with(".ref")),
        "{:?}",
        store.download_log()
    );
    assert_eq!(partial_num_objects, fixture.snapshot.num_objects);
    assert_eq!(
        partial_hashes.digest(),
        accumulate_live_object_set(&fixture.snapshot.source_db).digest()
    );
}

/// `iota-tool` continues a restore in a new process: it opens the database
/// again and reads into a restore target without RPC indexes. That read
/// downloads the object files of exactly the partitions that the first read
/// did not insert. The database then holds the objects and the live owned
/// object markers of the source.
#[tokio::test]
async fn a_continued_read_without_rpc_indexes_after_a_reopen_downloads_only_missing_partitions() {
    let num_parallel_inserts = NonZeroUsize::new(2).unwrap();
    let dir = iota_common::tempdir();
    let db_path = dir.path().join("restored_db");
    let mut expected_markers = HashSet::new();
    let snapshot = write_several_partitions_snapshot_of(dir.path(), |db| {
        expected_markers = insert_objects_of_every_kind_of_owner(db)?;
        Ok(())
    })
    .await
    .unwrap();

    // One download at a time: the fourth download fails after at least two
    // partitions are inserted.
    let store = Arc::new(snapshot.observed_store().with_failing_download(3));
    let mut reader = snapshot.reader(store.clone(), 1).await.unwrap();
    let db = Arc::new(AuthorityPerpetualTables::open(&db_path, None));
    let restore_target = HookedRestore::new(
        Arc::new(RestoreWithIndexes::new(
            db.clone(),
            None,
            num_parallel_inserts,
        )),
        store,
        InsertHook::None,
    );
    read_with_partial_hashes(&mut reader, &restore_target)
        .await
        .expect_err("the failed download ends the first read");
    let inserted_object_files: BTreeSet<String> = restore_target
        .inserted_partitions
        .lock()
        .unwrap()
        .iter()
        .map(|partition| {
            partition
                .file_path(&ObjectPath::from("epoch_0"))
                .to_string()
        })
        .collect();
    drop(restore_target);
    drop(Arc::into_inner(db).expect("nothing else holds the database after the first read"));

    let mut missing_object_files: Vec<String> = preloaded_object_files(&snapshot)
        .unwrap()
        .into_keys()
        .filter(|path| !inserted_object_files.contains(path))
        .collect();
    missing_object_files.sort();
    assert!(
        inserted_object_files.len() >= 2 && !missing_object_files.is_empty(),
        "inserted {inserted_object_files:?}, missing {missing_object_files:?}"
    );

    let db = Arc::new(AuthorityPerpetualTables::open(&db_path, None));
    let store = Arc::new(snapshot.observed_store());
    let mut reader = snapshot
        .reader_with_reset(store.clone(), 2, true)
        .await
        .unwrap();
    read_with_partial_hashes(
        &mut reader,
        &RestoreWithIndexes::new(db.clone(), None, num_parallel_inserts),
    )
    .await
    .unwrap();

    let mut downloaded_object_files = store.object_file_download_log();
    downloaded_object_files.sort();
    assert_eq!(downloaded_object_files, missing_object_files);
    compare_live_objects(&snapshot.source_db, &db).unwrap();
    let markers: HashSet<_> = db
        .live_owned_object_markers_test_only()
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(markers, expected_markers);
}

/// A local reference file that does not match the manifest is downloaded
/// again, and the object file of its partition with it.
#[tokio::test]
async fn a_local_ref_file_that_does_not_match_the_manifest_is_downloaded_again() {
    let mut fixture = RestoreFixture::new(|store| store, 2).await.unwrap();
    let restore_target = fixture.restore_target(InsertHook::None);
    fixture.read(&restore_target).await.unwrap();
    drop(restore_target);
    let ref_files = local_ref_files(&fixture.snapshot.restore_dir);
    let changed_ref_file = ref_files.first().unwrap();
    fs::write(changed_ref_file, b"not the reference file").unwrap();

    let store = Arc::new(fixture.snapshot.observed_store());
    let mut reader = fixture
        .snapshot
        .reader_with_reset(store.clone(), 2, true)
        .await
        .unwrap();
    let restore_target =
        HookedRestore::new(fixture.restored_db.clone(), store.clone(), InsertHook::None);
    read_with_partial_hashes(&mut reader, &restore_target)
        .await
        .unwrap();

    fixture.assert_restored().unwrap();
    let ref_file_downloads: Vec<String> = store
        .download_log()
        .into_iter()
        .filter(|path| path.ends_with(".ref"))
        .collect();
    let changed_ref_file_name = changed_ref_file.file_name().unwrap().to_str().unwrap();
    assert_eq!(ref_file_downloads.len(), 1, "{ref_file_downloads:?}");
    assert!(
        ref_file_downloads[0].ends_with(changed_ref_file_name),
        "{ref_file_downloads:?}"
    );
    assert_eq!(store.num_object_file_downloads(), 1);
}

/// A continued read whose MANIFEST download is empty fails instead of
/// reading the MANIFEST that an earlier read left.
#[tokio::test]
async fn a_continued_read_does_not_read_an_old_manifest() {
    let dir = iota_common::tempdir();
    let remote_dir = dir.path().join("remote_with_empty_manifest");
    fs::create_dir_all(remote_dir.join("epoch_0")).unwrap();
    fs::write(remote_dir.join("epoch_0").join("MANIFEST"), b"").unwrap();
    let restore_dir = dir.path().join("restore");
    let local_manifest = restore_dir.join("epoch_0").join("MANIFEST");
    fs::create_dir_all(local_manifest.parent().unwrap()).unwrap();
    fs::write(&local_manifest, b"a MANIFEST of an earlier read").unwrap();

    let result = StateSnapshotReaderV1::new_from_store(
        0,
        Arc::new(file_store(&remote_dir)),
        &ObjectStoreConfig {
            object_store: Some(ObjectStoreType::File),
            directory: Some(restore_dir),
            ..Default::default()
        },
        NonZeroUsize::MIN,
        MultiProgress::with_draw_target(ProgressDrawTarget::hidden()),
        true, // skip_reset_local_store
    )
    .await;
    assert!(result.is_err());
    assert!(!local_manifest.exists());
}

/// The first live object of `snapshot`'s source database.
fn some_live_object(snapshot: &WrittenSnapshot) -> ObjectReference {
    snapshot
        .source_db
        .iter_live_object_set()
        .next()
        .unwrap()
        .unwrap()
        .object_reference()
}

/// Checks that `restore_target`, which restores into the source database of
/// `snapshot`, reports a partition as inserted exactly when that database
/// holds the partition's last object with the same version and digest.
async fn assert_partition_is_inserted_by_its_last_object(
    restore_target: &impl Restore,
    snapshot: &WrittenSnapshot,
) {
    let object = some_live_object(snapshot);
    assert!(restore_target.partition_is_inserted(&object).await.unwrap());
    let absent_id = ObjectReference::new(ObjectId::MAX, object.version, object.digest);
    let newer_version = ObjectReference::new(
        object.object_id,
        Version::from_u64(object.version.as_u64() + 1),
        object.digest,
    );
    let other_digest = ObjectReference::new(
        object.object_id,
        object.version,
        ObjectDigest::OBJECT_DELETED,
    );
    for not_held in [absent_id, newer_version, other_digest] {
        assert!(
            !restore_target
                .partition_is_inserted(&not_held)
                .await
                .unwrap(),
            "{not_held:?}"
        );
    }
}

/// The perpetual tables report a partition as inserted exactly when they hold
/// its last object with the same version and digest.
#[tokio::test]
async fn the_perpetual_tables_report_a_partition_as_inserted_by_its_last_object() {
    let dir = iota_common::tempdir();
    let snapshot = write_snapshot(dir.path(), 10, FileCompression::Zstd, FILE_MAX_BYTES)
        .await
        .unwrap();
    let empty_db = AuthorityPerpetualTables::open(&dir.path().join("empty_db"), None);
    assert!(
        !empty_db
            .partition_is_inserted(&some_live_object(&snapshot))
            .await
            .unwrap()
    );
    assert_partition_is_inserted_by_its_last_object(&*snapshot.source_db, &snapshot).await;
}

/// The restore target of a continued restore builds no RPC indexes. It reports
/// a partition as inserted exactly when the database holds the partition's last
/// object with the same version and digest.
#[tokio::test]
async fn a_restore_target_without_rpc_indexes_reports_a_partition_as_inserted_by_its_last_object() {
    let dir = iota_common::tempdir();
    let snapshot = write_snapshot(dir.path(), 10, FileCompression::Zstd, FILE_MAX_BYTES)
        .await
        .unwrap();
    let restore_target =
        RestoreWithIndexes::new(snapshot.source_db.clone(), None, NonZeroUsize::MIN);
    assert_partition_is_inserted_by_its_last_object(&restore_target, &snapshot).await;
}

/// A restore target that builds RPC indexes cannot keep the indexes of an
/// earlier run, so it reports no partition as inserted.
#[tokio::test]
async fn a_restore_target_that_builds_rpc_indexes_reports_no_partition_as_inserted() {
    let dir = iota_common::tempdir();
    let snapshot = write_snapshot(dir.path(), 10, FileCompression::Zstd, FILE_MAX_BYTES)
        .await
        .unwrap();
    let restorer = open_rpc_indexes_restorer(dir.path().join(RPC_INDEXES_DIR), 1);
    let restore_target = RestoreWithIndexes::new(
        snapshot.source_db.clone(),
        Some(restorer),
        NonZeroUsize::MIN,
    );
    assert!(
        !restore_target
            .partition_is_inserted(&some_live_object(&snapshot))
            .await
            .unwrap()
    );
}

/// A restore target that only inserts partitions.
struct InsertOnlyRestore(Arc<AuthorityPerpetualTables>);

impl Restore for InsertOnlyRestore {
    async fn insert_partition(
        &self,
        file_metadata: FileMetadata,
        bytes: bytes::Bytes,
        expected_checksum: &[u8; 32],
    ) -> anyhow::Result<()> {
        self.0
            .insert_partition(file_metadata, bytes, expected_checksum)
            .await
    }
}

/// A restore target that does not say otherwise reports no partition as
/// inserted, so the reader inserts every partition.
#[tokio::test]
async fn the_default_restore_target_reports_no_partition_as_inserted() {
    let dir = iota_common::tempdir();
    let snapshot = write_snapshot(dir.path(), 10, FileCompression::Zstd, FILE_MAX_BYTES)
        .await
        .unwrap();
    let restore_target = InsertOnlyRestore(snapshot.source_db.clone());
    assert!(
        !restore_target
            .partition_is_inserted(&some_live_object(&snapshot))
            .await
            .unwrap()
    );
}
