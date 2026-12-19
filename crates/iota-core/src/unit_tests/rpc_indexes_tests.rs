// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
};

use iota_json_rpc_types::IotaObjectDataFilter;
use iota_sdk_move_types::iota_framework::{
    builtin_authenticator_functions::PublicKeyFieldName, public_key::PublicKey,
};
use iota_sdk_types::{
    Address, Event, Identifier, MovePackage, MoveStruct, ObjectData, ObjectId, Owner, StructTag,
    TransactionDigest, TypeTag, Version,
};
use iota_types::{
    base_types::ObjectInfo,
    effects::TransactionEffectsAPI,
    error::{IotaError, IotaResult},
    full_checkpoint_content::CheckpointData,
    in_memory_storage::InMemoryStorage,
    messages_checkpoint::CheckpointContentsExt,
    object::{MoveStructExt, Object},
    storage::{
        DynamicFieldKey, ObjectStore, OwnedObjectCursor, PackageVersionInfo, PackageVersionKey,
    },
    test_checkpoint_data_builder::TestCheckpointDataBuilder,
};
use prometheus_filtered::Registry;
use typed_store::{Map, rocks::bulk_ingestion_options};

use super::{
    IndexGroup, RpcIndexesStore,
    jsonrpc_api::CachingLayoutResolver,
    live_scan::RpcIndexesRestorer,
    schema::{
        CoinIndexInfo, CoinIndexKey, OwnerIndexInfo, OwnerIndexKey, OwnerTypeFilter,
        account_key_id, owner_bounds,
    },
};
use crate::{checkpoints::CheckpointStore, test_utils::executed_checkpoint};

/// Prunes anchored on the store's newest history bucket, as reconfiguration
/// does.
fn prune_at_newest_epoch(store: &RpcIndexesStore) -> iota_types::error::IotaResult<Option<u64>> {
    let newest = store.retained_history_epochs().last().copied().unwrap_or(0);
    store
        .prune(newest)
        .map(|pruned| pruned.map(|pruned| pruned.earliest_retained))
}

/// Opens an `RpcIndexesStore` at `path` without running the rebuild path,
/// serving every group.
fn open_index_store(path: std::path::PathBuf) -> RpcIndexesStore {
    RpcIndexesStore::new_without_init(
        path,
        None,
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
    )
}

/// [`open_index_store`] with an explicit epoch retention.
fn open_index_store_with_retention(
    path: &std::path::Path,
    epochs_to_retain: Option<u64>,
) -> RpcIndexesStore {
    RpcIndexesStore::new_without_init_with_retention(
        path.to_path_buf(),
        None,
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
        epochs_to_retain,
    )
}

/// Closes the store's database, waiting until every handle is released
/// so the same path can be reopened.
async fn close_index_store(index_store: impl std::borrow::Borrow<RpcIndexesStore>) {
    let weak_db = index_store.borrow().tables.meta.db.close_handle();
    drop(index_store);
    assert!(super::wait_for_database_close(weak_db).await);
}

/// Closes the store and reopens the same path, as a restart does.
async fn reopen_index_store(
    index_store: RpcIndexesStore,
    path: std::path::PathBuf,
) -> RpcIndexesStore {
    close_index_store(index_store).await;
    open_index_store(path)
}

/// An empty authority store under `dir`.
fn open_authority_store(dir: &std::path::Path) -> std::sync::Arc<super::AuthorityStore> {
    let (perpetual_tables, historic_objects, historic_ledger, epoch_markers) =
        crate::authority::authority_store_tables::AuthorityPerpetualTables::
            open_with_historic_objects(dir, None)
            .unwrap();
    crate::authority::AuthorityStore::open_no_genesis(
        std::sync::Arc::new(perpetual_tables),
        std::sync::Arc::new(historic_objects),
        std::sync::Arc::new(historic_ledger),
        std::sync::Arc::new(epoch_markers),
        false,
        &Registry::default(),
    )
    .unwrap()
}

/// An authority state whose genesis checkpoint is executed, plus the
/// genesis transaction's digest.
async fn genesis_authority_state() -> (
    std::sync::Arc<crate::authority::AuthorityState>,
    TransactionDigest,
) {
    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let genesis_contents = checkpoint_store
        .get_checkpoint_contents(&genesis_checkpoint.contents_digest)
        .unwrap()
        .unwrap();
    let genesis_tx_digest = genesis_contents.iter().next().unwrap().transaction;
    (authority_state, genesis_tx_digest)
}

fn mark_checkpoint_executed(checkpoint_store: &CheckpointStore, sequence_number: u64) {
    let checkpoint = executed_checkpoint(0, sequence_number);
    checkpoint_store
        .insert_verified_checkpoint(&checkpoint)
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&checkpoint)
        .unwrap();
}

/// Seeds `epochs` history buckets with one transaction each.
fn seed_history_buckets(index_store: &RpcIndexesStore, epochs: u64) {
    for epoch in 0..epochs {
        let bucket = index_store.ensure_history_bucket(epoch).unwrap();
        let mut batch = index_store.tables.meta.batch();
        batch
            .insert_batch_tagged(&bucket.tx_order, [(epoch, TransactionDigest::random())])
            .unwrap();
        batch.write().unwrap();
    }
}

/// A `Field` object of a dynamic field of `parent`, the only kind of object
/// the dynamic-field index stores.
fn dynamic_field_object(parent: ObjectId, field_id: ObjectId) -> Object {
    let mut contents = field_id.into_bytes().to_vec();
    contents.extend_from_slice(&7u64.to_le_bytes()); // name
    contents.extend_from_slice(&8u64.to_le_bytes()); // value
    Object::new_move(
        MoveStruct::new_from_execution_with_limit(
            "0x2::dynamic_field::Field<u64,u64>"
                .parse::<StructTag>()
                .unwrap(),
            Version::MIN_VALID_INCL,
            contents,
            256,
        )
        .unwrap(),
        Owner::Object(parent),
        TransactionDigest::ZERO,
    )
}

/// An object of `object_type` with a random id and no contents beyond the id.
fn typed_object_for_testing(object_type: StructTag, owner: Owner) -> Object {
    let object_id = ObjectId::random();
    Object::new_move(
        MoveStruct::new_from_execution_with_limit(
            object_type,
            Version::MIN_VALID_INCL,
            object_id.into_bytes().to_vec(),
            256,
        )
        .unwrap(),
        owner,
        TransactionDigest::ZERO,
    )
}

/// A live `0x2::display::Display<T>` object publishing `fields` at `version`,
/// the on-chain template the live-object scan seeds the display index from.
fn display_object(displayed_type: &StructTag, fields: &[(&str, &str)], version: u16) -> Object {
    use iota_sdk_move_types::{
        iota_framework::{
            display::Display,
            object::UID,
            vec_map::{Entry, VecMap},
        },
        move_stdlib::string::String as MoveString,
    };

    let object_id = ObjectId::random();
    let fields_map = VecMap::new(
        fields
            .iter()
            .map(|(key, value)| {
                Entry::new(
                    MoveString::new(key.as_bytes().to_vec()),
                    MoveString::new(value.as_bytes().to_vec()),
                )
            })
            .collect(),
    );
    let display = Display::<()>::new(UID::new(object_id), fields_map, version);
    let display_type: StructTag = format!("0x2::display::Display<{displayed_type}>")
        .parse()
        .unwrap();
    Object::new_move(
        MoveStruct::new_from_execution_with_limit(
            display_type,
            Version::MIN_VALID_INCL,
            bcs::to_bytes(&display).unwrap(),
            256,
        )
        .unwrap(),
        Owner::Address(iota_types::base_types::dbg_addr(2)),
        TransactionDigest::ZERO,
    )
}

/// A Move package object, the only kind of object the package-version index
/// stores.
fn package_object_for_testing() -> Object {
    // The first version of a package is its own original package, so the
    // index needs no module bytes to derive the key from.
    let package = MovePackage::new(
        ObjectId::random(),
        Version::OBJECT_START,
        BTreeMap::new(),
        Vec::new(),
        BTreeMap::new(),
    );
    Object::new_package_from_data(
        ObjectData::Package(package),
        TransactionDigest::GENESIS_MARKER,
    )
}

/// Gives the object the checkpoint created under `object_idx` the type
/// `object_type`, keeping its id and version, and returns its id.
fn replace_created_object_type(
    checkpoint: &mut CheckpointData,
    object_idx: u64,
    object_type: StructTag,
) -> ObjectId {
    let object_id = TestCheckpointDataBuilder::derive_object_id(object_idx);
    let mut replaced = false;
    for tx in &mut checkpoint.transactions {
        for object in &mut tx.output_objects {
            if object.id() != object_id {
                continue;
            }
            *object = Object::new_move(
                MoveStruct::new_from_execution_with_limit(
                    object_type.clone(),
                    object.version(),
                    object_id.into_bytes().to_vec(),
                    256,
                )
                .unwrap(),
                object.owner,
                object.previous_transaction,
            );
            replaced = true;
        }
    }
    assert!(replaced, "the checkpoint created no object {object_idx}");
    object_id
}

/// `init` alone writes no watermark, so a crash before the WAL-less bulk
/// writes are flushed is detected on the next open instead of adopted.
#[tokio::test]
async fn rebuild_is_not_adopted_before_the_flush() {
    let dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    mark_checkpoint_executed(&checkpoint_store, 5);
    let authority_store = open_authority_store(&dir.path().join("store"));
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);

    let index_dir = dir.path().join("indexes");
    let (mut tables, table_options) =
        super::IndexStoreTables::open_for_bulk_ingestion(index_dir.clone());
    let sst_files = super::SstFiles::with_buffer_limit(&index_dir, &table_options, 1024).unwrap();
    tables
        .init(
            &authority_store,
            &checkpoint_store,
            &groups,
            sst_files,
            &Default::default(),
        )
        .unwrap();
    assert_eq!(tables.watermark.get(&()).unwrap(), None);
    assert_eq!(tables.history_watermark.get(&()).unwrap(), None);
    assert!(
        tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap(),
        "a store whose rebuild was not adopted must be wiped and rebuilt on the next open"
    );
}

/// Executing again a checkpoint the store held when it was opened changes
/// nothing, even when the store has no history rows for it, as after a
/// rebuild.
#[tokio::test]
async fn checkpoints_held_at_open_are_not_applied_again() {
    let dir = iota_common::tempdir();
    let path = dir.path().to_path_buf();
    let index_store = open_index_store(path.clone());
    let owner = TestCheckpointDataBuilder::derive_address(1);
    let gas = TypeTag::from(StructTag::new_gas());

    let mut builder = TestCheckpointDataBuilder::new(0);
    let mut checkpoints = Vec::new();
    for object_idx in 0..3 {
        builder = builder
            .start_transaction(0)
            .create_coin_object(object_idx, 1, 100, gas.clone())
            .finish_transaction();
        let checkpoint = builder.build_checkpoint();
        index_checkpoint_for_testing(&index_store, &checkpoint);
        checkpoints.push(checkpoint);
    }
    // A rebuild writes the live-state rows but leaves the history to the
    // backfill, so the replayed transactions are not found as indexed.
    let bucket = index_store.ensure_history_bucket(0).unwrap();
    let digests: Vec<_> = bucket
        .txs_seq
        .safe_iter()
        .map(|row| row.unwrap().0)
        .collect();
    let mut batch = index_store.tables.meta.batch();
    batch.delete_batch_tagged(&bucket.txs_seq, digests).unwrap();
    batch.write().unwrap();
    drop(bucket);

    let index_store = reopen_index_store(index_store, path).await;
    // Fills the balance cache, which a replayed commit would add to.
    assert_eq!(
        index_store.get_balance(owner, gas.clone()).unwrap().balance,
        300
    );

    for checkpoint in &checkpoints[1..] {
        index_checkpoint_for_testing(&index_store, checkpoint);
    }

    assert_eq!(index_store.tables.watermark.get(&()).unwrap(), Some(2));
    let balance = index_store.get_balance(owner, gas.clone()).unwrap();
    assert_eq!(balance.balance, 300);
    assert_eq!(balance.num_coins, 3);
    assert_eq!(
        index_store.get_balance_from_db(owner, &gas).unwrap(),
        balance
    );
}

/// A rebuild covers the executed checkpoint and every later one whose
/// transactions all have their outputs committed.
#[tokio::test]
async fn highest_checkpoint_with_committed_outputs() {
    let dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    let mut builder = TestCheckpointDataBuilder::new(0);
    let mut digests = Vec::new();
    for object_idx in 0..6 {
        builder = builder
            .start_transaction(0)
            .create_owned_object(object_idx)
            .finish_transaction();
        let checkpoint = builder.build_checkpoint();
        let verified = iota_types::messages_checkpoint::VerifiedCheckpoint::new_unchecked(
            checkpoint.checkpoint_summary.clone(),
        );
        checkpoint_store
            .insert_verified_checkpoint(&verified)
            .unwrap();
        checkpoint_store
            .insert_checkpoint_contents(&verified, checkpoint.checkpoint_contents.clone())
            .unwrap();
        digests.push(*checkpoint.transactions[0].effects.transaction_digest());
    }
    let highest = |executed, committed: &[TransactionDigest]| {
        super::highest_checkpoint_with_committed_outputs(&checkpoint_store, executed, |batch| {
            Ok(batch.iter().all(|digest| committed.contains(digest)))
        })
        .unwrap()
    };

    assert_eq!(highest(Some(3), &digests), Some(5));
    assert_eq!(highest(Some(3), &digests[..5]), Some(4));
    assert_eq!(highest(Some(3), &digests[..4]), Some(3));
    assert_eq!(highest(None, &digests), None);
}

/// When a store must be wiped and rebuilt.
#[tokio::test]
async fn needs_to_do_initialization_cases() {
    let tmp_dir = iota_common::tempdir();
    let cp_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(&cp_dir.path().join("checkpoints"));
    let index_store = open_index_store(tmp_dir.path().to_path_buf());
    let groups = BTreeSet::from([IndexGroup::JsonRpc]);

    // A database with data but no `meta` row predates per-checkpoint
    // indexing, and may hold the corrupted owner index of a snapshot restore.
    let owner = iota_types::base_types::dbg_addr(1);
    let object = iota_types::object::Object::with_id_owner_for_testing(
        iota_sdk_types::ObjectId::random(),
        owner,
    );
    let (owner_key, owner_info) = super::schema::OwnerIndexKey::for_object(owner, &object).unwrap();
    index_store
        .tables
        .owner
        .insert(&owner_key, &owner_info)
        .unwrap();
    index_store.tables.seed_meta(&groups).unwrap();
    assert_eq!(
        index_store.tables.meta.get(&()).unwrap(),
        None,
        "a database with data but no `meta` row must not be seeded"
    );
    assert!(
        index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap(),
        "a database from before per-checkpoint indexing must be rebuilt"
    );

    index_store.tables.owner.remove(&owner_key).unwrap();
    index_store.tables.seed_meta(&groups).unwrap();
    assert!(
        !index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap(),
        "a brand-new store on a node with no executed checkpoints needs no rebuild"
    );

    // Data without a watermark is a rebuild or restore that crashed.
    index_store
        .tables
        .owner
        .insert(&owner_key, &owner_info)
        .unwrap();
    assert!(
        index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap(),
        "a store holding data but no watermark must be rebuilt"
    );
    index_store.tables.owner.remove(&owner_key).unwrap();

    mark_checkpoint_executed(&checkpoint_store, 5);
    assert!(
        index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap(),
        "a store without a watermark on a node with executed checkpoints must be rebuilt"
    );

    index_store.tables.watermark.insert(&(), &3).unwrap();
    assert!(
        !index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap(),
        "a watermark behind the executed checkpoint is caught up, not rebuilt"
    );
    assert_eq!(
        index_store
            .tables
            .checkpoints_to_replay(&checkpoint_store)
            .unwrap(),
        Some(4..=5)
    );

    index_store.tables.watermark.insert(&(), &5).unwrap();
    assert!(
        !index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap()
    );
    assert_eq!(
        index_store
            .tables
            .checkpoints_to_replay(&checkpoint_store)
            .unwrap(),
        None
    );

    // A watermark ahead of the executed checkpoint still needs the
    // checkpoint it anchors to.
    checkpoint_store
        .insert_verified_checkpoint(&executed_checkpoint(0, 6))
        .unwrap();
    index_store.tables.watermark.insert(&(), &6).unwrap();
    assert!(
        !index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap(),
        "an index watermark ahead of the executed watermark must not trigger a rebuild"
    );

    assert!(
        index_store
            .tables
            .needs_to_do_initialization(
                &checkpoint_store,
                &BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc])
            )
            .unwrap(),
        "a store built without the Grpc group must rebuild when the group turns on"
    );

    index_store
        .tables
        .meta
        .insert(
            &(),
            &super::MetadataInfo {
                version: super::CURRENT_DB_VERSION + 1,
                groups: groups.clone(),
            },
        )
        .unwrap();
    assert!(
        index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap()
    );
}

/// A store opened with a historic root keeps its history buckets there,
/// outside its own directory, also when the open rebuilds the store.
#[tokio::test]
async fn the_history_lives_under_the_root_the_store_is_opened_with() {
    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let historic_dir = dir.path().join("historic");
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    mark_checkpoint_executed(&checkpoint_store, 5);
    let authority_store = open_authority_store(&dir.path().join("store"));

    let index_store = RpcIndexesStore::new(
        index_dir.clone(),
        Some(&historic_dir),
        &Registry::default(),
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_store,
        &checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    index_store.ensure_history_bucket(3).unwrap();

    assert!(historic_dir.join("epoch_3").join("indexes").exists());
    assert!(!index_dir.join("historic").exists());
}

/// A rebuild deletes the history the wiped store kept outside its own
/// directory as soon as it wipes the store, not once it is done, so a rebuild
/// cut short leaves no stale history behind either.
#[tokio::test]
async fn a_rebuild_deletes_the_wiped_history_before_it_runs() {
    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let historic_dir = dir.path().join("historic");
    let stale = historic_dir
        .join("epoch_1")
        .join(super::schema::HISTORY_BUCKET_DIR);
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("000007.sst"), b"history of the wiped store").unwrap();
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    mark_checkpoint_executed(&checkpoint_store, 5);
    let authority_store = open_authority_store(&dir.path().join("store"));

    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let opened = RpcIndexesStore::new(
        index_dir,
        Some(&historic_dir),
        &Registry::default(),
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_store,
        &checkpoint_store,
        cancelled,
        &Default::default(),
    )
    .await;
    assert!(opened.is_err(), "the rebuild must have been cut short");
    assert!(!stale.exists());
}

#[tokio::test]
async fn a_cancelled_rebuild_fails_the_open() {
    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    mark_checkpoint_executed(&checkpoint_store, 5);
    let authority_store = open_authority_store(&dir.path().join("store"));
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);

    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let opened = RpcIndexesStore::new(
        index_dir.clone(),
        None,
        &Registry::default(),
        groups.clone(),
        Some(128),
        None,
        &authority_store,
        &checkpoint_store,
        cancelled,
        &Default::default(),
    )
    .await;
    let Err(error) = opened else {
        panic!("a cancelled rebuild must not return a usable store");
    };
    assert!(
        error.to_string().contains("cancelled by shutdown"),
        "unexpected error: {error}"
    );
    assert!(
        crate::index_rebuild_cancellation::is_cancelled(&error),
        "the node's exit path must still recognize the rewrapped cancellation"
    );

    let index_store = RpcIndexesStore::new(
        index_dir,
        None,
        &Registry::default(),
        groups.clone(),
        Some(128),
        None,
        &authority_store,
        &checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .expect("the next open must rebuild the store the cancelled one left behind");
    assert_eq!(index_store.tables.watermark.get(&()).unwrap(), Some(5));
    assert!(
        !index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap(),
        "the rebuilt store must open in place"
    );
}

/// An unopenable database is wiped and rebuilt instead of crash-looping
/// the node.
#[tokio::test]
async fn unopenable_database_is_wiped_and_rebuilt() {
    let (authority_state, genesis_tx_digest) = genesis_authority_state().await;
    let checkpoint_store = &authority_state.checkpoint_store;
    let index_dir = iota_common::tempdir();
    std::fs::write(index_dir.path().join("CURRENT"), b"bogus").unwrap();

    let index_store = RpcIndexesStore::new(
        index_dir.path().to_path_buf(),
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    index_store.wait_for_history_backfill_for_testing().await;
    assert_eq!(
        index_store.lookup_digest(&genesis_tx_digest).unwrap(),
        Some(0)
    );
}

/// Pruned epochs must not be recreated by `ensure`, before or after a
/// reopen; the retention floor persists across restarts.
#[tokio::test]
async fn pruned_epochs_are_not_recreated() {
    let tmp_dir = iota_common::tempdir();
    let mut index_store = open_index_store(tmp_dir.path().to_path_buf());
    index_store.epochs_to_retain = Some(1);
    // One historic epoch retained on top of the current one (epoch 2), so
    // three epochs must exist for the oldest, epoch 0, to fall out of it.
    seed_history_buckets(&index_store, 3);
    assert_eq!(prune_at_newest_epoch(&index_store).unwrap(), Some(1));
    assert!(index_store.ensure_history_bucket(0).is_err());
    assert!(index_store.ensure_history_bucket(1).is_ok());

    let index_store = reopen_index_store(index_store, tmp_dir.path().to_path_buf()).await;
    assert!(index_store.ensure_history_bucket(0).is_err());
    assert!(index_store.ensure_history_bucket(1).is_ok());
}

/// Raising `num_epochs_to_retain_for_indexes` across a restart does not
/// move the earliest retained epoch back down.
#[tokio::test]
async fn the_earliest_retained_epoch_never_moves_backwards() {
    let tmp_dir = iota_common::tempdir();
    let mut index_store = open_index_store(tmp_dir.path().to_path_buf());
    index_store.epochs_to_retain = Some(2);
    seed_history_buckets(&index_store, 4);
    assert_eq!(prune_at_newest_epoch(&index_store).unwrap(), Some(1));

    let mut index_store = reopen_index_store(index_store, tmp_dir.path().to_path_buf()).await;
    index_store.epochs_to_retain = Some(52);
    assert_eq!(
        prune_at_newest_epoch(&index_store).unwrap(),
        Some(1),
        "a retention reaching below the dropped epochs must not lower the floor"
    );
    assert!(index_store.ensure_history_bucket(0).is_err());
    assert!(index_store.ensure_history_bucket(1).is_ok());
}

/// With index pruning configured, the backfill stops at the retention
/// horizon even before the first pruning pass has persisted the
/// `earliest_retained_epoch` floor.
#[tokio::test]
async fn backfill_stops_at_the_retention_horizon() {
    let (authority_state, _) = genesis_authority_state().await;
    let checkpoint_store = &authority_state.checkpoint_store;

    let index_dir = iota_common::tempdir();
    let mut index_store = open_index_store(index_dir.path().to_path_buf());
    index_store.epochs_to_retain = Some(6);
    // Genesis' epoch 0 lies below the retention horizon, epoch 1.
    seed_history_buckets(&index_store, 8);
    assert_eq!(index_store.history.earliest_retained(), 0);
    index_store
        .tables
        .history_watermark
        .insert(&(), &1)
        .unwrap();

    index_store
        .backfill_history(&authority_state.database_for_testing(), checkpoint_store)
        .expect("the backfill must stop at the retention horizon, not replay past it");
    assert_eq!(
        index_store.tables.history_watermark.get(&()).unwrap(),
        Some(1),
        "an epoch the next pruning pass would drop must not be replayed"
    );
}

#[tokio::test]
async fn shutdown_stops_the_backfill() {
    let (authority_state, _) = genesis_authority_state().await;
    let checkpoint_store = &authority_state.checkpoint_store;
    let index_dir = iota_common::tempdir();
    let index_store = open_index_store(index_dir.path().to_path_buf());
    index_store
        .tables
        .history_watermark
        .insert(&(), &1)
        .unwrap();

    index_store.shutdown().await;
    index_store
        .backfill_history(&authority_state.database_for_testing(), checkpoint_store)
        .unwrap();
    assert_eq!(
        index_store.tables.history_watermark.get(&()).unwrap(),
        Some(1),
        "a cancelled backfill must not replay"
    );
}

/// A store maintaining only the gRPC group fills the digest table from
/// checkpoint contents alone, and leaves the JSON-RPC-only tables empty.
#[tokio::test]
async fn grpc_only_backfill_fills_digests_from_contents() {
    let (authority_state, genesis_tx_digest) = genesis_authority_state().await;
    let checkpoint_store = &authority_state.checkpoint_store;
    let tmp_dir = iota_common::tempdir();
    let store = RpcIndexesStore::new_without_init(
        tmp_dir.path().to_path_buf(),
        None,
        BTreeSet::from([IndexGroup::Grpc]),
    );
    store.tables.history_watermark.insert(&(), &1).unwrap();

    store
        .backfill_history(&authority_state.database_for_testing(), checkpoint_store)
        .unwrap();

    assert_eq!(store.tables.history_watermark.get(&()).unwrap(), Some(0));
    assert_eq!(
        store.lookup_digest(&genesis_tx_digest).unwrap(),
        Some(0),
        "the digest table must fill without the JSON-RPC group"
    );
    let bucket = store.history.ensure(0).unwrap();
    assert!(
        bucket.tx_order.safe_iter().next().is_none(),
        "the JSON-RPC history tables must stay empty"
    );
}

/// Stages and commits one checkpoint's index update.
fn index_checkpoint_for_testing(store: &RpcIndexesStore, checkpoint: &CheckpointData) {
    store.index_checkpoint(checkpoint).unwrap();
    store
        .commit_update_for_checkpoint(checkpoint.checkpoint_summary.sequence_number)
        .unwrap();
}

/// A `DisplayVersionUpdatedEvent<object_type>` carrying `fields` as its
/// template.
fn display_version_updated_event(object_type: &StructTag, fields: &[(&str, &str)]) -> Event {
    use iota_sdk_move_types::{
        iota_framework::{
            display::VersionUpdated,
            object::ID,
            vec_map::{Entry, VecMap},
        },
        move_stdlib::string::String as MoveString,
    };

    let contents_map = VecMap::new(
        fields
            .iter()
            .map(|(key, value)| {
                Entry::new(
                    MoveString::new(key.as_bytes().to_vec()),
                    MoveString::new(value.as_bytes().to_vec()),
                )
            })
            .collect(),
    );
    let version_updated = VersionUpdated::<()>::new(
        ID::new(TestCheckpointDataBuilder::derive_object_id(0)),
        1,
        contents_map,
    );

    Event {
        package_id: TestCheckpointDataBuilder::derive_object_id(1),
        module: Identifier::new("display").unwrap(),
        sender: TestCheckpointDataBuilder::derive_address(0),
        struct_tag: StructTag::new_display_version_updated(object_type.clone()),
        contents: bcs::to_bytes(&version_updated).unwrap(),
    }
}

#[tokio::test]
async fn display_index_round_trip() {
    let dir = iota_common::tempdir();
    let index_store = open_index_store(dir.path().to_path_buf());

    let object_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    let event = display_version_updated_event(
        &object_type,
        &[("name", "{name}"), ("url", "https://example.com/{id}")],
    );

    let checkpoint = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .create_owned_object(0)
        .with_events(vec![event])
        .finish_transaction()
        .build_checkpoint();
    index_checkpoint_for_testing(&index_store, &checkpoint);

    // The published template is retrievable by the displayed type, in order.
    assert_eq!(
        index_store.get_display_fields(&object_type).unwrap(),
        Some(vec![
            ("name".to_string(), "{name}".to_string()),
            ("url".to_string(), "https://example.com/{id}".to_string()),
        ])
    );

    // A type without a published Display has no row.
    let other: StructTag = "0x2::hero::Sword".parse().unwrap();
    assert_eq!(index_store.get_display_fields(&other).unwrap(), None);
}

#[tokio::test]
async fn display_index_keeps_latest_version() {
    let dir = iota_common::tempdir();
    let index_store = open_index_store(dir.path().to_path_buf());
    let object_type: StructTag = "0x2::hero::Hero".parse().unwrap();

    // Two checkpoints publish the type's Display; the later one supersedes.
    for (seq, fields) in [
        (0u64, &[("name", "v1")][..]),
        (1, &[("name", "v2"), ("extra", "x")][..]),
    ] {
        let event = display_version_updated_event(&object_type, fields);
        let checkpoint = TestCheckpointDataBuilder::new(seq)
            .start_transaction(0)
            .create_owned_object(seq)
            .with_events(vec![event])
            .finish_transaction()
            .build_checkpoint();
        index_checkpoint_for_testing(&index_store, &checkpoint);
    }

    assert_eq!(
        index_store.get_display_fields(&object_type).unwrap(),
        Some(vec![
            ("name".to_string(), "v2".to_string()),
            ("extra".to_string(), "x".to_string()),
        ])
    );
}

#[tokio::test]
async fn display_index_maintained_for_jsonrpc_only_store() {
    let dir = iota_common::tempdir();
    // A store serving only the JSON-RPC group, with no gRPC group.
    let index_store = RpcIndexesStore::new_without_init(
        dir.path().to_path_buf(),
        None,
        BTreeSet::from([IndexGroup::JsonRpc]),
    );

    let object_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    let event = display_version_updated_event(&object_type, &[("name", "{name}")]);
    let checkpoint = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .create_owned_object(0)
        .with_events(vec![event])
        .finish_transaction()
        .build_checkpoint();
    index_checkpoint_for_testing(&index_store, &checkpoint);

    // The display index is shared: a JSON-RPC-only store maintains it and
    // serves the published template, so JSON-RPC need not scan events.
    assert_eq!(
        index_store.get_display_fields(&object_type).unwrap(),
        Some(vec![("name".to_string(), "{name}".to_string())]),
    );
}

#[tokio::test]
async fn get_transaction_by_move_function() {
    let tmp_dir = iota_common::tempdir();
    let index_store = open_index_store(tmp_dir.path().to_path_buf());
    let bucket = index_store.ensure_history_bucket(0).unwrap();
    let mut batch = index_store.tables.meta.batch();
    batch
        .insert_batch_tagged(
            &bucket.txs_by_move_function,
            [
                (
                    (
                        ObjectId::new([1; 32]),
                        "mod".to_string(),
                        "f".to_string(),
                        0,
                    ),
                    TransactionDigest::from([0; 32]),
                ),
                (
                    (
                        ObjectId::new([1; 32]),
                        "mod".to_string(),
                        "Z".repeat(128),
                        0,
                    ),
                    TransactionDigest::from([1; 32]),
                ),
                (
                    (
                        ObjectId::new([1; 32]),
                        "mod".to_string(),
                        "f".repeat(128),
                        0,
                    ),
                    TransactionDigest::from([2; 32]),
                ),
                (
                    (
                        ObjectId::new([1; 32]),
                        "mod".to_string(),
                        "z".repeat(128),
                        0,
                    ),
                    TransactionDigest::from([3; 32]),
                ),
            ],
        )
        .unwrap();
    batch.write().unwrap();

    let mut v = index_store
        .get_transactions_by_move_function(
            ObjectId::new([1; 32]),
            Some("mod".to_string()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    let v_rev = index_store
        .get_transactions_by_move_function(
            ObjectId::new([1; 32]),
            Some("mod".to_string()),
            None,
            None,
            None,
            true,
        )
        .unwrap();
    assert_eq!(
        v.len(),
        4,
        "an unset function must span the whole identifier range"
    );
    v.reverse();
    assert_eq!(v, v_rev);
}

/// Transactions chain across epoch buckets in global sequence order, and a
/// cursor into a pruned epoch is refused rather than restarting the scan.
#[tokio::test]
async fn history_epoch_buckets_chain_and_prune() {
    let tmp_dir = iota_common::tempdir();
    let index_store = open_index_store(tmp_dir.path().to_path_buf());

    let mut builder = TestCheckpointDataBuilder::new(0)
        .with_epoch(0)
        .start_transaction(0)
        .finish_transaction();
    let checkpoint_epoch_0 = builder.build_checkpoint();
    let tx_0 = *checkpoint_epoch_0.transactions[0]
        .effects
        .transaction_digest();
    index_checkpoint_for_testing(&index_store, &checkpoint_epoch_0);

    let mut builder = builder
        .with_epoch(1)
        .start_transaction(1)
        .finish_transaction();
    let checkpoint_epoch_1 = builder.build_checkpoint();
    let tx_1 = *checkpoint_epoch_1.transactions[0]
        .effects
        .transaction_digest();
    index_checkpoint_for_testing(&index_store, &checkpoint_epoch_1);

    assert_eq!(
        index_store
            .get_transactions(None, None, None, false)
            .unwrap(),
        vec![tx_0, tx_1]
    );
    assert_eq!(
        index_store
            .get_transactions(None, None, None, true)
            .unwrap(),
        vec![tx_1, tx_0]
    );
    // An exclusive cursor crosses the bucket boundary.
    assert_eq!(
        index_store
            .get_transactions(None, Some(tx_1), None, true)
            .unwrap(),
        vec![tx_0]
    );
    assert_eq!(
        index_store
            .get_transactions(None, Some(tx_0), None, false)
            .unwrap(),
        vec![tx_1]
    );
    // A limit landing exactly on the bucket boundary stops there.
    assert_eq!(
        index_store
            .get_transactions(None, None, Some(1), false)
            .unwrap(),
        vec![tx_0]
    );
    assert_eq!(
        index_store
            .get_transactions(None, None, Some(1), true)
            .unwrap(),
        vec![tx_1]
    );

    // Reopening rediscovers the buckets from the column-family names.
    let mut index_store = reopen_index_store(index_store, tmp_dir.path().to_path_buf()).await;
    assert_eq!(
        index_store
            .get_transactions(None, None, None, false)
            .unwrap(),
        vec![tx_0, tx_1]
    );

    index_store.epochs_to_retain = Some(0);
    assert_eq!(prune_at_newest_epoch(&index_store).unwrap(), Some(1));
    assert_eq!(index_store.lookup_digest(&tx_0).unwrap(), None);
    assert_eq!(
        index_store
            .get_transactions(None, None, None, false)
            .unwrap(),
        vec![tx_1]
    );
    assert_eq!(prune_at_newest_epoch(&index_store).unwrap(), Some(1));

    assert!(matches!(
        index_store.get_transactions(None, Some(tx_0), None, false),
        Err(IotaError::TransactionNotFound { .. })
    ));
}

/// Events with equal timestamps chain across epoch buckets in global
/// sequence order.
#[tokio::test]
async fn events_chain_across_epoch_buckets() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let event = || Event {
        package_id: ObjectId::ZERO,
        module: Identifier::from_static("test"),
        sender: TestCheckpointDataBuilder::derive_address(0),
        struct_tag: StructTag::new_gas(),
        contents: vec![],
    };

    let mut builder = TestCheckpointDataBuilder::new(0)
        .with_epoch(0)
        .start_transaction(0)
        .with_events(vec![event()])
        .finish_transaction();
    let checkpoint_epoch_0 = builder.build_checkpoint();
    index_checkpoint_for_testing(&index_store, &checkpoint_epoch_0);

    let mut builder = builder
        .with_epoch(1)
        .start_transaction(1)
        .with_events(vec![event()])
        .finish_transaction();
    let checkpoint_epoch_1 = builder.build_checkpoint();
    index_checkpoint_for_testing(&index_store, &checkpoint_epoch_1);

    let forward = index_store
        .event_iterator(0, u64::MAX, None, 10, false)
        .unwrap();
    assert_eq!(forward.len(), 2);
    let descending = index_store
        .event_iterator(0, u64::MAX, None, 10, true)
        .unwrap();
    assert_eq!(
        descending,
        forward.iter().rev().cloned().collect::<Vec<_>>(),
        "descending must mirror the forward chain across the buckets"
    );
}

/// Paging a time range with a cursor moves on through events of later
/// timestamps instead of returning the same page again.
#[tokio::test]
async fn time_range_pages_continue_from_the_cursor() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let event = || Event {
        package_id: ObjectId::ZERO,
        module: Identifier::from_static("test"),
        sender: TestCheckpointDataBuilder::derive_address(0),
        struct_tag: StructTag::new_gas(),
        contents: vec![],
    };
    let mut builder = TestCheckpointDataBuilder::new(0);
    let mut digests = vec![];
    for (i, timestamp) in [100, 200, 300].into_iter().enumerate() {
        builder = builder
            .start_transaction(i as u8)
            .with_events(vec![event()])
            .finish_transaction();
        let mut checkpoint = builder.build_checkpoint();
        checkpoint
            .checkpoint_summary
            .data_mut_for_testing()
            .timestamp_ms = timestamp;
        digests.push(*checkpoint.transactions[0].effects.transaction_digest());
        index_checkpoint_for_testing(&index_store, &checkpoint);
    }

    // As `queryEvents` pages: a page after a cursor starts with the cursor's
    // own row, which the caller drops.
    let page_through = |descending: bool| {
        let mut seen = vec![];
        let mut cursor = None;
        loop {
            let mut page = index_store
                .event_iterator(
                    50,
                    1_000,
                    cursor,
                    if cursor.is_some() { 2 } else { 1 },
                    descending,
                )
                .unwrap();
            if cursor.is_some() {
                page.remove(0);
            }
            let Some((_, tx_digest, event_seq, _)) = page.pop() else {
                return seen;
            };
            assert!(seen.len() < 3, "the pages must not repeat: {seen:?}");
            seen.push(tx_digest);
            let tx_seq = index_store.lookup_digest(&tx_digest).unwrap().unwrap();
            cursor = Some((tx_seq, event_seq));
        }
    };

    assert_eq!(page_through(false), digests);
    assert_eq!(
        page_through(true),
        digests.iter().rev().copied().collect::<Vec<_>>()
    );
}

/// A time range that ends before it starts holds no events, also when a page
/// continues from a cursor the node holds.
#[tokio::test]
async fn an_inverted_time_range_with_a_cursor_is_empty() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let mut checkpoint = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .with_events(vec![Event {
            package_id: ObjectId::ZERO,
            module: Identifier::from_static("test"),
            sender: TestCheckpointDataBuilder::derive_address(0),
            struct_tag: StructTag::new_gas(),
            contents: vec![],
        }])
        .finish_transaction()
        .build_checkpoint();
    checkpoint
        .checkpoint_summary
        .data_mut_for_testing()
        .timestamp_ms = 100;
    let tx_digest = *checkpoint.transactions[0].effects.transaction_digest();
    index_checkpoint_for_testing(&index_store, &checkpoint);
    let tx_seq = index_store.lookup_digest(&tx_digest).unwrap().unwrap();

    for descending in [false, true] {
        let page = index_store
            .event_iterator(200, 50, Some((tx_seq, 0)), 10, descending)
            .unwrap();
        assert!(page.is_empty());
    }
}

/// A cursor naming an event its transaction does not have holds no
/// timestamp, and continues no page: scanning from the range's edge instead
/// would repeat the events of earlier pages.
#[tokio::test]
async fn a_cursor_naming_no_event_continues_no_time_range_page() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let checkpoint = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .with_events(vec![Event {
            package_id: ObjectId::ZERO,
            module: Identifier::from_static("test"),
            sender: TestCheckpointDataBuilder::derive_address(0),
            struct_tag: StructTag::new_gas(),
            contents: vec![],
        }])
        .finish_transaction()
        .build_checkpoint();
    let tx_digest = *checkpoint.transactions[0].effects.transaction_digest();
    index_checkpoint_for_testing(&index_store, &checkpoint);
    let tx_seq = index_store.lookup_digest(&tx_digest).unwrap().unwrap();

    assert!(index_store.event_timestamp((tx_seq, 0)).unwrap().is_some());
    assert_eq!(index_store.event_timestamp((tx_seq, 99)).unwrap(), None);
    for descending in [false, true] {
        let page = index_store
            .event_iterator(0, u64::MAX, Some((tx_seq, 99)), 10, descending)
            .unwrap();
        assert!(page.is_empty(), "{page:?}");
    }
}

/// Writes a `Coin<IOTA>` of `balance` for `owner` directly into the owner
/// index, and returns the row's key.
fn insert_gas_coin(index_store: &RpcIndexesStore, owner: Address, balance: u64) -> OwnerIndexKey {
    let object = Object::new_move(
        MoveStruct::new_coin(
            TypeTag::from(StructTag::new_gas()),
            Version::MIN_VALID_INCL,
            ObjectId::random(),
            balance,
        ),
        Owner::Address(owner),
        TransactionDigest::GENESIS_MARKER,
    );
    let (key, info) = OwnerIndexKey::for_object(owner, &object).unwrap();
    index_store.tables.owner.insert(&key, &info).unwrap();
    key
}

/// The balance caches agree with the owner index, invalidated by hand where
/// a commit would merge a delta.
#[tokio::test]
async fn index_cache() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let address = Address::random();

    let keys: Vec<_> = (0..10)
        .map(|_| insert_gas_coin(&index_store, address, 100))
        .collect();

    let balance_from_db = index_store
        .get_balance_from_db(address, &TypeTag::from(StructTag::new_gas()))
        .unwrap();
    let balance = index_store
        .get_balance(address, TypeTag::from(StructTag::new_gas()))
        .unwrap();
    assert_eq!(balance, balance_from_db);
    assert_eq!(balance.balance, 1000);
    assert_eq!(balance.num_coins, 10);

    let all_balance = index_store.get_all_balance(address).unwrap();
    let balance = all_balance
        .get(&TypeTag::from(StructTag::new_gas()))
        .unwrap();
    assert_eq!(*balance, balance_from_db);
    assert_eq!(balance.balance, 1000);
    assert_eq!(balance.num_coins, 10);

    for key in &keys[0..3] {
        index_store.tables.owner.remove(key).unwrap();
    }
    index_store
        .caches
        .per_coin_type_balance
        .invalidate(&(address, TypeTag::from(StructTag::new_gas())));
    index_store.caches.all_balances.invalidate(&address);

    let balance_from_db = index_store
        .get_balance_from_db(address, &TypeTag::from(StructTag::new_gas()))
        .unwrap();
    let balance = index_store
        .get_balance(address, TypeTag::from(StructTag::new_gas()))
        .unwrap();
    assert_eq!(balance, balance_from_db);
    assert_eq!(balance.balance, 700);
    assert_eq!(balance.num_coins, 7);

    // Invalidate per coin type balance cache and read from all balance cache to
    // ensure the balance matches
    index_store
        .caches
        .per_coin_type_balance
        .invalidate(&(address, TypeTag::from(StructTag::new_gas())));
    let all_balance = index_store.get_all_balance(address).unwrap();
    assert_eq!(
        all_balance
            .get(&TypeTag::from(StructTag::new_gas()))
            .unwrap()
            .balance,
        700
    );
    assert_eq!(
        all_balance
            .get(&TypeTag::from(StructTag::new_gas()))
            .unwrap()
            .num_coins,
        7
    );
    let balance = index_store
        .get_balance(address, TypeTag::from(StructTag::new_gas()))
        .unwrap();
    assert_eq!(balance, balance_from_db);
    assert_eq!(balance.balance, 700);
    assert_eq!(balance.num_coins, 7);
}

/// A cache-miss repopulation racing a commit does not get the checkpoint's
/// delta applied on top of a value that already includes it.
#[tokio::test]
async fn balance_cache_repopulation_cannot_race_a_commit() {
    let index_store = std::sync::Arc::new(open_index_store(
        iota_common::tempdir().path().to_path_buf(),
    ));
    let address = TestCheckpointDataBuilder::derive_address(1);

    let mut builder = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .create_coin_object(0, 1, 100, TypeTag::from(StructTag::new_gas()))
        .finish_transaction();
    let checkpoint = builder.build_checkpoint();
    index_checkpoint_for_testing(&index_store, &checkpoint);

    let mut builder = builder
        .start_transaction(0)
        .create_coin_object(1, 1, 100, TypeTag::from(StructTag::new_gas()))
        .finish_transaction();
    let checkpoint = builder.build_checkpoint();
    index_store.index_checkpoint(&checkpoint).unwrap();

    // Replay the commit by hand, pausing between the batch write and the
    // cache merge.
    let reader = {
        let (staged_seq, update) = index_store.pending_updates.lock().pop_first().unwrap();
        assert_eq!(staged_seq, 1);
        let cache_updates = index_store.balance_cache_updates(update.coin_changes);
        update.batch.write().unwrap();
        index_store.record_balance_commit(&cache_updates);

        let reader = std::thread::spawn({
            let index_store = index_store.clone();
            move || {
                index_store
                    .get_balance(address, TypeTag::from(StructTag::new_gas()))
                    .unwrap()
            }
        });
        // Only makes the race likely: a slow reader passes without
        // exercising it.
        std::thread::sleep(std::time::Duration::from_millis(50));

        index_store.merge_balance_cache_updates(cache_updates);
        reader
        // The owner locks in `cache_updates` release here.
    };

    assert_eq!(reader.join().unwrap().balance, 200);
    let cached = index_store
        .get_balance(address, TypeTag::from(StructTag::new_gas()))
        .unwrap();
    assert_eq!(cached.balance, 200);
    assert_eq!(cached.num_coins, 2);
}

/// A balance read that a commit of the owner's balances overtakes answers,
/// but leaves the caches alone: the next read gets the committed balance. The
/// read scans without the owner's lock, which the commit holds.
#[tokio::test]
async fn a_balance_read_across_a_commit_is_not_cached() {
    let index_store = std::sync::Arc::new(open_index_store(
        iota_common::tempdir().path().to_path_buf(),
    ));
    let address = Address::random();
    let gas = || TypeTag::from(StructTag::new_gas());
    insert_gas_coin(&index_store, address, 100);

    let (reader, all_reader) = {
        // Held by the "commit" below, as the checkpoint executor's commit
        // holds it across its write.
        let _lock = index_store.caches.locks.acquire_lock(address);
        let reader = std::thread::spawn({
            let index_store = index_store.clone();
            move || index_store.get_balance(address, gas()).unwrap()
        });
        let all_reader = std::thread::spawn({
            let index_store = index_store.clone();
            move || index_store.get_all_balance(address).unwrap()
        });
        // Only makes it likely that the readers scan before the commit: a slow
        // reader scans after it and caches the committed balance.
        std::thread::sleep(std::time::Duration::from_millis(50));
        insert_gas_coin(&index_store, address, 50);
        index_store.caches.record_commit(std::iter::once(address));
        (reader, all_reader)
    };
    assert!([100, 150].contains(&reader.join().unwrap().balance));
    assert!([100, 150].contains(&all_reader.join().unwrap()[&gas()].balance));

    assert_eq!(
        index_store.get_balance(address, gas()).unwrap().balance,
        150
    );
    assert_eq!(
        index_store.get_all_balance(address).unwrap()[&gas()].balance,
        150
    );
}

/// The caching layout resolver resolves each struct tag once.
#[test]
fn caching_layout_resolver_memoizes_by_tag() {
    use iota_types::layout_resolver::LayoutResolver;
    use move_core_types::annotated_value::{MoveDatatypeLayout, MoveStructLayout};

    struct Counting {
        calls: u32,
    }
    impl LayoutResolver for Counting {
        fn get_annotated_layout(
            &mut self,
            _struct_tag: &StructTag,
        ) -> Result<MoveDatatypeLayout, IotaError> {
            self.calls += 1;
            Ok(MoveDatatypeLayout::Struct(Box::new(MoveStructLayout {
                type_: "0x2::coin::Coin".parse().unwrap(),
                fields: vec![],
            })))
        }
    }

    let mut inner = Counting { calls: 0 };
    let mut caching = CachingLayoutResolver::new(&mut inner);
    let coin: StructTag = "0x2::coin::Coin<0x2::iota::IOTA>".parse().unwrap();
    let cap: StructTag = "0x2::coin::TreasuryCap<0x2::iota::IOTA>".parse().unwrap();
    caching.get_annotated_layout(&coin).unwrap();
    caching.get_annotated_layout(&coin).unwrap();
    caching.get_annotated_layout(&cap).unwrap();
    drop(caching);
    assert_eq!(inner.calls, 2, "one resolution per distinct tag");
}

/// Four dynamic field ids of `parent`, in the order the index stores them.
fn seed_dynamic_fields(index_store: &RpcIndexesStore, parent: ObjectId) -> Vec<ObjectId> {
    let mut field_ids: Vec<ObjectId> = (0..4).map(|_| ObjectId::random()).collect();
    field_ids.sort();
    let table = &index_store.tables.dynamic_field;
    let mut batch = table.batch();
    batch
        .insert_batch(
            table,
            field_ids
                .iter()
                .map(|id| (DynamicFieldKey::new(parent, *id), ())),
        )
        .unwrap();
    batch.write().unwrap();
    field_ids
}

fn dynamic_field_page(
    index_store: &RpcIndexesStore,
    parent: ObjectId,
    cursor: Option<ObjectId>,
) -> Vec<ObjectId> {
    index_store
        .get_dynamic_field_ids_iterator(parent, cursor)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// A page starts after the cursor's id, even when its row is gone.
#[tokio::test]
async fn dynamic_field_page_excludes_only_the_cursor() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let parent = ObjectId::random();
    let field_ids = seed_dynamic_fields(&index_store, parent);

    assert_eq!(dynamic_field_page(&index_store, parent, None), field_ids);
    assert_eq!(
        dynamic_field_page(&index_store, parent, Some(field_ids[0])),
        &field_ids[1..]
    );

    let table = &index_store.tables.dynamic_field;
    let mut batch = table.batch();
    batch
        .delete_batch(table, [DynamicFieldKey::new(parent, field_ids[0])])
        .unwrap();
    batch.write().unwrap();

    assert_eq!(
        dynamic_field_page(&index_store, parent, Some(field_ids[0])),
        &field_ids[1..],
        "the field after the cursor must not be lost with the cursor's row"
    );
}

/// Four coins of two coin types for `owner`, inserted into both the owner
/// index and `object_store`.
fn seed_owner_objects_of_two_types(
    index_store: &RpcIndexesStore,
    object_store: &mut BTreeMap<ObjectId, Object>,
    owner: Address,
) {
    let coins = [
        (TypeTag::from(StructTag::new_gas()), 300u64),
        (TypeTag::from(StructTag::new_gas()), 100u64),
        (TypeTag::U64, 500u64),
        (TypeTag::U64, 50u64),
    ];
    for (coin_type, balance) in coins {
        let object = Object::new_move(
            MoveStruct::new_coin(
                coin_type,
                Version::MIN_VALID_INCL,
                ObjectId::random(),
                balance,
            ),
            Owner::Address(owner),
            TransactionDigest::GENESIS_MARKER,
        );
        let (key, info) = OwnerIndexKey::for_object(owner, &object).unwrap();
        index_store.tables.owner.insert(&key, &info).unwrap();
        object_store.insert(object.id(), object);
    }
}

/// [`RpcIndexesStore::get_owner_objects`] without a bound on the rows read,
/// for the tests about which objects a page holds and in what order.
trait OwnerObjectsForTesting {
    fn owner_objects(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        limit: usize,
        filter: Option<IotaObjectDataFilter>,
        object_store: &dyn ObjectStore,
    ) -> IotaResult<Vec<(ObjectInfo, OwnedObjectCursor)>>;
}

impl OwnerObjectsForTesting for RpcIndexesStore {
    fn owner_objects(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        limit: usize,
        filter: Option<IotaObjectDataFilter>,
        object_store: &dyn ObjectStore,
    ) -> IotaResult<Vec<(ObjectInfo, OwnedObjectCursor)>> {
        self.get_owner_objects(owner, cursor, None, limit, filter, usize::MAX, object_store)
            .map(|page| {
                page.objects
                    .into_iter()
                    .map(|(object, cursor)| {
                        (ObjectInfo::new(&object.object_ref(), &object), cursor)
                    })
                    .collect()
            })
    }
}

/// Seeds ten objects of one type owned by `owner`, and returns their ids in
/// the owner index's order.
fn seed_ten_owner_objects(
    index_store: &RpcIndexesStore,
    object_store: &mut BTreeMap<ObjectId, Object>,
    owner: Address,
) -> Vec<ObjectId> {
    for _ in 0..10 {
        let object =
            typed_object_for_testing("0x42::thing::Thing".parse().unwrap(), Owner::Address(owner));
        let (key, info) = OwnerIndexKey::for_object(owner, &object).unwrap();
        index_store.tables.owner.insert(&key, &info).unwrap();
        object_store.insert(object.id(), object);
    }
    index_store
        .owner_objects(owner, None, 100, None, &*object_store)
        .unwrap()
        .into_iter()
        .map(|(info, _)| info.object_id)
        .collect()
}

/// A page holds the objects the filter keeps until it is full, and a full
/// page does not read further to find out whether more objects match, so the
/// last page can be empty.
#[tokio::test]
async fn owner_page_fills_from_the_objects_the_filter_keeps() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    let all = seed_ten_owner_objects(&index_store, &mut object_store, owner);
    let odd: Vec<ObjectId> = all.iter().skip(1).step_by(2).copied().collect();
    let page = |cursor: Option<&OwnedObjectCursor>, limit, filter: Option<IotaObjectDataFilter>| {
        let page = index_store
            .get_owner_objects(owner, cursor, None, limit, filter, 100, &object_store)
            .unwrap();
        let ids: Vec<ObjectId> = page.objects.iter().map(|(object, _)| object.id()).collect();
        (ids, page.next_cursor)
    };
    let odd_filter = || Some(IotaObjectDataFilter::ObjectIds(odd.clone()));

    let (ids, next) = page(None, 2, odd_filter());
    assert_eq!(ids, odd[..2]);
    assert_eq!(next.map(|cursor| cursor.object_id), Some(odd[1]));

    let (ids, next) = page(None, 5, odd_filter());
    assert_eq!(ids, odd);
    assert_eq!(next, None);

    let (ids, next) = page(None, 10, None);
    assert_eq!(ids, all);
    assert_eq!(next, None);

    let first = || Some(IotaObjectDataFilter::ObjectId(all[0]));
    let (ids, next) = page(None, 1, first());
    assert_eq!(ids, all[..1]);
    let next = next.expect("objects are left after a full page");
    assert_eq!(next.object_id, all[0]);
    let (ids, next) = page(Some(&next), 1, first());
    assert!(ids.is_empty());
    assert_eq!(next, None);
}

/// A page stops after reading `max_read` rows, matching or not, and then
/// continues from the last row read, which need not be on the page.
#[tokio::test]
async fn owner_page_stops_after_reading_the_limit() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    let all = seed_ten_owner_objects(&index_store, &mut object_store, owner);
    let page = |filter: IotaObjectDataFilter, max_read| {
        let page = index_store
            .get_owner_objects(owner, None, None, 5, Some(filter), max_read, &object_store)
            .unwrap();
        let ids: Vec<ObjectId> = page.objects.iter().map(|(object, _)| object.id()).collect();
        (ids, page.next_cursor.map(|cursor| cursor.object_id))
    };
    let never = || IotaObjectDataFilter::ObjectIds(vec![]);

    assert_eq!(page(never(), 4), (vec![], Some(all[3])));
    assert_eq!(
        page(IotaObjectDataFilter::ObjectId(all[0]), 4),
        (all[..1].to_vec(), Some(all[3]))
    );
    assert_eq!(
        page(never(), 10),
        (vec![], None),
        "reading exactly the remaining rows ends the listing"
    );
}

/// A row whose object has moved on since the version it was written for is
/// left out of the listing rather than reported under its old owner.
#[tokio::test]
async fn owner_objects_omit_a_row_whose_object_moved_on() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);

    let page = |store: &BTreeMap<ObjectId, Object>| -> Vec<ObjectId> {
        index_store
            .owner_objects(owner, None, 10, None, store)
            .unwrap()
            .into_iter()
            .map(|(info, _)| info.object_id)
            .collect()
    };
    let listing = page(&object_store);
    assert_eq!(listing.len(), 4);

    let moved_on = listing[0];
    object_store.insert(
        moved_on,
        Object::new_move(
            MoveStruct::new_coin(
                TypeTag::from(StructTag::new_gas()),
                Version::from_u64(99),
                moved_on,
                7,
            ),
            Owner::Address(Address::random()),
            TransactionDigest::GENESIS_MARKER,
        ),
    );

    let after = page(&object_store);
    assert!(
        !after.contains(&moved_on),
        "a row whose object moved on must not be reported under this owner",
    );
    assert_eq!(after.len(), 3, "every other row still resolves");
}

/// Pages follow the owner index's key order and each continues exactly
/// where the previous one stopped.
#[tokio::test]
async fn owner_pages_follow_the_unified_key_order() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);

    let full = index_store
        .owner_objects(owner, None, 4, None, &object_store)
        .unwrap();
    assert_eq!(full.len(), 4, "all four seeded objects must resolve");

    let page_1 = index_store
        .owner_objects(owner, None, 2, None, &object_store)
        .unwrap();
    let cursor = page_1.last().unwrap().1;
    let page_2 = index_store
        .owner_objects(owner, Some(&cursor), 2, None, &object_store)
        .unwrap();

    assert_eq!(page_1.len(), 2);
    assert_eq!(page_2.len(), 2);
    assert_eq!(
        [page_1, page_2]
            .concat()
            .iter()
            .map(|(o, _)| o.object_id)
            .collect::<Vec<_>>(),
        full.iter().map(|(o, _)| o.object_id).collect::<Vec<_>>(),
        "two pages of 2 must partition the full scan in the same order"
    );

    assert_eq!(
        index_store
            .owner_objects(owner, None, 0, None, &object_store)
            .unwrap(),
        vec![],
        "a zero limit must return no rows, not the first matching one"
    );
}

/// A filter that pins the object type narrows the index scan, yet returns
/// the same rows as filtering the unfiltered scan in memory, also when paged
/// one row at a time.
#[tokio::test]
async fn filtered_owner_pages_match_the_unfiltered_scan() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);
    for _ in 0..3 {
        let object =
            typed_object_for_testing("0x42::thing::Thing".parse().unwrap(), Owner::Address(owner));
        let (key, info) = OwnerIndexKey::for_object(owner, &object).unwrap();
        index_store.tables.owner.insert(&key, &info).unwrap();
        object_store.insert(object.id(), object);
    }

    let unfiltered = index_store
        .owner_objects(owner, None, 100, None, &object_store)
        .unwrap();
    assert_eq!(unfiltered.len(), 7, "all seeded objects must resolve");

    let coin_of_iota: StructTag = "0x2::coin::Coin<0x2::iota::IOTA>".parse().unwrap();
    let filters = [
        IotaObjectDataFilter::StructType(coin_of_iota.clone()),
        // No type parameters: every coin type.
        IotaObjectDataFilter::StructType("0x2::coin::Coin".parse().unwrap()),
        IotaObjectDataFilter::StructType("0x42::thing::Thing".parse().unwrap()),
        // Narrowed through the `MatchAll`, and still checked per row.
        IotaObjectDataFilter::MatchAll(vec![
            IotaObjectDataFilter::StructType(coin_of_iota.clone()),
            IotaObjectDataFilter::AddressOwner(owner),
        ]),
        // Pins no type: the full scan, filtered per row.
        IotaObjectDataFilter::AddressOwner(owner),
        IotaObjectDataFilter::MoveModule {
            package: ObjectId::from(coin_of_iota.address()),
            module: coin_of_iota.module().to_owned(),
        },
    ];
    for filter in filters {
        let expected = unfiltered
            .iter()
            .filter(|(object_info, _)| filter.matches(object_info))
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            !expected.is_empty(),
            "the filter {filter:?} must match some of the seeded objects"
        );
        assert_eq!(
            index_store
                .owner_objects(owner, None, 100, Some(filter.clone()), &object_store)
                .unwrap(),
            expected,
            "the filter {filter:?} must page like the in-memory filter"
        );

        let mut paged = Vec::new();
        let mut cursor = None;
        loop {
            let page = index_store
                .owner_objects(
                    owner,
                    cursor.as_ref(),
                    1,
                    Some(filter.clone()),
                    &object_store,
                )
                .unwrap();
            let Some(last) = page.last() else { break };
            cursor = Some(last.1);
            paged.extend(page);
        }
        assert_eq!(
            paged, expected,
            "paging the filter {filter:?} one row at a time must yield the same rows"
        );
    }
}

/// A page resumes after a cursor whose object has since been spent, since
/// the cursor carries the position of its row.
#[tokio::test]
async fn owner_cursor_of_a_deleted_object_still_resumes() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);

    let full = index_store
        .owner_objects(owner, None, 4, None, &object_store)
        .unwrap();
    let page_1 = index_store
        .owner_objects(owner, None, 2, None, &object_store)
        .unwrap();
    let cursor = page_1.last().unwrap().1;

    object_store.remove(&cursor.object_id);

    let page_2 = index_store
        .owner_objects(owner, Some(&cursor), 2, None, &object_store)
        .unwrap();
    assert_eq!(
        page_2.iter().map(|(o, _)| o.object_id).collect::<Vec<_>>(),
        full[2..]
            .iter()
            .map(|(o, _)| o.object_id)
            .collect::<Vec<_>>(),
        "the page after a spent cursor must be the rest of the scan"
    );
}

/// Coin pages follow the owner index's balance-descending order, both for
/// one coin type and across all of them, and each continues exactly where
/// the previous one stopped.
#[tokio::test]
async fn owned_coins_pages_follow_the_unified_key_order() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);

    let one_type = index_store
        .get_owned_coins(
            owner,
            None,
            None,
            Some(TypeTag::from(StructTag::new_gas())),
            10,
            100,
            &object_store,
        )
        .unwrap()
        .coins;
    assert_eq!(
        one_type
            .iter()
            .map(|(_, _, coin, _)| coin.balance)
            .collect::<Vec<_>>(),
        vec![300, 100],
        "narrowing to one coin type must exclude the other and stay balance-descending"
    );
    // The JSON-RPC `coinType` field carries the coin's `T`, not `Coin<T>`.
    assert!(
        one_type
            .iter()
            .all(|(coin_type, _, _, _)| *coin_type == TypeTag::from(StructTag::new_gas())),
        "the coin type must be the inner T, found {:?}",
        one_type.iter().map(|(t, _, _, _)| t).collect::<Vec<_>>()
    );
    let all_balance_types: BTreeSet<TypeTag> = index_store
        .get_all_balance(owner)
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let page_types: BTreeSet<TypeTag> = index_store
        .get_owned_coins(owner, None, None, None, 4, 100, &object_store)
        .unwrap()
        .coins
        .into_iter()
        .map(|(coin_type, _, _, _)| coin_type)
        .collect();
    assert_eq!(
        page_types, all_balance_types,
        "the coin page and the balance map must report the same coin types"
    );

    let full = index_store
        .get_owned_coins(owner, None, None, None, 4, 100, &object_store)
        .unwrap()
        .coins;
    assert_eq!(full.len(), 4, "all four seeded coins must resolve");

    let page_1 = index_store
        .get_owned_coins(owner, None, None, None, 2, 100, &object_store)
        .unwrap()
        .coins;
    let cursor = page_1.last().unwrap().3;
    let page_2 = index_store
        .get_owned_coins(owner, Some(&cursor), None, None, 2, 100, &object_store)
        .unwrap()
        .coins;

    assert_eq!(page_1.len(), 2);
    assert_eq!(page_2.len(), 2);
    assert_eq!(
        [page_1, page_2]
            .concat()
            .iter()
            .map(|(_, id, _, _)| *id)
            .collect::<Vec<_>>(),
        full.iter().map(|(_, id, _, _)| *id).collect::<Vec<_>>(),
        "two pages of 2 must partition the full scan in the same order"
    );

    assert_eq!(
        index_store
            .get_owned_coins(owner, None, None, None, 0, 100, &object_store)
            .unwrap()
            .coins,
        vec![],
        "a zero limit must return no rows, not the first matching one"
    );
}

/// A coin page stops after `max_read` rows even when none of them names a
/// coin it can read, and the next page continues after the last row read.
#[tokio::test]
async fn owned_coins_pages_read_a_bounded_number_of_rows() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);
    // None of the four coin rows names an object the page can read.
    let no_objects = BTreeMap::<ObjectId, Object>::new();

    let first = index_store
        .get_owned_coins(owner, None, None, None, 10, 3, &no_objects)
        .unwrap();
    assert!(first.coins.is_empty());
    let cursor = first
        .next_cursor
        .expect("a page that stops at the read limit continues");

    let last = index_store
        .get_owned_coins(owner, Some(&cursor), None, None, 10, 3, &no_objects)
        .unwrap();
    assert!(last.coins.is_empty());
    assert_eq!(last.next_cursor, None, "only one coin row was left to read");
}

/// The later pages of an owner query and of a coin query read the index as
/// of the checkpoint their first page read, and a last page names no
/// snapshot.
#[tokio::test]
async fn owner_and_coin_pages_read_from_the_snapshot_of_their_first_page() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);
    index_store.tables.watermark.insert(&(), &1).unwrap();

    let objects = index_store
        .get_owner_objects(owner, None, None, 2, None, 100, &object_store)
        .unwrap();
    assert_eq!(objects.snapshot.map(|s| s.checkpoint), Some(1));
    let coins = index_store
        .get_owned_coins(owner, None, None, None, 2, 100, &object_store)
        .unwrap();
    assert_eq!(coins.snapshot, objects.snapshot);

    let rows: Vec<_> = index_store
        .tables
        .owner
        .safe_iter()
        .map(|row| row.unwrap().0)
        .collect();
    let mut batch = index_store.tables.owner.batch();
    batch.delete_batch(&index_store.tables.owner, rows).unwrap();
    batch
        .insert_batch(&index_store.tables.watermark, [((), 2)])
        .unwrap();
    batch.write().unwrap();

    let objects = index_store
        .get_owner_objects(
            owner,
            objects.next_cursor.as_ref(),
            objects.snapshot,
            2,
            None,
            100,
            &object_store,
        )
        .unwrap();
    assert_eq!(objects.objects.len(), 2, "the rows the first page saw");
    assert_eq!(objects.next_cursor, None);
    assert_eq!(objects.snapshot, None, "the last page names no snapshot");
    let coins = index_store
        .get_owned_coins(
            owner,
            Some(&coins.coins.last().unwrap().3),
            coins.snapshot,
            None,
            2,
            100,
            &object_store,
        )
        .unwrap();
    assert_eq!(coins.coins.len(), 2, "the rows the first page saw");

    assert!(
        index_store
            .get_owner_objects(owner, None, None, 2, None, 100, &object_store)
            .unwrap()
            .objects
            .is_empty(),
        "a new query reads the latest checkpoint"
    );
}

/// The coin rows gas selection reads hold only the requested coin type, in
/// the coin pages' order, each with the balance of its row, and a page after
/// a cursor does not return the cursor's row again.
#[tokio::test]
async fn owned_coin_rows_hold_one_coin_type_with_balances() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);
    let gas = TypeTag::from(StructTag::new_gas());

    let rows = index_store
        .owned_coin_rows(owner, None, gas.clone(), 10)
        .unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.inverted_balance.map(|inverted| !inverted))
            .collect::<Vec<_>>(),
        vec![Some(300), Some(100)],
        "only the IOTA coins, largest first, each with its row's balance"
    );
    let coins = index_store
        .get_owned_coins(owner, None, None, Some(gas.clone()), 10, 100, &object_store)
        .unwrap()
        .coins;
    assert_eq!(
        rows.iter().map(|row| row.object_id).collect::<Vec<_>>(),
        coins.iter().map(|(_, id, _, _)| *id).collect::<Vec<_>>(),
        "the rows must follow the coin pages' order"
    );

    let first = index_store
        .owned_coin_rows(owner, None, gas.clone(), 1)
        .unwrap();
    let rest = index_store
        .owned_coin_rows(owner, first.last(), gas.clone(), 10)
        .unwrap();
    assert_eq!([first, rest].concat(), rows);

    assert!(
        index_store
            .owned_coin_rows(owner, None, gas, 0)
            .unwrap()
            .is_empty()
    );
}

/// `get_balance` excludes other coin types and `get_all_balance` groups by
/// coin type.
#[tokio::test]
async fn balance_reads_narrow_and_group_by_coin_type() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);

    let gas_balance = index_store
        .get_balance(owner, TypeTag::from(StructTag::new_gas()))
        .unwrap();
    assert_eq!(
        gas_balance.balance, 400,
        "must sum only the Coin<IOTA> rows, not the Coin<u64> ones"
    );
    assert_eq!(gas_balance.num_coins, 2);

    let u64_balance = index_store.get_balance(owner, TypeTag::U64).unwrap();
    assert_eq!(u64_balance.balance, 550);
    assert_eq!(u64_balance.num_coins, 2);

    let all_balances = index_store.get_all_balance(owner).unwrap();
    assert_eq!(all_balances.len(), 2, "one entry per coin type");
    assert_eq!(
        all_balances
            .get(&TypeTag::from(StructTag::new_gas()))
            .unwrap()
            .balance,
        400
    );
    assert_eq!(
        all_balances
            .get(&TypeTag::from(StructTag::new_gas()))
            .unwrap()
            .num_coins,
        2
    );
    assert_eq!(all_balances.get(&TypeTag::U64).unwrap().balance, 550);
    assert_eq!(all_balances.get(&TypeTag::U64).unwrap().num_coins, 2);
}

// ---------------------------------------------------------------------------
// gRPC read surface
// ---------------------------------------------------------------------------

/// `lookup_digest` probes every retained epoch's bucket, newest first.
#[tokio::test]
async fn lookup_digest_probes_across_epoch_buckets() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let (old_digest, new_digest) = (TransactionDigest::random(), TransactionDigest::random());

    let old_bucket = index_store.ensure_history_bucket(0).unwrap();
    let mut batch = index_store.tables.meta.batch();
    batch
        .insert_batch_tagged(&old_bucket.txs_seq, [(old_digest, 0)])
        .unwrap();
    batch.write().unwrap();

    let new_bucket = index_store.ensure_history_bucket(1).unwrap();
    let mut batch = index_store.tables.meta.batch();
    batch
        .insert_batch_tagged(&new_bucket.txs_seq, [(new_digest, 1)])
        .unwrap();
    batch.write().unwrap();

    assert_eq!(index_store.lookup_digest(&old_digest).unwrap(), Some(0));
    assert_eq!(index_store.lookup_digest(&new_digest).unwrap(), Some(1));
    assert!(
        index_store
            .lookup_digest(&TransactionDigest::random())
            .unwrap()
            .is_none()
    );
}

/// Buckets and their digest rows survive a reopen.
#[tokio::test]
async fn digest_buckets_survive_a_reopen() {
    let tmp_dir = iota_common::tempdir();
    let index_store = open_index_store(tmp_dir.path().to_path_buf());
    let digest = TransactionDigest::random();
    let bucket = index_store.ensure_history_bucket(3).unwrap();
    let mut batch = index_store.tables.meta.batch();
    batch
        .insert_batch_tagged(&bucket.txs_seq, [(digest, 2)])
        .unwrap();
    batch.write().unwrap();
    drop(bucket); // release the database handle before closing it below

    let index_store = reopen_index_store(index_store, tmp_dir.path().to_path_buf()).await;
    assert_eq!(index_store.history.newest_epoch(), Some(3));
    assert_eq!(index_store.lookup_digest(&digest).unwrap(), Some(2));
}

/// Pruning with no historic epochs retained drops whole epoch buckets below
/// the current one, digests included, and the floor survives a reopen.
#[tokio::test]
async fn digest_pruning_drops_expired_epoch_buckets() {
    let tmp_dir = iota_common::tempdir();
    let mut index_store = open_index_store(tmp_dir.path().to_path_buf());
    index_store.epochs_to_retain = Some(0);
    let old_digest = TransactionDigest::random();
    let old_bucket = index_store.ensure_history_bucket(0).unwrap();
    let mut batch = index_store.tables.meta.batch();
    batch
        .insert_batch_tagged(&old_bucket.txs_seq, [(old_digest, 0)])
        .unwrap();
    batch.write().unwrap();
    let new_bucket = index_store.ensure_history_bucket(1).unwrap();
    let mut batch = index_store.tables.meta.batch();
    batch
        .insert_batch_tagged(&new_bucket.txs_seq, [(TransactionDigest::random(), 1)])
        .unwrap();
    batch.write().unwrap();
    drop(old_bucket); // release the database handles before closing it below
    drop(new_bucket);

    assert_eq!(prune_at_newest_epoch(&index_store).unwrap(), Some(1));
    assert_eq!(index_store.lookup_digest(&old_digest).unwrap(), None);
    assert!(
        index_store.ensure_history_bucket(0).is_err(),
        "a pruned epoch must not be recreated"
    );

    let index_store = reopen_index_store(index_store, tmp_dir.path().to_path_buf()).await;
    assert!(
        index_store.ensure_history_bucket(0).is_err(),
        "the retention floor must survive a reopen"
    );
}

/// Every gRPC read fails when the store does not serve the gRPC group.
#[tokio::test]
async fn grpc_reads_fail_when_the_group_is_disabled() {
    use iota_node_storage::GrpcIndexes;

    let index_store = RpcIndexesStore::new_without_init(
        iota_common::tempdir().path().to_path_buf(),
        None,
        BTreeSet::from([IndexGroup::JsonRpc]),
    );

    assert!(
        index_store
            .dynamic_field_iter(ObjectId::random(), None)
            .is_err()
    );
    assert!(index_store.get_coin_info(&StructTag::new_gas()).is_err());
    assert!(
        index_store
            .package_versions_iter(ObjectId::random(), None)
            .is_err()
    );
    assert!(
        index_store
            .account_owned_objects_info_iter(Address::random(), None, None)
            .is_err()
    );
}

/// Regulated coin metadata round-trips through both the inherent and the
/// `GrpcIndexes` `get_coin_info`.
#[tokio::test]
async fn get_coin_info_reads_regulated_metadata() {
    use iota_node_storage::GrpcIndexes;

    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let coin_type = StructTag::new_gas();
    let info = CoinIndexInfo {
        coin_metadata_object_id: Some(ObjectId::random()),
        treasury_object_id: Some(ObjectId::random()),
        regulated_coin_metadata_object_id: Some(ObjectId::random()),
        coin_manager_object_id: Some(ObjectId::random()),
    };
    index_store
        .tables
        .coin
        .insert(
            &CoinIndexKey {
                coin_type: coin_type.clone(),
            },
            &info,
        )
        .unwrap();

    assert_eq!(
        index_store.get_coin_info(&coin_type).unwrap(),
        Some(info.clone())
    );
    assert_eq!(
        GrpcIndexes::get_coin_info(&index_store, &coin_type).unwrap(),
        Some(info.into())
    );
    assert_eq!(
        index_store
            .get_coin_info(&StructTag::new_coin(TypeTag::from(StructTag::new_gas())))
            .unwrap(),
        None,
        "a coin type with no regulated metadata must miss"
    );
}

/// Package versions round-trip through `package_versions_iter`, and the
/// cursor bound is exclusive.
#[tokio::test]
async fn package_versions_iter_pages_from_the_cursor() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let original_package_id = ObjectId::random();
    let storage_ids: Vec<_> = (0..3).map(|_| ObjectId::random()).collect();
    let table = &index_store.tables.package_version;
    let mut batch = table.batch();
    batch
        .insert_batch(
            table,
            storage_ids.iter().enumerate().map(|(version, storage_id)| {
                (
                    PackageVersionKey {
                        original_package_id,
                        version: version as u64,
                    },
                    PackageVersionInfo {
                        storage_id: *storage_id,
                    },
                )
            }),
        )
        .unwrap();
    batch.write().unwrap();

    let all: Vec<_> = index_store
        .package_versions_iter(original_package_id, None)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(all.len(), 3, "all three seeded versions must resolve");

    let from_cursor: Vec<_> = index_store
        .package_versions_iter(original_package_id, Some(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        from_cursor.len(),
        1,
        "the cursor bound is exclusive: only the version after it resolves",
    );
}

/// `dynamic_field_iter` returns the full key, unlike the JSON-RPC surface's
/// `get_dynamic_field_ids_iterator`, which returns only the field id.
#[tokio::test]
async fn dynamic_field_iter_returns_the_full_key() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let parent = ObjectId::random();
    let field_ids = seed_dynamic_fields(&index_store, parent);

    let keys: Vec<_> = index_store
        .dynamic_field_iter(parent, None)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        keys,
        field_ids
            .iter()
            .map(|id| DynamicFieldKey::new(parent, *id))
            .collect::<Vec<_>>()
    );

    let from_cursor: Vec<_> = index_store
        .dynamic_field_iter(parent, Some(field_ids[1]))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        from_cursor,
        field_ids[2..]
            .iter()
            .map(|id| DynamicFieldKey::new(parent, *id))
            .collect::<Vec<_>>(),
        "the cursor bound is exclusive"
    );
}

/// The gRPC owned-objects iterator narrows by type and pages with an
/// `OwnedObjectCursor`, which carries no owner of its own.
#[tokio::test]
async fn account_owned_objects_info_iter_narrows_and_pages() {
    use iota_node_storage::GrpcIndexes;

    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let coins = [
        (TypeTag::from(StructTag::new_gas()), 300u64),
        (TypeTag::from(StructTag::new_gas()), 100u64),
        (TypeTag::U64, 500u64),
    ];
    let mut gas_ids = BTreeSet::new();
    for (coin_type, balance) in coins {
        let object = Object::new_move(
            MoveStruct::new_coin(
                coin_type.clone(),
                Version::MIN_VALID_INCL,
                ObjectId::random(),
                balance,
            ),
            Owner::Address(owner),
            TransactionDigest::GENESIS_MARKER,
        );
        let (key, info) = OwnerIndexKey::for_object(owner, &object).unwrap();
        index_store.tables.owner.insert(&key, &info).unwrap();
        if coin_type == TypeTag::from(StructTag::new_gas()) {
            gas_ids.insert(object.id());
        }
    }

    let gas_coin_type = StructTag::new_coin(TypeTag::from(StructTag::new_gas()));
    let narrowed: BTreeSet<_> = index_store
        .account_owned_objects_info_iter(owner, None, Some(gas_coin_type))
        .unwrap()
        .map(|item| item.unwrap().0.object_id)
        .collect();
    assert_eq!(
        narrowed, gas_ids,
        "narrowing to one coin type must exclude the other"
    );

    let full: Vec<_> = index_store
        .account_owned_objects_info_iter(owner, None, None)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(full.len(), 3, "all three seeded objects must resolve");

    let cursor = full[1].1;
    let from_cursor: Vec<_> = index_store
        .account_owned_objects_info_iter(owner, Some(&cursor), None)
        .unwrap()
        .map(|item| item.unwrap().0.object_id)
        .collect();
    assert_eq!(
        from_cursor,
        full[2..]
            .iter()
            .map(|(info, _)| info.object_id)
            .collect::<Vec<_>>(),
        "the cursor bound is exclusive"
    );
}

/// A page of the gRPC owned-objects iterator does not return the cursor's
/// object again when its balance changed and moved its row to a later key.
#[tokio::test]
async fn account_owned_objects_info_iter_skips_the_cursor_object_after_it_moved() {
    use iota_node_storage::GrpcIndexes;

    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let gas_coin = |id, balance| {
        Object::new_move(
            MoveStruct::new_coin(
                TypeTag::from(StructTag::new_gas()),
                Version::MIN_VALID_INCL,
                id,
                balance,
            ),
            Owner::Address(owner),
            TransactionDigest::GENESIS_MARKER,
        )
    };
    let moved_id = ObjectId::random();
    let mut ids = Vec::new();
    for (id, balance) in [
        (moved_id, 300u64),
        (ObjectId::random(), 100),
        (ObjectId::random(), 50),
    ] {
        let (key, info) = OwnerIndexKey::for_object(owner, &gas_coin(id, balance)).unwrap();
        index_store.tables.owner.insert(&key, &info).unwrap();
        ids.push(id);
    }

    let first = index_store
        .account_owned_objects_info_iter(owner, None, None)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(first.0.object_id, moved_id);
    let cursor = first.1;

    let (old_key, _) = OwnerIndexKey::for_object(owner, &gas_coin(moved_id, 300)).unwrap();
    index_store.tables.owner.remove(&old_key).unwrap();
    let (new_key, new_info) = OwnerIndexKey::for_object(owner, &gas_coin(moved_id, 10)).unwrap();
    index_store
        .tables
        .owner
        .insert(&new_key, &new_info)
        .unwrap();

    let from_cursor: Vec<_> = index_store
        .account_owned_objects_info_iter(owner, Some(&cursor), None)
        .unwrap()
        .map(|item| item.unwrap().0.object_id)
        .collect();
    assert_eq!(
        from_cursor,
        ids[1..].to_vec(),
        "the cursor's object was returned on the previous page and must not be returned again"
    );
}

/// A checkpoint indexed twice gets no new sequence numbers, no duplicate rows
/// and no double-counted balances.
#[tokio::test]
async fn index_checkpoint_skips_already_indexed() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let address = TestCheckpointDataBuilder::derive_address(1);

    let mut builder = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .create_coin_object(0, 1, 100, TypeTag::from(StructTag::new_gas()))
        .finish_transaction();
    let checkpoint = builder.build_checkpoint();
    let digest = *checkpoint.transactions[0].effects.transaction_digest();

    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(index_store.lookup_digest(&digest).unwrap(), Some(0));
    assert_eq!(index_store.tables.watermark.get(&()).unwrap(), Some(0));

    index_checkpoint_for_testing(&index_store, &checkpoint);

    assert_eq!(index_store.lookup_digest(&digest).unwrap(), Some(0));
    assert_eq!(
        index_store
            .get_transactions(None, None, None, false)
            .unwrap(),
        vec![digest]
    );
    let balance = index_store
        .get_balance(address, TypeTag::from(StructTag::new_gas()))
        .unwrap();
    assert_eq!(balance.balance, 100);
    assert_eq!(balance.num_coins, 1);
}

/// The balance caches follow the coin changes of every committed checkpoint
/// and stay equal to the owner index's own sums.
#[tokio::test]
async fn balance_caches_follow_the_checkpoint_coin_changes() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let alice = TestCheckpointDataBuilder::derive_address(1);
    let bob = TestCheckpointDataBuilder::derive_address(2);
    let carol = TestCheckpointDataBuilder::derive_address(3);
    let cached_and_stored = |owner| {
        let cached = index_store
            .get_balance(owner, TypeTag::from(StructTag::new_gas()))
            .unwrap();
        let stored = index_store
            .get_balance_from_db(owner, &TypeTag::from(StructTag::new_gas()))
            .unwrap();
        assert_eq!(cached, stored, "the cache must match the owner index");
        cached
    };

    let mut builder = TestCheckpointDataBuilder::new(0).start_transaction(0);
    for object_idx in 0..10 {
        builder =
            builder.create_coin_object(object_idx, 1, 100, TypeTag::from(StructTag::new_gas()));
    }
    let mut builder = builder.finish_transaction();
    let checkpoint = builder.build_checkpoint();
    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(cached_and_stored(alice).balance, 1000);
    assert_eq!(cached_and_stored(alice).num_coins, 10);

    // Every transaction is sent by address 0, so that the gas coin the
    // builder mutates belongs to no owner under test.
    let mut builder = builder.start_transaction(0);
    for object_idx in 0..3 {
        builder = builder.delete_object(object_idx);
    }
    let mut builder = builder.finish_transaction();
    let checkpoint = builder.build_checkpoint();
    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(cached_and_stored(alice).balance, 700);
    assert_eq!(cached_and_stored(alice).num_coins, 7);

    let mut builder = builder
        .start_transaction(0)
        .transfer_object(3, 2)
        .transfer_coin_balance(4, 10, 2, 40)
        .finish_transaction();
    let checkpoint = builder.build_checkpoint();
    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(cached_and_stored(alice).balance, 560);
    assert_eq!(cached_and_stored(alice).num_coins, 6);
    assert_eq!(cached_and_stored(bob).balance, 140);
    assert_eq!(cached_and_stored(bob).num_coins, 2);

    // Within one checkpoint a coin passes from bob to carol and on to alice.
    let mut builder = builder
        .start_transaction(0)
        .transfer_object(3, 3)
        .finish_transaction()
        .start_transaction(0)
        .transfer_object(3, 1)
        .finish_transaction();
    let checkpoint = builder.build_checkpoint();
    assert_eq!(
        checkpoint.transactions.len(),
        2,
        "both hops must land in the same checkpoint"
    );
    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(cached_and_stored(alice).balance, 660);
    assert_eq!(cached_and_stored(alice).num_coins, 7);
    assert_eq!(cached_and_stored(bob).balance, 40);
    assert_eq!(cached_and_stored(bob).num_coins, 1);
    assert_eq!(cached_and_stored(carol).balance, 0);
    assert_eq!(cached_and_stored(carol).num_coins, 0);
}

/// A store built by a formal-snapshot restore is opened in place, with
/// nothing for the history backfill to replay.
#[tokio::test]
async fn restore_built_store_is_adopted_on_open() {
    let dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    let restore_checkpoint = executed_checkpoint(0, 5);
    checkpoint_store
        .insert_verified_checkpoint(&restore_checkpoint)
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&restore_checkpoint)
        .unwrap();
    checkpoint_store
        .update_highest_pruned_checkpoint(&restore_checkpoint)
        .unwrap();

    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let parent = ObjectId::random();
    let field_id = ObjectId::random();
    let field_object = dynamic_field_object(parent, field_id);

    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    let restorer =
        RpcIndexesRestorer::open(index_dir.clone(), groups.clone(), NonZeroUsize::MIN).unwrap();
    let mut partition = restorer.partition_indexer();
    partition.index_object(&gas_object).unwrap();
    partition.index_object(&field_object).unwrap();
    partition.finish().unwrap();
    restorer
        .finalize(5, &InMemoryStorage::default())
        .await
        .unwrap();
    RpcIndexesRestorer::verify_restored(&index_dir, None, 5, 2)
        .await
        .unwrap();

    // A row no rebuild would write, to tell the restored store from a
    // rebuilt one.
    let sentinel = DynamicFieldKey::new(ObjectId::random(), ObjectId::random());
    {
        let built = open_index_store(index_dir.clone());
        assert!(
            !built
                .tables
                .needs_to_do_initialization(&checkpoint_store, &groups)
                .unwrap(),
            "a restore-built store must need no rebuild"
        );
        built.tables.dynamic_field.insert(&sentinel, &()).unwrap();
        close_index_store(built).await;
    }

    let authority_store = open_authority_store(&dir.path().join("store"));
    let index_store = RpcIndexesStore::new(
        index_dir,
        None,
        &Registry::default(),
        groups,
        Some(128),
        None,
        &authority_store,
        &checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    index_store.wait_for_history_backfill_for_testing().await;

    assert!(
        index_store
            .dynamic_field_exists(sentinel.parent, sentinel.field_id)
            .unwrap(),
        "the restored database must be opened in place, not rebuilt"
    );

    let object_store = BTreeMap::from([(gas_object.id(), gas_object.clone())]);
    let owned = index_store
        .owner_objects(owner, None, 10, None, &object_store)
        .unwrap();
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].0.object_id, gas_object.id());
    let balance = index_store
        .get_balance(owner, TypeTag::from(StructTag::new_gas()))
        .unwrap();
    assert_eq!(balance.num_coins, 1);
    assert_eq!(balance.balance, 100);

    let field_ids: Vec<_> = index_store
        .get_dynamic_field_ids_iterator(parent, None)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(field_ids, vec![field_id]);

    assert_eq!(index_store.tables.watermark.get(&()).unwrap(), Some(5));
    assert_eq!(
        index_store.tables.history_watermark.get(&()).unwrap(),
        Some(6)
    );
}

/// Verification rejects a restored store that holds no objects or is
/// watermarked below the restore checkpoint.
#[tokio::test]
async fn verify_restored_rejects_an_unusable_store() {
    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let groups = BTreeSet::from([IndexGroup::Grpc]);

    let restorer =
        RpcIndexesRestorer::open(index_dir.clone(), groups.clone(), NonZeroUsize::MIN).unwrap();
    restorer
        .finalize(5, &InMemoryStorage::default())
        .await
        .unwrap();
    let error = RpcIndexesRestorer::verify_restored(&index_dir, None, 5, 1)
        .await
        .expect_err("an empty restore must not pass verification");
    assert!(
        error.to_string().contains("empty owner index"),
        "unexpected error: {error}"
    );

    let error = RpcIndexesRestorer::verify_restored(&index_dir, None, 6, 0)
        .await
        .expect_err("a watermark below the restore checkpoint must not pass verification");
    assert!(
        error.to_string().contains("watermarked at"),
        "unexpected error: {error}"
    );
}

/// A database written by another schema version is wiped and rebuilt on
/// open, and none of its rows survive.
#[tokio::test]
async fn stale_database_is_wiped_and_rebuilt_on_open() {
    let (authority_state, genesis_tx_digest) = genesis_authority_state().await;
    let checkpoint_store = &authority_state.checkpoint_store;
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    let index_dir = iota_common::tempdir();
    let authority_store = authority_state.database_for_testing();

    let index_store = RpcIndexesStore::new(
        index_dir.path().to_path_buf(),
        None,
        &Registry::default(),
        groups.clone(),
        Some(128),
        None,
        &authority_store,
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    index_store.wait_for_history_backfill_for_testing().await;
    let indexed_objects = index_store.tables.owner.safe_iter().count();
    assert!(indexed_objects > 0, "the scan must fill the owner index");

    let poison_field = DynamicFieldKey::new(ObjectId::random(), ObjectId::random());
    index_store
        .tables
        .dynamic_field
        .insert(&poison_field, &())
        .unwrap();
    index_store
        .tables
        .meta
        .insert(
            &(),
            &super::schema::MetadataInfo {
                version: super::CURRENT_DB_VERSION + 1,
                groups: groups.clone(),
            },
        )
        .unwrap();
    close_index_store(index_store).await;

    let index_store = RpcIndexesStore::new(
        index_dir.path().to_path_buf(),
        None,
        &Registry::default(),
        groups.clone(),
        Some(128),
        None,
        &authority_store,
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    index_store.wait_for_history_backfill_for_testing().await;

    assert!(
        !index_store
            .dynamic_field_exists(poison_field.parent, poison_field.field_id)
            .unwrap(),
        "stale rows must not survive the rebuild"
    );
    assert_eq!(
        index_store.tables.owner.safe_iter().count(),
        indexed_objects,
        "the rebuild must fill the owner index again"
    );
    assert_eq!(
        index_store.lookup_digest(&genesis_tx_digest).unwrap(),
        Some(0)
    );
    assert_eq!(
        index_store
            .tables
            .meta
            .get(&())
            .unwrap()
            .map(|meta| meta.version),
        Some(super::CURRENT_DB_VERSION)
    );
    assert_eq!(index_store.tables.watermark.get(&()).unwrap(), Some(0));
    assert_eq!(
        index_store.tables.history_watermark.get(&()).unwrap(),
        Some(0)
    );
}

/// A restore from an object stream builds the same live-state rows as a
/// rebuild from the local store, including coin metadata whose objects land
/// in different partitions.
#[tokio::test]
async fn restore_builds_the_same_live_state_as_the_rebuild() {
    let dir = iota_common::tempdir();
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let parent = ObjectId::random();
    let field_id = ObjectId::random();
    let field_object = dynamic_field_object(parent, field_id);
    // A coin type no genesis object contributes to.
    let coin_type: StructTag = "0x42::test_coin::TEST_COIN".parse().unwrap();
    let coin_metadata = typed_object_for_testing(
        format!("0x2::coin::CoinMetadata<{coin_type}>")
            .parse()
            .unwrap(),
        Owner::Immutable,
    );
    let treasury_cap = typed_object_for_testing(
        format!("0x2::coin::TreasuryCap<{coin_type}>")
            .parse()
            .unwrap(),
        Owner::Address(owner),
    );
    let package_object = package_object_for_testing();
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    let display = display_object(&displayed_type, &[("name", "{name}")], 1);
    let objects = [
        gas_object.clone(),
        field_object.clone(),
        coin_metadata.clone(),
        treasury_cap.clone(),
        package_object.clone(),
        display.clone(),
    ];
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);

    let restored_dir = dir.path().join("restored");
    let restorer =
        RpcIndexesRestorer::open(restored_dir.clone(), groups.clone(), NonZeroUsize::MIN).unwrap();
    for object in &objects {
        let mut partition = restorer.partition_indexer();
        partition.index_object(object).unwrap();
        partition.finish().unwrap();
    }
    restorer
        .finalize(0, &InMemoryStorage::new(objects.to_vec()))
        .await
        .unwrap();
    let restored = open_index_store(restored_dir);

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let rebuilt = RpcIndexesStore::new(
        dir.path().join("rebuilt"),
        None,
        &Registry::default(),
        groups,
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    rebuilt.wait_for_history_backfill_for_testing().await;

    for store in [&restored, &*rebuilt] {
        let (owner_key, owner_info) = OwnerIndexKey::for_object(owner, &gas_object).unwrap();
        assert_eq!(
            store.tables.owner.get(&owner_key).unwrap(),
            Some(owner_info),
            "the address-owned coin must be owner-indexed with its balance"
        );
        assert!(
            store
                .dynamic_field_exists(parent, field_id)
                .expect("the dynamic field must be indexed by key")
        );
        assert_eq!(
            store.get_coin_info(&coin_type).unwrap(),
            Some(CoinIndexInfo {
                coin_metadata_object_id: Some(coin_metadata.id()),
                treasury_object_id: Some(treasury_cap.id()),
                regulated_coin_metadata_object_id: None,
                coin_manager_object_id: None,
            }),
            "the coin metadata of the partitions must be merged into one row"
        );
        let versions: Vec<_> = store
            .package_versions_iter(package_object.id(), None)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            versions,
            vec![(
                PackageVersionKey {
                    original_package_id: package_object.id(),
                    version: package_object.version().as_u64(),
                },
                PackageVersionInfo {
                    storage_id: package_object.id(),
                },
            )],
            "the package version must be indexed"
        );
        assert_eq!(
            store.get_display_fields(&displayed_type).unwrap(),
            Some(vec![("name".to_string(), "{name}".to_string())]),
            "the live Display<T> object must seed the display index"
        );
    }
}

/// The restore/rebuild live-object scan seeds the shared display table for a
/// JSON-RPC-only store, not just a gRPC one.
#[tokio::test]
async fn restore_seeds_display_for_a_jsonrpc_only_store() {
    let dir = iota_common::tempdir();
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    let display = display_object(&displayed_type, &[("name", "{name}")], 1);
    let objects = [gas_object, display];
    // A store serving only the JSON-RPC group, with no gRPC group.
    let groups = BTreeSet::from([IndexGroup::JsonRpc]);

    let restored_dir = dir.path().join("restored");
    let restorer =
        RpcIndexesRestorer::open(restored_dir.clone(), groups.clone(), NonZeroUsize::MIN).unwrap();
    for object in &objects {
        let mut partition = restorer.partition_indexer();
        partition.index_object(object).unwrap();
        partition.finish().unwrap();
    }
    restorer
        .finalize(0, &InMemoryStorage::new(objects.to_vec()))
        .await
        .unwrap();
    let restored = RpcIndexesStore::new_without_init(restored_dir, None, groups);

    assert_eq!(
        restored.get_display_fields(&displayed_type).unwrap(),
        Some(vec![("name".to_string(), "{name}".to_string())]),
        "the restore live-object scan must seed the shared display index for a \
         JSON-RPC-only store"
    );
}

/// A gRPC store that predates the display and `account_key` tables seeds them
/// once from the live `Display<T>` objects and key fields, without a full
/// re-index, and records that it has.
#[tokio::test]
async fn backfill_from_live_set_seeds_an_existing_store() {
    use rand::SeedableRng;

    let dir = iota_common::tempdir();
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    let display = display_object(&displayed_type, &[("name", "{name}")], 1);
    let key = ed25519_move_public_key(&mut rand::rngs::StdRng::seed_from_u64(6));
    let (account, field, row) = live_smart_account_with_key(&key);
    let account_id = account.id();
    let other_account = typed_object_for_testing(
        "0x42::custom::Account".parse().unwrap(),
        Owner::Address(owner),
    );
    let other_account_field = account_key_field_object(
        other_account.id(),
        ObjectId::random(),
        Version::MIN_VALID_INCL,
        &key,
    );
    let objects = [
        gas_object,
        display,
        account,
        field,
        other_account,
        other_account_field,
    ];

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let store = RpcIndexesStore::new(
        dir.path().join("index"),
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    store.wait_for_history_backfill_for_testing().await;

    // Put the store back to how one built before the tables looked: the tables
    // empty and unmarked, but everything else already indexed.
    let display_key = super::schema::DisplayIndexKey {
        object_type: displayed_type.clone(),
    };
    store.tables.display.remove(&display_key).unwrap();
    store.tables.display_backfilled.remove(&()).unwrap();
    store.tables.account_key.remove(&row).unwrap();
    store.tables.account_key_backfilled.remove(&()).unwrap();
    assert_eq!(store.get_display_fields(&displayed_type).unwrap(), None);
    assert_eq!(accounts_of_key(&store, &key, None), vec![]);

    store
        .backfill_from_live_set(
            &authority_state.database_for_testing(),
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert_eq!(
        store.get_display_fields(&displayed_type).unwrap(),
        Some(vec![("name".to_string(), "{name}".to_string())]),
        "the backfill must seed the display index from the live set"
    );
    assert_eq!(accounts_of_key(&store, &key, None), vec![account_id]);
    assert_eq!(
        store.tables.display_backfilled.get(&()).unwrap(),
        Some(0),
        "the backfill must mark the store as seeded, so it does not run again"
    );
    assert_eq!(
        store.tables.account_key_backfilled.get(&()).unwrap(),
        Some(0),
        "the backfill must mark the store as seeded, so it does not run again"
    );
}

/// A store that already holds the template the event path published must keep
/// it through a re-seed: the live `Display<T>` object's current fields can
/// differ from the published template (an `edit` without `update_version`), and
/// the scan advances a row only to a newer version, so at an equal version it
/// keeps the published template.
#[tokio::test]
async fn display_backfill_keeps_a_current_event_row() {
    let dir = iota_common::tempdir();
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    // The live object carries fields that were edited but never published.
    let display = display_object(&displayed_type, &[("name", "{staged}")], 1);
    let display_id = display.id();
    let objects = [gas_object, display];

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let store = RpcIndexesStore::new(
        dir.path().join("index"),
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    store.wait_for_history_backfill_for_testing().await;

    // Stand in for the published template the event path wrote, then force a
    // re-seed by clearing the marker while keeping the row.
    let display_key = super::schema::DisplayIndexKey {
        object_type: displayed_type.clone(),
    };
    store
        .tables
        .display
        .insert(
            &display_key,
            &super::schema::DisplayIndexInfo {
                object_id: display_id,
                version: 1,
                fields: vec![("name".to_string(), "{published}".to_string())],
            },
        )
        .unwrap();
    store.tables.display_backfilled.remove(&()).unwrap();

    store
        .backfill_from_live_set(
            &authority_state.database_for_testing(),
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert_eq!(
        store.get_display_fields(&displayed_type).unwrap(),
        Some(vec![("name".to_string(), "{published}".to_string())]),
        "the re-seed must keep the published template, not the live object's \
         unpublished fields"
    );
}

/// The event path keeps the latest-published template for a type, which can be
/// a different `Display<T>` object than the highest-versioned one in the live
/// set. A re-seed must not replace that row with another object's template,
/// even when the other object has a higher version.
#[tokio::test]
async fn display_backfill_keeps_a_row_from_a_different_object() {
    let dir = iota_common::tempdir();
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    // A live object at a higher version than the stored row, but a different
    // Display object than the one the event path recorded.
    let display = display_object(&displayed_type, &[("name", "{live}")], 5);
    let objects = [gas_object, display];

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let store = RpcIndexesStore::new(
        dir.path().join("index"),
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    store.wait_for_history_backfill_for_testing().await;

    // The event path's row, for another object and at a lower version.
    let display_key = super::schema::DisplayIndexKey {
        object_type: displayed_type.clone(),
    };
    store
        .tables
        .display
        .insert(
            &display_key,
            &super::schema::DisplayIndexInfo {
                object_id: ObjectId::ZERO,
                version: 1,
                fields: vec![("name".to_string(), "{published}".to_string())],
            },
        )
        .unwrap();
    store.tables.display_backfilled.remove(&()).unwrap();

    store
        .backfill_from_live_set(
            &authority_state.database_for_testing(),
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert_eq!(
        store.get_display_fields(&displayed_type).unwrap(),
        Some(vec![("name".to_string(), "{published}".to_string())]),
        "the re-seed must keep the event path's row, not a higher-versioned \
         different object's template"
    );
}

/// When a store stopped maintaining the display table (for example a binary
/// built before it did) and so never indexed the events past a `Display<T>`
/// object's stored version, a re-seed advances that same object's row to the
/// live object's current version.
#[tokio::test]
async fn display_backfill_advances_the_same_object_to_a_newer_version() {
    let dir = iota_common::tempdir();
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    let display = display_object(&displayed_type, &[("name", "{v5}")], 5);
    let display_id = display.id();
    let objects = [gas_object, display];

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let store = RpcIndexesStore::new(
        dir.path().join("index"),
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    store.wait_for_history_backfill_for_testing().await;

    // The same object's row at an older version, as if the events that
    // advanced it were never indexed by this store.
    let display_key = super::schema::DisplayIndexKey {
        object_type: displayed_type.clone(),
    };
    store
        .tables
        .display
        .insert(
            &display_key,
            &super::schema::DisplayIndexInfo {
                object_id: display_id,
                version: 1,
                fields: vec![("name".to_string(), "{v1}".to_string())],
            },
        )
        .unwrap();
    store.tables.display_backfilled.remove(&()).unwrap();

    store
        .backfill_from_live_set(
            &authority_state.database_for_testing(),
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert_eq!(
        store.get_display_fields(&displayed_type).unwrap(),
        Some(vec![("name".to_string(), "{v5}".to_string())]),
        "the re-seed must advance the same object's row to the live version"
    );
}

/// A type can have several live `Display<T>` objects. A re-seed must advance the
/// row of the object the stored row names, even when another object of the type
/// is at a higher version: that other object is not the one the row tracks, so
/// its version must not keep the stored object's advance from applying.
#[tokio::test]
async fn test_display_backfill_advances_the_stored_object_past_a_higher_other_object() {
    let dir = iota_common::tempdir();
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    // The object the stored row tracks, now at a newer version...
    let stored_object = display_object(&displayed_type, &[("name", "{stored-v3}")], 3);
    let stored_object_id = stored_object.id();
    // ...and another object of the same type at a higher version still.
    let other_object = display_object(&displayed_type, &[("name", "{other-v7}")], 7);
    let objects = [gas_object, stored_object, other_object];

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let store = RpcIndexesStore::new(
        dir.path().join("index"),
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
    )
    .await
    .unwrap();
    store.wait_for_history_backfill_for_testing().await;

    // The stored object's row at an older version, as if the events that
    // advanced it were never indexed by this store.
    let display_key = super::schema::DisplayIndexKey {
        object_type: displayed_type.clone(),
    };
    store
        .tables
        .display
        .insert(
            &display_key,
            &super::schema::DisplayIndexInfo {
                object_id: stored_object_id,
                version: 1,
                fields: vec![("name".to_string(), "{stored-v1}".to_string())],
            },
        )
        .unwrap();
    store.tables.display_backfilled.remove(&()).unwrap();

    store
        .backfill_from_live_set(
            &authority_state.database_for_testing(),
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert_eq!(
        store.get_display_fields(&displayed_type).unwrap(),
        Some(vec![("name".to_string(), "{stored-v3}".to_string())]),
        "the re-seed must advance the stored object's row even though another \
         object of the type is at a higher version"
    );
}

/// The event path records `DisplayVersionUpdated` events in order, so within a
/// checkpoint the later event wins at an equal version, whatever `Display<T>`
/// object it came from. The object id must not tie-break the event path.
#[test]
fn merge_display_keeps_the_last_event_at_an_equal_version() {
    let key = super::schema::DisplayIndexKey {
        object_type: "0x2::hero::Hero".parse().unwrap(),
    };
    let mut index = std::collections::HashMap::new();
    super::schema::merge_display_into(
        &mut index,
        key.clone(),
        super::schema::DisplayIndexInfo {
            object_id: ObjectId::MAX,
            version: 1,
            fields: vec![("name".to_string(), "{first}".to_string())],
        },
    );
    super::schema::merge_display_into(
        &mut index,
        key.clone(),
        super::schema::DisplayIndexInfo {
            object_id: ObjectId::ZERO,
            version: 1,
            fields: vec![("name".to_string(), "{second}".to_string())],
        },
    );
    assert_eq!(
        index[&key].fields,
        vec![("name".to_string(), "{second}".to_string())],
        "the later event at the same version wins, whatever its object id"
    );
}

/// A `Display<T>` created but never published (version 0) has no template to
/// serve, matching the event path, which only records a `DisplayVersionUpdated`
/// event. The live-object scan must skip it rather than seed its unpublished
/// fields.
#[tokio::test]
async fn display_backfill_skips_an_unpublished_display() {
    let dir = iota_common::tempdir();
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    let display = display_object(&displayed_type, &[("name", "{name}")], 0);
    let objects = [gas_object, display];

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let store = RpcIndexesStore::new(
        dir.path().join("index"),
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    store.wait_for_history_backfill_for_testing().await;

    assert_eq!(
        store.get_display_fields(&displayed_type).unwrap(),
        None,
        "an unpublished Display<T> (version 0) must not seed the display index"
    );
}

/// A store that has not indexed anything yet — no watermark — needs no
/// backfill from the live set: the checkpoint path fills `display` and `account_key` from its first
/// checkpoint onward, with no gap, so the backfill neither scans nor marks
/// them.
#[tokio::test]
async fn backfill_from_live_set_leaves_an_empty_store_unmarked() {
    use rand::SeedableRng;

    let dir = iota_common::tempdir();
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    let display = display_object(&displayed_type, &[("name", "{name}")], 1);
    let key = ed25519_move_public_key(&mut rand::rngs::StdRng::seed_from_u64(7));
    let (account, field, row) = live_smart_account_with_key(&key);
    let objects = [gas_object, display, account, field];

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let store = RpcIndexesStore::new(
        dir.path().join("index"),
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    store.wait_for_history_backfill_for_testing().await;

    // Put the store into the state of one that has not indexed anything yet: no
    // watermark, no markers, and empty display and `account_key` tables.
    let display_key = super::schema::DisplayIndexKey {
        object_type: displayed_type.clone(),
    };
    store.tables.display.remove(&display_key).unwrap();
    store.tables.display_backfilled.remove(&()).unwrap();
    store.tables.account_key.remove(&row).unwrap();
    store.tables.account_key_backfilled.remove(&()).unwrap();
    store.tables.watermark.remove(&()).unwrap();

    store
        .backfill_from_live_set(
            &authority_state.database_for_testing(),
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert_eq!(store.tables.display_backfilled.get(&()).unwrap(), None);
    assert_eq!(store.tables.account_key_backfilled.get(&()).unwrap(), None);
    assert_eq!(
        store.get_display_fields(&displayed_type).unwrap(),
        None,
        "the backfill must not scan the live object set for an empty store"
    );
    assert_eq!(
        accounts_of_key(&store, &key, None),
        vec![],
        "the backfill must not scan the live object set for an empty store"
    );
}

/// The partitions of a restore keep filling the same buffers instead of each
/// writing files of its own, and a partition that fails part-way hands the
/// buffers back with the rows the earlier partitions put in them.
#[tokio::test]
async fn restore_partitions_share_their_buffers() {
    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let sst_dir = index_dir.join(super::live_scan::BULK_INGESTION_SST_DIR);
    let restorer = RpcIndexesRestorer::open(
        index_dir.clone(),
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
        NonZeroUsize::MIN,
    )
    .unwrap();

    let objects: Vec<_> = (0..50u8)
        .map(|index| {
            Object::new_gas_with_balance_and_owner_for_testing(
                100,
                iota_types::base_types::dbg_addr(index % 5),
            )
        })
        .collect();
    for object in &objects {
        let mut partition = restorer.partition_indexer();
        partition.index_object(object).unwrap();
        partition.finish().unwrap();
    }
    assert_eq!(
        std::fs::read_dir(&sst_dir).unwrap().count(),
        0,
        "partitions must not write a file each while the buffers have room"
    );
    {
        let mut failed = restorer.partition_indexer();
        failed
            .index_object(&Object::new_gas_with_balance_and_owner_for_testing(
                100,
                iota_types::base_types::dbg_addr(9),
            ))
            .unwrap();
    }

    restorer
        .finalize(5, &InMemoryStorage::default())
        .await
        .unwrap();
    assert!(
        !sst_dir.exists(),
        "the restore must remove its SST file directory once ingested"
    );
    let restored = open_index_store(index_dir);
    for object in &objects {
        let Owner::Address(owner) = object.owner else {
            unreachable!("gas objects are address-owned");
        };
        let (key, info) = OwnerIndexKey::for_object(owner, object).unwrap();
        assert_eq!(
            restored.tables.owner.get(&key).unwrap(),
            Some(info),
            "a row indexed before the failed partition must survive it"
        );
    }
}

/// A restorer shares its memory budget between the partitions it is opened
/// for.
#[tokio::test]
async fn restorer_buffer_limit_follows_partitions_at_once() {
    let dir = iota_common::tempdir();
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    let partitions = NonZeroUsize::new(4).unwrap();

    let for_one =
        RpcIndexesRestorer::open(dir.path().join("one"), groups.clone(), NonZeroUsize::MIN)
            .unwrap();
    let for_many = RpcIndexesRestorer::open(dir.path().join("many"), groups, partitions).unwrap();

    assert_eq!(for_many.partitions_at_once(), partitions);
    assert_eq!(
        for_one.buffer_limit(),
        bulk_ingestion_options().sst_buffer_limit(1)
    );
    assert_eq!(
        for_many.buffer_limit(),
        bulk_ingestion_options().sst_buffer_limit(partitions.get())
    );
    assert!(
        for_many.buffer_limit() < for_one.buffer_limit(),
        "partitions indexed at once must share the budget one partition would have alone"
    );
}

/// Partition indexers alive at the same time on one restorer give the same
/// rows as the same partitions indexed one after another.
#[tokio::test]
async fn concurrent_partitions_give_the_rows_of_sequential_ones() {
    type Rows = (
        Vec<(OwnerIndexKey, OwnerIndexInfo)>,
        Vec<(DynamicFieldKey, ())>,
        Vec<(PackageVersionKey, PackageVersionInfo)>,
    );
    const NUM_PARTITIONS: usize = 4;

    async fn restore(
        dir: std::path::PathBuf,
        partitions: &[Vec<Object>],
        concurrent: bool,
    ) -> Rows {
        let restorer = RpcIndexesRestorer::open(
            dir.clone(),
            BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
            NonZeroUsize::new(NUM_PARTITIONS).unwrap(),
        )
        .unwrap();
        if concurrent {
            let all_open = &std::sync::Barrier::new(partitions.len());
            let restorer = &restorer;
            std::thread::scope(|scope| {
                for objects in partitions {
                    scope.spawn(move || {
                        let mut partition = restorer.partition_indexer();
                        // Every partition holds its buffers before any
                        // indexes a row.
                        all_open.wait();
                        for object in objects {
                            partition.index_object(object).unwrap();
                        }
                        partition.finish().unwrap();
                    });
                }
            });
        } else {
            for objects in partitions {
                let mut partition = restorer.partition_indexer();
                for object in objects {
                    partition.index_object(object).unwrap();
                }
                partition.finish().unwrap();
            }
        }
        restorer
            .finalize(0, &InMemoryStorage::default())
            .await
            .unwrap();
        let store = open_index_store(dir);
        (
            store
                .tables
                .owner
                .safe_iter()
                .collect::<Result<_, _>>()
                .unwrap(),
            store
                .tables
                .dynamic_field
                .safe_iter()
                .collect::<Result<_, _>>()
                .unwrap(),
            store
                .tables
                .package_version
                .safe_iter()
                .collect::<Result<_, _>>()
                .unwrap(),
        )
    }

    let dir = iota_common::tempdir();
    let mut objects = Vec::new();
    for index in 0..40u8 {
        objects.push(Object::new_gas_with_balance_and_owner_for_testing(
            100 + u64::from(index),
            iota_types::base_types::dbg_addr(index % 5),
        ));
        objects.push(dynamic_field_object(ObjectId::random(), ObjectId::random()));
    }
    objects.push(package_object_for_testing());
    let partitions: Vec<Vec<Object>> = (0..NUM_PARTITIONS)
        .map(|n| {
            objects
                .iter()
                .skip(n)
                .step_by(NUM_PARTITIONS)
                .cloned()
                .collect()
        })
        .collect();

    let sequential = restore(dir.path().join("sequential"), &partitions, false).await;
    let concurrent = restore(dir.path().join("concurrent"), &partitions, true).await;
    let (owner, dynamic_field, package_version) = &sequential;
    assert_eq!(owner.len(), 40, "every gas object must be indexed");
    assert_eq!(
        dynamic_field.len(),
        40,
        "every dynamic field must be indexed"
    );
    assert_eq!(package_version.len(), 1, "the package must be indexed");
    assert_eq!(
        sequential, concurrent,
        "concurrent partitions must build the rows of sequential ones"
    );

    // The comparison must notice a missing row.
    let mut missing = partitions.clone();
    missing[NUM_PARTITIONS - 1].pop();
    let incomplete = restore(dir.path().join("incomplete"), &missing, true).await;
    assert_ne!(
        sequential, incomplete,
        "a missing object must change the compared rows"
    );
}

/// A rebuild whose partitions write their rows out every few rows, into many
/// SST files that overlap in key range, builds the same tables as one writing
/// a single file per table and partition, and leaves no files behind.
#[tokio::test]
async fn rebuild_from_many_small_sst_files() {
    let dir = iota_common::tempdir();
    let mut objects = Vec::new();
    for index in 0..50u8 {
        let owner = iota_types::base_types::dbg_addr(index % 5);
        objects.push(Object::new_gas_with_balance_and_owner_for_testing(
            100 + u64::from(index),
            owner,
        ));
        objects.push(dynamic_field_object(ObjectId::random(), ObjectId::random()));
    }
    objects.push(package_object_for_testing());

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let authority_store = authority_state.database_for_testing();
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);

    let mut built = Vec::new();
    // A few rows of any table, so a file spans a range of keys.
    const FEW_ROWS: usize = 600;
    for (name, buffer_limit) in [("one_file", usize::MAX), ("small_files", FEW_ROWS)] {
        let index_dir = dir.path().join(name);
        let sst_dir = index_dir.join(super::live_scan::BULK_INGESTION_SST_DIR);
        let (mut tables, table_options) =
            super::IndexStoreTables::open_for_bulk_ingestion(index_dir.clone());
        let sst_files =
            super::SstFiles::with_buffer_limit(&index_dir, &table_options, buffer_limit).unwrap();
        tables
            .init(
                &authority_store,
                checkpoint_store,
                &groups,
                sst_files,
                &Default::default(),
            )
            .unwrap();
        assert!(
            !sst_dir.exists(),
            "the rebuild must remove its SST file directory once ingested"
        );
        if buffer_limit == FEW_ROWS {
            // Automatic compaction is off, so the ingested files are still
            // apart.
            let owner_files: Vec<_> = tables
                .owner
                .db
                .live_files()
                .unwrap()
                .into_iter()
                .filter(|file| file.column_family_name == "owner")
                .collect();
            let overlap = owner_files.iter().enumerate().any(|(i, a)| {
                owner_files[i + 1..]
                    .iter()
                    .any(|b| a.start_key <= b.end_key && b.start_key <= a.end_key)
            });
            assert!(
                overlap,
                "the owner table's {} files must overlap in key range",
                owner_files.len()
            );
        }
        built.push((
            tables
                .owner
                .safe_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            tables
                .dynamic_field
                .safe_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            tables
                .package_version
                .safe_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
        ));
    }

    let (owner, dynamic_field, package_version) = &built[0];
    assert!(owner.len() >= 50, "every gas object must be owner-indexed");
    assert!(
        dynamic_field.len() >= 50,
        "every dynamic field must be indexed"
    );
    assert!(
        !package_version.is_empty(),
        "the package version must be indexed"
    );
    assert!(
        built[0] == built[1],
        "many small SST files must build the same tables as one file per partition"
    );
}

/// A store maintaining only one group indexes only that group's tables,
/// and enabling the other group later triggers a rebuild.
#[tokio::test]
async fn groups_gate_the_ingest_and_toggle_triggers_rebuild() {
    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    let owner = TestCheckpointDataBuilder::derive_address(1);
    let grpc_only = BTreeSet::from([IndexGroup::Grpc]);
    let index_store = RpcIndexesStore::new_without_init(index_dir, None, grpc_only.clone());
    index_store.tables.seed_meta(&grpc_only).unwrap();

    let mut builder = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .create_coin_object(0, 1, 100, TypeTag::from(StructTag::new_gas()))
        .create_coin_object(1, 1, 1, TypeTag::from(StructTag::new_gas()))
        .finish_transaction();
    let mut checkpoint = builder.build_checkpoint();
    let metadata_id = replace_created_object_type(
        &mut checkpoint,
        1,
        "0x2::coin::CoinMetadata<0x2::iota::IOTA>".parse().unwrap(),
    );
    let digest = *checkpoint.transactions[0].effects.transaction_digest();
    index_checkpoint_for_testing(&index_store, &checkpoint);

    assert_eq!(index_store.lookup_digest(&digest).unwrap(), Some(0));
    let coin_object = checkpoint.transactions[0]
        .output_objects
        .iter()
        .find(|object| object.id() == TestCheckpointDataBuilder::derive_object_id(0))
        .unwrap();
    let (owner_key, owner_info) = OwnerIndexKey::for_object(owner, coin_object).unwrap();
    assert_eq!(
        index_store.tables.owner.get(&owner_key).unwrap(),
        Some(owner_info.clone()),
        "the owner index is shared by both groups"
    );
    assert_eq!(
        index_store.get_coin_info(&StructTag::new_gas()).unwrap(),
        Some(CoinIndexInfo {
            coin_metadata_object_id: Some(metadata_id),
            ..Default::default()
        })
    );
    let bucket = index_store.history.ensure(0).unwrap();
    assert!(
        bucket.tx_order.safe_iter().next().is_none(),
        "the JSON-RPC history tables must stay empty"
    );
    assert!(matches!(
        index_store.get_balance(owner, TypeTag::from(StructTag::new_gas())),
        Err(IotaError::IndexStoreNotAvailable)
    ));

    // The same checkpoint into a JSON-RPC-only store.
    let jsonrpc_store = RpcIndexesStore::new_without_init(
        dir.path().join("jsonrpc_only"),
        None,
        BTreeSet::from([IndexGroup::JsonRpc]),
    );
    index_checkpoint_for_testing(&jsonrpc_store, &checkpoint);

    assert_eq!(jsonrpc_store.lookup_digest(&digest).unwrap(), Some(0));
    assert_eq!(
        jsonrpc_store.tables.owner.get(&owner_key).unwrap(),
        Some(owner_info),
        "the owner index is shared by both groups"
    );
    assert_eq!(
        jsonrpc_store
            .get_transactions(None, None, None, false)
            .unwrap(),
        vec![digest],
        "the JSON-RPC history tables must be filled"
    );
    assert_eq!(
        jsonrpc_store
            .get_balance(owner, TypeTag::from(StructTag::new_gas()))
            .unwrap()
            .balance,
        100
    );
    assert!(
        jsonrpc_store.tables.coin.safe_iter().next().is_some(),
        "the coin table is shared by both groups"
    );
    assert!(
        jsonrpc_store
            .tables
            .package_version
            .safe_iter()
            .next()
            .is_none(),
        "the gRPC group's package table must stay empty"
    );

    let both = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    mark_checkpoint_executed(&checkpoint_store, 0);
    assert!(
        !index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &grpc_only)
            .unwrap(),
        "the store the checkpoint was indexed into is healthy for its own groups"
    );
    assert!(
        index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &both)
            .unwrap(),
        "a newly enabled group must trigger a rebuild"
    );
}

/// Reopening with fewer groups records the narrowed set, so enabling the
/// dropped group again rebuilds the store.
#[tokio::test]
async fn reopening_with_fewer_groups_makes_re_enabling_them_rebuild() {
    let (authority_state, _) = genesis_authority_state().await;
    let checkpoint_store = &authority_state.checkpoint_store;
    let authority_store = authority_state.database_for_testing();
    let index_dir = iota_common::tempdir();
    let both = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    let jsonrpc_only = BTreeSet::from([IndexGroup::JsonRpc]);
    let open = async |groups: BTreeSet<IndexGroup>| {
        // A fresh registry, since every open registers the same metrics.
        let store = RpcIndexesStore::new(
            index_dir.path().to_path_buf(),
            None,
            &Registry::default(),
            groups,
            Some(128),
            None,
            &authority_store,
            checkpoint_store,
            Default::default(),
            &Default::default(),
        )
        .await
        .unwrap();
        store.wait_for_history_backfill_for_testing().await;
        store
    };

    let index_store = open(both.clone()).await;
    assert_eq!(
        index_store.tables.meta.get(&()).unwrap().unwrap().groups,
        both
    );
    close_index_store(index_store).await;

    let index_store = open(jsonrpc_only.clone()).await;
    assert_eq!(
        index_store.tables.meta.get(&()).unwrap().unwrap().groups,
        jsonrpc_only,
        "the narrowed group set must be recorded"
    );
    assert!(
        !index_store
            .tables
            .needs_to_do_initialization(checkpoint_store, &jsonrpc_only)
            .unwrap(),
        "dropping a group must not rebuild the store"
    );
    assert!(
        index_store
            .tables
            .needs_to_do_initialization(checkpoint_store, &both)
            .unwrap(),
        "re-enabling the dropped group must rebuild the store"
    );
    // A row no rebuild would write, to tell the rebuilt store from this one.
    let poison_field = DynamicFieldKey::new(ObjectId::random(), ObjectId::random());
    index_store
        .tables
        .dynamic_field
        .insert(&poison_field, &())
        .unwrap();
    close_index_store(index_store).await;

    let index_store = open(both.clone()).await;
    assert!(
        !index_store
            .dynamic_field_exists(poison_field.parent, poison_field.field_id)
            .unwrap(),
        "re-enabling the dropped group must have rebuilt the store"
    );
    assert_eq!(
        index_store.tables.meta.get(&()).unwrap().unwrap().groups,
        both
    );
}

/// A coin type's metadata, treasury cap and regulated metadata objects merge
/// into one row, whether created in one checkpoint or in several.
#[tokio::test]
async fn coin_metadata_objects_merge_into_one_row() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let together: StructTag = "0x42::together::TOGETHER".parse().unwrap();
    let apart: StructTag = "0x42::apart::APART".parse().unwrap();
    let coin_metadata_type = |coin_type: &StructTag| {
        format!("0x2::coin::CoinMetadata<{coin_type}>")
            .parse()
            .unwrap()
    };
    let treasury_type = |coin_type: &StructTag| {
        format!("0x2::coin::TreasuryCap<{coin_type}>")
            .parse()
            .unwrap()
    };
    let regulated_type = |coin_type: &StructTag| {
        format!("0x2::coin::RegulatedCoinMetadata<{coin_type}>")
            .parse()
            .unwrap()
    };

    let mut builder = TestCheckpointDataBuilder::new(0).start_transaction(0);
    for object_idx in 0..5 {
        builder = builder.create_coin_object(object_idx, 1, 1, TypeTag::from(StructTag::new_gas()));
    }
    let mut builder = builder.finish_transaction();
    let mut checkpoint = builder.build_checkpoint();
    let together_metadata =
        replace_created_object_type(&mut checkpoint, 0, coin_metadata_type(&together));
    let together_treasury =
        replace_created_object_type(&mut checkpoint, 1, treasury_type(&together));
    let together_regulated =
        replace_created_object_type(&mut checkpoint, 2, regulated_type(&together));
    let apart_metadata =
        replace_created_object_type(&mut checkpoint, 3, coin_metadata_type(&apart));
    let apart_treasury = replace_created_object_type(&mut checkpoint, 4, treasury_type(&apart));
    index_checkpoint_for_testing(&index_store, &checkpoint);

    assert_eq!(
        index_store.get_coin_info(&together).unwrap(),
        Some(CoinIndexInfo {
            coin_metadata_object_id: Some(together_metadata),
            treasury_object_id: Some(together_treasury),
            regulated_coin_metadata_object_id: Some(together_regulated),
            coin_manager_object_id: None,
        }),
        "objects of one checkpoint must not overwrite each other's fields"
    );

    let mut builder = builder
        .start_transaction(0)
        .create_coin_object(5, 1, 1, TypeTag::from(StructTag::new_gas()))
        .finish_transaction();
    let mut checkpoint = builder.build_checkpoint();
    let apart_regulated = replace_created_object_type(&mut checkpoint, 5, regulated_type(&apart));
    index_checkpoint_for_testing(&index_store, &checkpoint);

    assert_eq!(
        index_store.get_coin_info(&apart).unwrap(),
        Some(CoinIndexInfo {
            coin_metadata_object_id: Some(apart_metadata),
            treasury_object_id: Some(apart_treasury),
            regulated_coin_metadata_object_id: Some(apart_regulated),
            coin_manager_object_id: None,
        }),
        "a later checkpoint must merge onto the row instead of replacing it"
    );
}

/// A coin type's objects created in a checkpoint staged while an earlier
/// checkpoint's objects of that type are not yet committed merge onto them.
#[tokio::test]
async fn coin_rows_merge_across_staged_checkpoints() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let coin_type: StructTag = "0x42::managed::MANAGED".parse().unwrap();
    let gas = TypeTag::from(StructTag::new_gas());

    let mut builder = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .create_coin_object(0, 1, 1, gas.clone())
        .create_coin_object(1, 1, 1, gas.clone())
        .finish_transaction();
    let mut publish = builder.build_checkpoint();
    let metadata = replace_created_object_type(
        &mut publish,
        0,
        format!("0x2::coin::CoinMetadata<{coin_type}>")
            .parse()
            .unwrap(),
    );
    let treasury = replace_created_object_type(
        &mut publish,
        1,
        format!("0x2::coin::TreasuryCap<{coin_type}>")
            .parse()
            .unwrap(),
    );
    let mut builder = builder
        .start_transaction(0)
        .create_coin_object(2, 1, 1, gas)
        .finish_transaction();
    let mut managed = builder.build_checkpoint();
    let manager = replace_created_object_type(
        &mut managed,
        2,
        format!("0x2::coin_manager::CoinManager<{coin_type}>")
            .parse()
            .unwrap(),
    );

    index_store.index_checkpoint(&publish).unwrap();
    index_store.index_checkpoint(&managed).unwrap();
    for checkpoint in [&publish, &managed] {
        index_store
            .commit_update_for_checkpoint(checkpoint.checkpoint_summary.sequence_number)
            .unwrap();
    }

    assert_eq!(
        index_store.get_coin_info(&coin_type).unwrap(),
        Some(CoinIndexInfo {
            coin_metadata_object_id: Some(metadata),
            treasury_object_id: Some(treasury),
            regulated_coin_metadata_object_id: None,
            coin_manager_object_id: Some(manager),
        }),
        "the later checkpoint's row must keep the objects of the staged one"
    );
    assert!(
        index_store.staged_coin_rows.lock().is_empty(),
        "committed rows must not stay staged"
    );
}

/// A JSON-RPC-only live scan fills the shared coin, `display` and `account_key`
/// tables and leaves the gRPC group's package table empty.
#[tokio::test]
async fn json_rpc_live_scan_fills_the_shared_tables() {
    use rand::SeedableRng;

    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let owner = iota_types::base_types::dbg_addr(1);
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(100, owner);
    let coin_metadata = typed_object_for_testing(
        "0x2::coin::CoinMetadata<0x2::iota::IOTA>".parse().unwrap(),
        Owner::Immutable,
    );
    let package_object = package_object_for_testing();
    let key = ed25519_move_public_key(&mut rand::rngs::StdRng::seed_from_u64(9));
    let (account, field, _) = live_smart_account_with_key(&key);

    let restorer = RpcIndexesRestorer::open(
        index_dir.clone(),
        BTreeSet::from([IndexGroup::JsonRpc]),
        NonZeroUsize::MIN,
    )
    .unwrap();
    let mut partition = restorer.partition_indexer();
    for object in [
        &gas_object,
        &coin_metadata,
        &package_object,
        &account,
        &field,
    ] {
        partition.index_object(object).unwrap();
    }
    partition.finish().unwrap();
    restorer
        .finalize(0, &InMemoryStorage::new(vec![account, field]))
        .await
        .unwrap();

    let store = open_index_store(index_dir);
    let (owner_key, owner_info) = OwnerIndexKey::for_object(owner, &gas_object).unwrap();
    assert_eq!(
        store.tables.owner.get(&owner_key).unwrap(),
        Some(owner_info),
        "the owner index is shared by both groups"
    );
    assert!(
        store.tables.coin.safe_iter().next().is_some(),
        "the coin table is shared by both groups"
    );
    assert!(
        store.tables.package_version.safe_iter().next().is_none(),
        "the gRPC group's package table must stay empty"
    );
    assert!(
        store.tables.account_key.safe_iter().next().is_some(),
        "the account_key table is shared by both groups"
    );
}

/// A query holding the history buckets from before a `prune` gets an error
/// for the dropped epoch's rows rather than a panic.
#[tokio::test]
async fn prune_racing_a_reader_reports_an_error() {
    let tmp_dir = iota_common::tempdir();
    let mut index_store = open_index_store(tmp_dir.path().to_path_buf());
    index_store.epochs_to_retain = Some(0);
    seed_history_buckets(&index_store, 2);

    let snapshot = index_store.history.iter(false);
    assert_eq!(snapshot.len(), 2);

    assert_eq!(prune_at_newest_epoch(&index_store).unwrap(), Some(1));

    assert!(
        snapshot[0]
            .tx_order
            .safe_range_iter(..)
            .next()
            .expect("the scan must yield an error item")
            .is_err()
    );
    assert!(
        snapshot[0]
            .tx_order
            .safe_range_iter_reversed(..)
            .next()
            .expect("the reverse scan must yield an error item")
            .is_err()
    );
    assert!(snapshot[0].txs_seq.get(&Default::default()).is_err());

    assert!(
        snapshot[1]
            .tx_order
            .safe_range_iter(..)
            .next()
            .expect("the retained bucket must still yield a row")
            .is_ok()
    );
    assert_eq!(index_store.history.iter(false).len(), 1);
    assert_eq!(
        index_store
            .get_transactions(None, None, None, false)
            .unwrap()
            .len(),
        1
    );
}

/// `prune` removes a bucket whose drop failed, since RocksDB unregisters a
/// column family before it attempts the drop, leaving it unreadable.
#[tokio::test]
async fn a_failed_drop_still_removes_the_bucket() {
    let tmp_dir = iota_common::tempdir();
    let mut index_store = open_index_store(tmp_dir.path().to_path_buf());
    index_store.epochs_to_retain = Some(0);
    seed_history_buckets(&index_store, 2);

    // Makes the pruner's own drop fail.
    index_store
        .tables
        .meta
        .db
        .drop_cf(&super::history_cf_name(0))
        .unwrap();

    assert_eq!(prune_at_newest_epoch(&index_store).unwrap(), Some(1));
    assert_eq!(index_store.history.iter(false).len(), 1);
    assert_eq!(
        index_store
            .get_transactions(None, None, None, false)
            .unwrap()
            .len(),
        1
    );
    assert!(index_store.ensure_history_bucket(0).is_err());
}

/// A column family left on disk below the retention floor by a failed drop
/// is dropped at the next open.
#[tokio::test]
async fn a_bucket_below_the_floor_is_dropped_at_open() {
    let tmp_dir = iota_common::tempdir();
    let mut index_store = open_index_store(tmp_dir.path().to_path_buf());
    index_store.epochs_to_retain = Some(0);
    seed_history_buckets(&index_store, 2);
    assert_eq!(prune_at_newest_epoch(&index_store).unwrap(), Some(1));

    index_store
        .tables
        .meta
        .db
        .create_cf(
            &super::history_cf_name(0),
            &typed_store::rocksdb::Options::default(),
        )
        .unwrap();

    let index_store = reopen_index_store(index_store, tmp_dir.path().to_path_buf()).await;
    assert_eq!(index_store.history.iter(false).len(), 1);
    assert!(index_store.ensure_history_bucket(0).is_err());
    assert_eq!(
        index_store
            .get_transactions(None, None, None, false)
            .unwrap()
            .len(),
        1
    );

    // The drop must reach the disk, not just the bucket map.
    close_index_store(index_store).await;
    assert!(
        !typed_store::rocks::list_tables(tmp_dir.path().to_path_buf())
            .unwrap()
            .contains(&super::history_cf_name(0))
    );
}

/// A retention floor that cannot be read fails the open rather than wiping
/// the intact database.
#[tokio::test]
async fn a_failed_floor_read_fails_the_open() {
    let tmp_dir = iota_common::tempdir();
    let index_dir = tmp_dir.path().join(super::schema::RPC_INDEXES_DIR);
    let opened = RpcIndexesStore::open_index_db(&index_dir, &index_dir.join("historic")).unwrap();

    opened.db.drop_cf("earliest_retained_epoch").unwrap();

    assert!(
        RpcIndexesStore::finish_open(
            opened,
            &Registry::default(),
            BTreeSet::from([IndexGroup::JsonRpc]),
            Some(128),
            0,
            Default::default(),
            None,
            &Default::default(),
        )
        .is_err()
    );
}

/// An open that fails because this process already holds the database counts
/// as a host error, which keeps the database; one that fails on a damaged
/// database does not, so it is rebuilt.
#[tokio::test]
async fn only_a_damaged_database_is_wiped_after_a_failed_open() {
    let tmp_dir = iota_common::tempdir();
    let index_dir = tmp_dir.path().join(super::schema::RPC_INDEXES_DIR);
    let historic = index_dir.join("historic");
    let held = RpcIndexesStore::open_index_db(&index_dir, &historic).unwrap();

    let locked = RpcIndexesStore::open_index_db(&index_dir, &historic)
        .err()
        .expect("a second open of a held database must fail");
    assert!(super::is_host_error(&locked), "{locked}");
    drop(held);

    let damaged_dir = tmp_dir.path().join("damaged");
    std::fs::create_dir_all(&damaged_dir).unwrap();
    std::fs::write(damaged_dir.join("CURRENT"), b"MANIFEST-999999\n").unwrap();
    let damaged = RpcIndexesStore::open_index_db(&damaged_dir, &damaged_dir.join("historic"))
        .err()
        .expect("a database without its manifest must not open");
    assert!(!super::is_host_error(&damaged), "{damaged}");
}

/// Queries running concurrently with repeated pruning never panic.
#[tokio::test]
async fn concurrent_prune_and_queries_never_panic() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    const EPOCHS: u64 = 64;

    let tmp_dir = iota_common::tempdir();
    let index_store = Arc::new(open_index_store(tmp_dir.path().to_path_buf()));
    seed_history_buckets(&index_store, EPOCHS);

    let stop = Arc::new(AtomicBool::new(false));
    let mut workers: Vec<_> = (0..3)
        .map(|_| {
            let index_store = index_store.clone();
            let stop = stop.clone();
            // Blocking threads, so the reads race the drops instead of
            // interleaving at await points.
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = index_store.get_transactions(None, None, Some(1000), false);
                    let _ = index_store.lookup_digest(&Default::default());
                }
            })
        })
        .collect();
    workers.push({
        let index_store = index_store.clone();
        let stop = stop.clone();
        // Recreates low epochs like a backfill would, racing the drops.
        // Opening a bucket spawns metrics tasks, so the thread needs a
        // runtime context.
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _guard = runtime.enter();
            let mut round = 0;
            while !stop.load(Ordering::Relaxed) {
                let _ = index_store.ensure_history_bucket(round % 8);
                round += 1;
            }
        })
    });

    for retained in (1..EPOCHS).rev() {
        index_store
            .history
            .prune(EPOCHS - 1, retained - 1, |_, _| Ok(()))
            .unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for worker in workers {
        worker.join().expect("a worker thread panicked");
    }

    // No bucket left in the map may point at a dropped column family.
    for bucket in index_store.history.iter(false) {
        bucket
            .txs_seq
            .get(&Default::default())
            .expect("every bucket in the map must be readable");
    }

    assert_eq!(
        index_store
            .get_transactions(None, None, None, false)
            .unwrap()
            .len(),
        1
    );
}

/// A backfill that finds a checkpoint's transactions already expired stops
/// instead of failing.
#[tokio::test]
async fn backfill_stops_at_deleted_checkpoint_data() {
    let (authority_state, genesis_tx_digest) = genesis_authority_state().await;
    let checkpoint_store = &authority_state.checkpoint_store;
    let authority_store = authority_state.database_for_testing();
    authority_store
        .get_historic_ledger()
        .ensure(0)
        .unwrap()
        .transactions
        .remove(&genesis_tx_digest)
        .unwrap();

    let index_dir = iota_common::tempdir();
    let index_store = open_index_store(index_dir.path().to_path_buf());
    index_store
        .tables
        .history_watermark
        .insert(&(), &1)
        .unwrap();

    index_store
        .backfill_history(&authority_store, checkpoint_store)
        .expect("deleted checkpoint data must stop the backfill, not fail it");
    assert_eq!(
        index_store.tables.history_watermark.get(&()).unwrap(),
        Some(1),
        "the checkpoint whose data is gone must not be marked as replayed"
    );
    assert_eq!(
        index_store
            .metrics
            .history_backfill_lowest_replayed_checkpoint
            .get(),
        1,
        "the gauge must report where a backfill that stopped early left off"
    );
}

/// The backfill stops at epochs `prune` removed from the index instead of
/// replaying them.
#[tokio::test]
async fn backfill_stops_at_pruned_epochs() {
    let (authority_state, _) = genesis_authority_state().await;
    let checkpoint_store = &authority_state.checkpoint_store;

    let index_dir = iota_common::tempdir();
    let mut index_store = open_index_store(index_dir.path().to_path_buf());
    index_store.epochs_to_retain = Some(0);
    seed_history_buckets(&index_store, 2);
    assert_eq!(prune_at_newest_epoch(&index_store).unwrap(), Some(1));
    index_store
        .tables
        .history_watermark
        .insert(&(), &1)
        .unwrap();

    index_store
        .backfill_history(&authority_state.database_for_testing(), checkpoint_store)
        .expect("the backfill must stop at the pruned epoch, not replay it");
    assert_eq!(
        index_store.tables.history_watermark.get(&()).unwrap(),
        Some(1),
        "the pruned genesis epoch must not be replayed"
    );
}

/// A rebuild on a node with nothing executed writes the backfill marker but
/// no watermark, since a watermark of 0 would claim checkpoint 0 was indexed.
#[tokio::test]
async fn rebuild_with_nothing_executed_writes_no_watermark() {
    let dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);

    // Data without a `meta` row forces the rebuild.
    {
        let index_store = open_index_store(index_dir.clone());
        let owner = iota_types::base_types::dbg_addr(1);
        let object = Object::with_id_owner_for_testing(ObjectId::random(), owner);
        let (key, info) = OwnerIndexKey::for_object(owner, &object).unwrap();
        index_store.tables.owner.insert(&key, &info).unwrap();
        close_index_store(index_store).await;
    }

    let authority_store = open_authority_store(&dir.path().join("store"));
    let index_store = RpcIndexesStore::new(
        index_dir,
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_store,
        &checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();

    assert_eq!(
        index_store.tables.history_watermark.get(&()).unwrap(),
        Some(0),
        "the rebuild must have run and seeded the backfill marker"
    );
    assert_eq!(index_store.tables.watermark.get(&()).unwrap(), None);
    assert_eq!(
        index_store.next_sequence_number(),
        0,
        "the genesis transaction must later be numbered 0"
    );
}

/// `CoinInfo::from_object` rejects non-coin objects whose BCS contents match
/// `Coin`'s layout.
#[test]
fn coin_info_from_object_requires_coin_type() {
    let owner = Owner::Address(Address::ZERO);
    let id = ObjectId::random();
    let contents = iota_types::coin::Coin::new(id, 42).to_bcs_bytes();

    let coin = Object::new_move(
        MoveStruct::new_coin(
            TypeTag::from(StructTag::new_gas()),
            Version::MIN_VALID_INCL,
            id,
            42,
        ),
        owner,
        TransactionDigest::ZERO,
    );
    assert_eq!(
        super::jsonrpc_api::CoinInfo::from_object(&coin)
            .unwrap()
            .balance,
        42
    );

    let fake = Object::new_move(
        MoveStruct::new_from_execution_with_limit(
            "0x2::not_coin::NotCoin".parse::<StructTag>().unwrap(),
            Version::MIN_VALID_INCL,
            contents,
            256,
        )
        .unwrap(),
        owner,
        TransactionDigest::ZERO,
    );
    assert_eq!(super::jsonrpc_api::CoinInfo::from_object(&fake), None);
}

/// After a rebuild, the history backfill fills the history tables, and an
/// interrupted backfill resumes where it stopped.
#[tokio::test]
async fn history_backfill_after_rebuild() {
    let (authority_state, genesis_tx_digest) = genesis_authority_state().await;
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();

    let index_dir = iota_common::tempdir();
    let index_store = RpcIndexesStore::new(
        index_dir.path().to_path_buf(),
        None,
        &Registry::default(),
        BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    index_store.wait_for_history_backfill_for_testing().await;

    assert_eq!(
        index_store.lookup_digest(&genesis_tx_digest).unwrap(),
        Some(0)
    );
    assert_eq!(
        index_store.tables.history_watermark.get(&()).unwrap(),
        Some(0),
        "the backfill must have reached the lowest replayable checkpoint"
    );
    // The live counter continues right after the backfilled transactions.
    assert_eq!(
        index_store.next_sequence_number(),
        genesis_checkpoint.network_total_transactions
    );

    // A backfill interrupted before reaching checkpoint 0.
    index_store
        .tables
        .history_watermark
        .insert(&(), &1)
        .unwrap();
    index_store
        .backfill_history(&authority_state.database_for_testing(), checkpoint_store)
        .unwrap();
    assert_eq!(
        index_store.tables.history_watermark.get(&()).unwrap(),
        Some(0)
    );
    assert_eq!(
        index_store.lookup_digest(&genesis_tx_digest).unwrap(),
        Some(0)
    );
    assert_eq!(
        index_store
            .metrics
            .history_backfill_lowest_replayed_checkpoint
            .get(),
        0,
        "the gauge must report how far down the replay got"
    );
}

/// A watermark ahead of the executed checkpoint, as an unclean stop can
/// leave it, needs no rebuild.
#[tokio::test]
async fn a_watermark_far_ahead_of_the_executed_checkpoint_is_not_fatal() {
    let tmp_dir = iota_common::tempdir();
    let cp_dir = iota_common::tempdir();
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    let checkpoint_store = CheckpointStore::new(&cp_dir.path().join("checkpoints"));
    let index_store = open_index_store(tmp_dir.path().to_path_buf());
    index_store.tables.seed_meta(&groups).unwrap();
    mark_checkpoint_executed(&checkpoint_store, 5);
    checkpoint_store
        .insert_verified_checkpoint(&executed_checkpoint(0, 7))
        .unwrap();
    index_store.tables.watermark.insert(&(), &7).unwrap();

    assert!(
        !index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .unwrap()
    );
}

/// Records the empty checkpoints `sequence_numbers` but `missing`, and the
/// last of them as executed.
fn store_empty_checkpoints(
    checkpoint_store: &CheckpointStore,
    sequence_numbers: std::ops::RangeInclusive<u64>,
    missing: Option<u64>,
) {
    let contents = iota_sdk_types::CheckpointContents::new_with_digests_only_for_tests(vec![]);
    let mut last = None;
    for sequence_number in sequence_numbers {
        let mut summary = crate::test_utils::certified_summary(0, sequence_number, None);
        summary.data_mut_for_testing().contents_digest = contents.digest();
        let checkpoint =
            iota_types::messages_checkpoint::VerifiedCheckpoint::new_unchecked(summary);
        if missing != Some(sequence_number) {
            checkpoint_store
                .insert_verified_checkpoint(&checkpoint)
                .unwrap();
            checkpoint_store
                .insert_checkpoint_contents(&checkpoint, contents.clone())
                .unwrap();
        }
        last = Some(checkpoint);
    }
    checkpoint_store
        .update_highest_executed_checkpoint(&last.unwrap())
        .unwrap();
}

/// Opens a store whose watermark is at checkpoint 2 on a node that executed
/// checkpoints up to 5, as after a power loss that lost the index commits of
/// checkpoints 3 to 5. Returns whether the store kept the row it held, and
/// its watermark.
async fn open_after_lost_index_commits(missing: Option<u64>) -> (bool, Option<u64>) {
    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    store_empty_checkpoints(&checkpoint_store, 0..=5, missing);
    let owner = iota_types::base_types::dbg_addr(1);
    let object = Object::with_id_owner_for_testing(ObjectId::random(), owner);
    let (key, info) = OwnerIndexKey::for_object(owner, &object).unwrap();
    {
        let index_store = open_index_store(index_dir.clone());
        index_store.tables.seed_meta(&groups).unwrap();
        index_store.tables.owner.insert(&key, &info).unwrap();
        index_store.tables.watermark.insert(&(), &2).unwrap();
        close_index_store(index_store).await;
    }

    let authority_store = open_authority_store(&dir.path().join("store"));
    let index_store = RpcIndexesStore::new(
        index_dir,
        None,
        &Registry::default(),
        groups,
        Some(128),
        None,
        &authority_store,
        &checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    (
        index_store.tables.owner.get(&key).unwrap().is_some(),
        index_store.tables.watermark.get(&()).unwrap(),
    )
}

/// The checkpoints executed past the index watermark are indexed again at
/// open, keeping the store.
#[tokio::test]
async fn lost_index_commits_are_indexed_again_at_open() {
    let (kept, watermark) = open_after_lost_index_commits(None).await;
    assert!(kept, "the store must be kept, not rebuilt");
    assert_eq!(watermark, Some(5));
}

/// A store whose lost checkpoints cannot be indexed again, their data being
/// gone, is rebuilt.
#[tokio::test]
async fn lost_index_commits_without_their_data_rebuild_the_store() {
    let (kept, _) = open_after_lost_index_commits(Some(4)).await;
    assert!(!kept, "the store must be rebuilt");
}

/// A store whose watermark is ahead of the checkpoints the checkpoint store
/// holds, as after a power loss that kept the index commit but lost the
/// checkpoint write, is kept rather than rebuilt; replaying the
/// checkpoints it already holds raises the transaction total again.
#[tokio::test]
async fn a_watermark_ahead_of_the_checkpoint_store_keeps_the_index() {
    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    let address = TestCheckpointDataBuilder::derive_address(1);
    let checkpoint = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .create_coin_object(0, 1, 100, TypeTag::from(StructTag::new_gas()))
        .finish_transaction()
        .build_checkpoint();
    {
        let index_store = open_index_store(index_dir.clone());
        index_store.tables.seed_meta(&groups).unwrap();
        index_checkpoint_for_testing(&index_store, &checkpoint);
        index_store.tables.watermark.insert(&(), &5).unwrap();
        close_index_store(index_store).await;
    }

    let authority_store = open_authority_store(&dir.path().join("store"));
    let index_store = RpcIndexesStore::new(
        index_dir,
        None,
        &Registry::default(),
        groups,
        Some(128),
        None,
        &authority_store,
        &checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();

    assert_eq!(index_store.tables.watermark.get(&()).unwrap(), Some(5));
    assert_eq!(
        index_store
            .get_balance(address, TypeTag::from(StructTag::new_gas()))
            .unwrap()
            .balance,
        100,
        "the live state indexed before the power loss is kept"
    );
    assert_eq!(index_store.next_sequence_number(), 0);

    index_store.index_checkpoint(&checkpoint).unwrap();
    assert_eq!(
        index_store.next_sequence_number(),
        checkpoint.checkpoint_summary.network_total_transactions
    );
}

/// A scan of one history table stops at its own tag instead of running into
/// a table sharing its column family.
#[tokio::test]
async fn history_tables_do_not_bleed_across_tags() {
    let tmp_dir = iota_common::tempdir();
    let index_store = open_index_store(tmp_dir.path().to_path_buf());
    let bucket = index_store.ensure_history_bucket(0).unwrap();

    let digest = TransactionDigest::random();
    let mut batch = index_store.tables.meta.batch();
    batch
        .insert_batch_tagged(&bucket.tx_order, [(7u64, digest)])
        .unwrap();
    batch
        .insert_batch_tagged(&bucket.txs_seq, [(digest, 7u64)])
        .unwrap();
    batch.write().unwrap();

    let rows: Vec<_> = bucket
        .tx_order
        .safe_range_iter(u64::MIN..=u64::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(7, digest)]);
    let rows: Vec<_> = bucket
        .tx_order
        .safe_range_iter_reversed(u64::MIN..=u64::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(7, digest)]);
    let rows: Vec<_> = bucket
        .txs_seq
        .safe_range_iter_reversed(TransactionDigest::ZERO..=[0xff; 32].into())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(digest, 7)]);
}

/// A read error in the rebuild check propagates instead of deciding to wipe
/// or to adopt.
#[tokio::test]
async fn rebuild_predicate_propagates_read_errors() {
    let dir = iota_common::tempdir();
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);
    let checkpoint_store = CheckpointStore::new(&dir.path().join("checkpoints"));
    let index_store = open_index_store(dir.path().join("meta-error"));
    index_store.tables.meta.db.drop_cf("meta").unwrap();
    assert!(
        index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .is_err()
    );

    // Without a watermark, the check reads the owner index.
    let index_store = open_index_store(dir.path().join("owner-index-error"));
    index_store.tables.seed_meta(&groups).unwrap();
    index_store.tables.meta.db.drop_cf("owner").unwrap();
    assert!(
        index_store
            .tables
            .needs_to_do_initialization(&checkpoint_store, &groups)
            .is_err()
    );
}

/// Leftover files under the index directory are cleared before a
/// bulk-ingestion open instead of failing the recovery.
#[tokio::test]
async fn bulk_ingestion_open_clears_leftover_files() {
    let dir = iota_common::tempdir();
    let index_dir = dir.path().join(super::schema::RPC_INDEXES_DIR);
    std::fs::create_dir_all(&index_dir).unwrap();
    std::fs::write(index_dir.join("stray"), b"leftover").unwrap();

    let (tables, _) = super::IndexStoreTables::open_for_bulk_ingestion(index_dir.clone());
    assert_eq!(tables.meta.get(&()).unwrap(), None);
    assert!(!index_dir.join("stray").exists());
}

/// An owner page starts after the cursor's object, even when the cursor's
/// own row is gone.
#[tokio::test]
async fn owner_objects_page_excludes_only_the_cursor() {
    let tmp_dir = iota_common::tempdir();
    let index_store = open_index_store(tmp_dir.path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);

    let rows = |cursor: Option<OwnedObjectCursor>| {
        index_store
            .owner_objects(owner, cursor.as_ref(), 10, None, &object_store)
            .unwrap()
    };
    let ids = |rows: &[(ObjectInfo, OwnedObjectCursor)]| -> Vec<ObjectId> {
        rows.iter().map(|(info, _)| info.object_id).collect()
    };

    let all_rows = rows(None);
    let all = ids(&all_rows);
    assert_eq!(all.len(), 4);
    let first_cursor = all_rows[0].1;
    assert_eq!(ids(&rows(Some(first_cursor))), all[1..]);

    let cursor_object = object_store.get(&all[0]).unwrap();
    let (cursor_key, _) = OwnerIndexKey::for_object(owner, cursor_object).unwrap();
    let table = &index_store.tables.owner;
    let mut batch = table.batch();
    batch.delete_batch(table, [cursor_key]).unwrap();
    batch.write().unwrap();

    assert_eq!(
        ids(&rows(Some(first_cursor))),
        all[1..],
        "the objects after the cursor must not be lost with the cursor's row"
    );
}

/// Paging one field at a time while removing each field right after it is
/// read visits every field of the parent once, in listing order.
#[tokio::test]
async fn dynamic_field_walk_returns_each_field_once() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let parent = ObjectId::random();
    let field_ids = seed_dynamic_fields(&index_store, parent);
    let other_parent = ObjectId::random();
    let other_field_ids = seed_dynamic_fields(&index_store, other_parent);

    let remove = |id: ObjectId| {
        let table = &index_store.tables.dynamic_field;
        let mut batch = table.batch();
        batch
            .delete_batch(table, [DynamicFieldKey::new(parent, id)])
            .unwrap();
        batch.write().unwrap();
    };

    let mut walked = Vec::new();
    let mut cursor = None;
    let mut finished = false;
    for _ in 0..field_ids.len() + 2 {
        let Some(&id) = dynamic_field_page(&index_store, parent, cursor).first() else {
            finished = true;
            break;
        };
        walked.push(id);
        cursor = Some(id);
        remove(id);
    }
    assert!(
        finished,
        "the cursor stopped advancing: more than {} pages for {} fields",
        field_ids.len() + 2,
        field_ids.len(),
    );
    assert_eq!(
        walked, field_ids,
        "the walk must return every field exactly once, in listing order, \
         even though each row vanishes right after being read",
    );
    assert!(
        other_field_ids.iter().all(|id| !walked.contains(id)),
        "another parent's fields must not leak into the walk",
    );
}

/// The same walk over the owner listing, removing each index row but not
/// its object.
///
/// If this test fails, do not simply adjust it to the new behavior: every
/// reader of this index derives its next cursor from an exclusive resume.
/// Revisit all callers of `owner_iter` first.
#[tokio::test]
async fn owner_objects_walk_returns_each_object_once() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let other_owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);
    seed_owner_objects_of_two_types(&index_store, &mut object_store, other_owner);

    let page = |cursor: Option<&OwnedObjectCursor>| -> Vec<(ObjectId, OwnedObjectCursor)> {
        index_store
            .owner_objects(owner, cursor, 10, None, &object_store)
            .unwrap()
            .into_iter()
            .map(|(info, cursor)| (info.object_id, cursor))
            .collect()
    };
    let remove_row = |id: ObjectId| {
        let (key, _) = OwnerIndexKey::for_object(owner, object_store.get(&id).unwrap()).unwrap();
        let table = &index_store.tables.owner;
        let mut batch = table.batch();
        batch.delete_batch(table, [key]).unwrap();
        batch.write().unwrap();
    };

    let listing: Vec<_> = page(None).into_iter().map(|(id, _)| id).collect();
    assert_eq!(listing.len(), 4);

    let mut walked = Vec::new();
    let mut cursor: Option<OwnedObjectCursor> = None;
    let mut finished = false;
    for _ in 0..listing.len() + 2 {
        let Some((id, next_cursor)) = page(cursor.as_ref()).into_iter().next() else {
            finished = true;
            break;
        };
        walked.push(id);
        cursor = Some(next_cursor);
        remove_row(id);
    }
    assert!(finished, "the cursor stopped advancing");
    assert_eq!(
        walked, listing,
        "the walk must return every object exactly once, in listing order",
    );
    let unique: BTreeSet<_> = walked.iter().copied().collect();
    assert_eq!(
        unique.len(),
        walked.len(),
        "every object must be returned exactly once",
    );
    assert!(
        page(None).is_empty(),
        "the walk must have consumed the whole listing",
    );
}

/// The same walk over the gRPC listing behind `ListOwnedObjects`.
#[tokio::test]
async fn account_owned_objects_walk_returns_each_row_once() {
    use iota_node_storage::GrpcIndexes;

    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let other_owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);
    seed_owner_objects_of_two_types(&index_store, &mut object_store, other_owner);

    let listing: Vec<_> = index_store
        .account_owned_objects_info_iter(owner, None, None)
        .unwrap()
        .map(|item| item.unwrap().0.object_id)
        .collect();
    assert_eq!(listing.len(), 4);

    let mut walked = Vec::new();
    let mut cursor = None;
    let mut finished = false;
    for _ in 0..listing.len() + 2 {
        let item = index_store
            .account_owned_objects_info_iter(owner, cursor.as_ref(), None)
            .unwrap()
            .next()
            .transpose()
            .unwrap();
        let Some((info, next_cursor)) = item else {
            finished = true;
            break;
        };
        let id = info.object_id;
        walked.push(id);
        cursor = Some(next_cursor);

        let (key, _) = OwnerIndexKey::for_object(owner, object_store.get(&id).unwrap()).unwrap();
        let table = &index_store.tables.owner;
        let mut batch = table.batch();
        batch.delete_batch(table, [key]).unwrap();
        batch.write().unwrap();
    }
    assert!(finished, "the cursor stopped advancing");
    assert_eq!(
        walked, listing,
        "the walk must return every row exactly once, in listing order",
    );
}
/// A checkpoint re-indexed after an unclean stop, with only some of its
/// digest rows written, gives every transaction the number it had the first
/// time.
#[tokio::test]
async fn a_partial_replay_reassigns_the_same_sequence_numbers() {
    let tmp_dir = iota_common::tempdir();
    let index_store = open_index_store(tmp_dir.path().to_path_buf());

    let mut builder = TestCheckpointDataBuilder::new(0).with_epoch(0);
    for sender in 0..3 {
        builder = builder.start_transaction(sender).finish_transaction();
    }
    let checkpoint = builder.build_checkpoint();
    let digests: Vec<_> = checkpoint
        .transactions
        .iter()
        .map(|tx| *tx.effects.transaction_digest())
        .collect();

    index_checkpoint_for_testing(&index_store, &checkpoint);
    let first_run: Vec<_> = digests
        .iter()
        .map(|digest| index_store.lookup_digest(digest).unwrap())
        .collect();
    assert!(first_run.iter().all(Option::is_some));

    let bucket = index_store.ensure_history_bucket(0).unwrap();
    let mut batch = index_store.tables.meta.batch();
    batch
        .delete_batch_tagged(&bucket.txs_seq, [digests[0], digests[2]])
        .unwrap();
    batch.write().unwrap();

    index_checkpoint_for_testing(&index_store, &checkpoint);
    let replayed: Vec<_> = digests
        .iter()
        .map(|digest| index_store.lookup_digest(digest).unwrap())
        .collect();
    assert_eq!(
        replayed, first_run,
        "a replay must not renumber the transactions it re-indexes",
    );
}

/// Retention counts historic epochs on top of the current one: `N` keeps the
/// current epoch and the `N` epochs before it.
#[tokio::test]
async fn retention_keeps_the_configured_historic_epochs() {
    for (epochs_to_retain, earliest_retained) in [(0, 3), (1, 2), (2, 1)] {
        let path = iota_common::tempdir();
        let store = open_index_store_with_retention(path.path(), Some(epochs_to_retain));

        for epoch in 0..4 {
            store.ensure_history_bucket(epoch).unwrap();
        }
        assert_eq!(
            prune_at_newest_epoch(&store).unwrap(),
            Some(earliest_retained)
        );
        assert_eq!(store.history.earliest_retained(), earliest_retained);
    }
}

/// Pruning never drops the newest epoch's bucket, which checkpoint ingest
/// reads to skip already-indexed transactions.
#[tokio::test]
async fn pruning_keeps_the_newest_bucket_whatever_the_retention() {
    let path = iota_common::tempdir();
    let store = open_index_store_with_retention(path.path(), Some(0));

    for epoch in 0..3 {
        store.ensure_history_bucket(epoch).unwrap();
    }
    assert_eq!(prune_at_newest_epoch(&store).unwrap(), Some(2));
    assert_eq!(store.history.newest_epoch(), Some(2));

    let mut builder = TestCheckpointDataBuilder::new(0)
        .with_epoch(2)
        .start_transaction(0)
        .create_coin_object(0, 1, 100, TypeTag::from(StructTag::new_gas()))
        .finish_transaction();
    let checkpoint = builder.build_checkpoint();
    let digest = *checkpoint.transactions[0].effects.transaction_digest();
    index_checkpoint_for_testing(&store, &checkpoint);
    assert!(store.lookup_digest(&digest).unwrap().is_some());
}

/// A query that races the expiry of a history bucket answers without that
/// bucket's rows instead of failing.
#[tokio::test]
async fn a_query_of_a_dropped_bucket_skips_its_rows() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    seed_history_buckets(&index_store, 2);
    let dropped_digest = TransactionDigest::random();
    let bucket = index_store.ensure_history_bucket(0).unwrap();
    let mut batch = index_store.tables.meta.batch();
    batch
        .insert_batch_tagged(&bucket.txs_seq, [(dropped_digest, 0)])
        .unwrap();
    batch.write().unwrap();
    drop(bucket);

    index_store
        .tables
        .meta
        .db
        .drop_cf(&super::history_cf_name(0))
        .unwrap();

    assert_eq!(index_store.lookup_digest(&dropped_digest).unwrap(), None);
    assert_eq!(
        index_store
            .get_transactions(None, None, None, false)
            .unwrap()
            .len(),
        1
    );
}

/// Counts the objects read through it.
struct CountingObjectStore<'a> {
    inner: &'a BTreeMap<ObjectId, Object>,
    reads: std::cell::Cell<usize>,
}

impl iota_types::storage::ObjectStore for CountingObjectStore<'_> {
    fn try_get_object(
        &self,
        object_id: &ObjectId,
    ) -> iota_types::storage::error::Result<Option<Object>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.try_get_object(object_id)
    }

    fn try_get_object_by_key(
        &self,
        object_id: &ObjectId,
        version: Version,
    ) -> iota_types::storage::error::Result<Option<Object>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.try_get_object_by_key(object_id, version)
    }
}

/// A filter the owner index cannot narrow its scan by is still decided on the
/// index rows, so only the objects it keeps are read.
#[tokio::test]
async fn a_filter_on_owned_objects_reads_only_the_objects_it_keeps() {
    let index_store = open_index_store(iota_common::tempdir().path().to_path_buf());
    let owner = Address::random();
    let mut object_store = BTreeMap::new();
    seed_owner_objects_of_two_types(&index_store, &mut object_store, owner);
    let wanted = *object_store.keys().next().unwrap();
    let store = CountingObjectStore {
        inner: &object_store,
        reads: Default::default(),
    };

    let page = index_store
        .owner_objects(
            owner,
            None,
            10,
            Some(IotaObjectDataFilter::ObjectId(wanted)),
            &store,
        )
        .unwrap();

    assert_eq!(
        page.iter()
            .map(|(info, _)| info.object_id)
            .collect::<Vec<_>>(),
        vec![wanted]
    );
    assert_eq!(store.reads.get(), 1, "only the kept object may be read");
}

/// A cursor below the type filter's range, which a client can forge, starts
/// the scan at the range rather than at the cursor, so the scan never walks
/// the owner's rows of other types. A cursor inside the range resumes after
/// itself.
#[test]
fn a_cursor_below_the_type_filter_starts_at_the_filters_range() {
    use std::ops::Bound;

    let owner = Address::random();
    let coin = StructTag::new_coin(TypeTag::U64);
    let filter = OwnerTypeFilter::from_struct_tag(Some(&coin));
    let (Bound::Included(range_start), _) = owner_bounds(owner, None, &filter) else {
        panic!("a scan without a cursor starts at the filter's range");
    };

    let forged = OwnerIndexKey {
        owner,
        object_type_identifier: 0,
        object_type_params: 0,
        inverted_balance: None,
        object_id: ObjectId::ZERO,
    };
    assert_eq!(
        owner_bounds(owner, Some(&forged), &filter).0,
        Bound::Included(range_start)
    );

    let inside = OwnerIndexKey {
        inverted_balance: Some(!5),
        object_id: ObjectId::random(),
        ..range_start
    };
    assert_eq!(
        owner_bounds(owner, Some(&inside), &filter).0,
        Bound::Excluded(inside)
    );
}

/// A store maintaining only the JSON-RPC group keeps the coin table too, and
/// finds a coin's metadata, treasury cap and coin manager objects through it,
/// so the lookup does not depend on the publish transaction being retained.
#[tokio::test]
async fn a_json_rpc_store_finds_coin_objects_in_the_coin_table() {
    let dir = iota_common::tempdir();
    let json_rpc_only = BTreeSet::from([IndexGroup::JsonRpc]);
    let index_store = RpcIndexesStore::new_without_init(
        dir.path().join(super::schema::RPC_INDEXES_DIR),
        None,
        json_rpc_only.clone(),
    );
    index_store.tables.seed_meta(&json_rpc_only).unwrap();

    let gas = TypeTag::from(StructTag::new_gas());
    let mut checkpoint = TestCheckpointDataBuilder::new(0)
        .start_transaction(0)
        .create_coin_object(0, 1, 100, gas.clone())
        .create_coin_object(1, 1, 1, gas.clone())
        .create_coin_object(2, 1, 1, gas)
        .finish_transaction()
        .build_checkpoint();
    let metadata_id = replace_created_object_type(
        &mut checkpoint,
        0,
        "0x2::coin::CoinMetadata<0x2::iota::IOTA>".parse().unwrap(),
    );
    let treasury_id = replace_created_object_type(
        &mut checkpoint,
        1,
        "0x2::coin::TreasuryCap<0x2::iota::IOTA>".parse().unwrap(),
    );
    let manager_id = replace_created_object_type(
        &mut checkpoint,
        2,
        "0x2::coin_manager::CoinManager<0x2::iota::IOTA>"
            .parse()
            .unwrap(),
    );
    index_checkpoint_for_testing(&index_store, &checkpoint);

    let find = |object_type: &str| {
        index_store
            .find_coin_object_id(&object_type.parse().unwrap())
            .unwrap()
    };
    assert_eq!(
        find("0x2::coin::CoinMetadata<0x2::iota::IOTA>"),
        Some(metadata_id)
    );
    assert_eq!(
        find("0x2::coin::TreasuryCap<0x2::iota::IOTA>"),
        Some(treasury_id)
    );
    assert_eq!(
        find("0x2::coin_manager::CoinManager<0x2::iota::IOTA>"),
        Some(manager_id)
    );
    assert_eq!(find("0x2::coin::Coin<0x2::iota::IOTA>"), None);
    assert_eq!(
        find(&format!(
            "0x2::coin::CoinMetadata<{}::m::C>",
            ObjectId::random()
        )),
        None
    );
}

/// A random Ed25519 public key, as a Move `PublicKey`.
fn ed25519_move_public_key(rng: &mut rand::rngs::StdRng) -> PublicKey {
    use iota_sdk_crypto::{ed25519::Ed25519PrivateKey, simple::SimpleKeypair};

    PublicKey::from(SimpleKeypair::from(Ed25519PrivateKey::random_with(rng)).public_key())
}

/// A `Field<PublicKeyFieldName, PublicKey>` object holding `key`, attached to
/// `account`.
fn account_key_field_object(
    account: ObjectId,
    field_id: ObjectId,
    version: Version,
    key: &PublicKey,
) -> Object {
    let mut contents = field_id.into_bytes().to_vec();
    contents.extend(bcs::to_bytes(&PublicKeyFieldName::default()).unwrap());
    contents.extend(bcs::to_bytes(key).unwrap());
    Object::new_move(
        MoveStruct::new_from_execution_with_limit(
            StructTag::new_dynamic_field(
                StructTag::new_public_key_field_name(),
                StructTag::new(
                    Address::FRAMEWORK,
                    Identifier::from_static("public_key"),
                    Identifier::from_static("PublicKey"),
                    Vec::new(),
                ),
            ),
            version,
            contents,
            512,
        )
        .unwrap(),
        Owner::Object(account),
        TransactionDigest::ZERO,
    )
}

fn smart_account_type() -> StructTag {
    "0x2::smart_account::SmartAccount".parse().unwrap()
}

/// Replaces the object with the id of `object_idx` in the input objects
/// (`inputs`) or the output objects of `checkpoint`'s transactions with
/// `make(object)`, keeping its id and version.
fn replace_object(
    checkpoint: &mut CheckpointData,
    object_idx: u64,
    inputs: bool,
    make: impl Fn(&Object) -> Object,
) {
    let object_id = TestCheckpointDataBuilder::derive_object_id(object_idx);
    let mut replaced = false;
    for tx in &mut checkpoint.transactions {
        let objects = if inputs {
            &mut tx.input_objects
        } else {
            &mut tx.output_objects
        };
        for object in objects.iter_mut().filter(|object| object.id() == object_id) {
            *object = make(object);
            replaced = true;
        }
    }
    assert!(replaced, "the checkpoint has no object {object_idx}");
}

/// Makes `object` a `SmartAccount`, keeping its id, version and owner.
fn as_smart_account(object: &Object) -> Object {
    as_typed_object(object, smart_account_type())
}

/// Makes `object` an object of `object_type`, keeping its id, version and owner.
fn as_typed_object(object: &Object, object_type: StructTag) -> Object {
    Object::new_move(
        MoveStruct::new_from_execution_with_limit(
            object_type,
            object.version(),
            object.id().into_bytes().to_vec(),
            256,
        )
        .unwrap(),
        object.owner,
        object.previous_transaction,
    )
}

/// Makes `object` the key field of `account` holding `key`, keeping its id and
/// version.
fn as_key_field(object: &Object, account: ObjectId, key: &PublicKey) -> Object {
    account_key_field_object(account, object.id(), object.version(), key)
}

/// The accounts `key` is attached to, in the order the index lists them.
fn accounts_of_key(
    index_store: &RpcIndexesStore,
    key: &PublicKey,
    cursor: Option<ObjectId>,
) -> Vec<ObjectId> {
    index_store
        .account_key_iter_by_id(account_key_id(key), cursor)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Builds the next checkpoint: one transaction that creates account
/// `account_idx` of `account_type` and its key field `field_idx` holding `key`.
fn checkpoint_attaching_key(
    builder: TestCheckpointDataBuilder,
    account_idx: u64,
    account_type: StructTag,
    field_idx: u64,
    key: &PublicKey,
) -> (TestCheckpointDataBuilder, CheckpointData) {
    let account = TestCheckpointDataBuilder::derive_object_id(account_idx);
    let mut builder = builder
        .start_transaction(0)
        .create_owned_object(account_idx)
        .create_owned_object(field_idx)
        .finish_transaction();
    let mut checkpoint = builder.build_checkpoint();
    replace_object(&mut checkpoint, account_idx, false, |object| {
        as_typed_object(object, account_type.clone())
    });
    replace_object(&mut checkpoint, field_idx, false, |object| {
        as_key_field(object, account, key)
    });
    (builder, checkpoint)
}

/// Attaching, rotating and detaching the key of a `SmartAccount` insert,
/// replace and delete its row.
#[tokio::test]
async fn account_key_follows_attach_rotate_detach() {
    use rand::SeedableRng;

    let dir = iota_common::tempdir();
    let index_store = open_index_store(dir.path().to_path_buf());
    let mut rng = rand::rngs::StdRng::seed_from_u64(1);
    let key = ed25519_move_public_key(&mut rng);
    let rotated_key = ed25519_move_public_key(&mut rng);
    let account = TestCheckpointDataBuilder::derive_object_id(0);

    // Attach.
    let (builder, checkpoint) = checkpoint_attaching_key(
        TestCheckpointDataBuilder::new(0),
        0,
        smart_account_type(),
        1,
        &key,
    );
    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(accounts_of_key(&index_store, &key, None), vec![account]);

    // A JSON-RPC-only store maintains the shared account_key table too.
    let jsonrpc_dir = iota_common::tempdir();
    let jsonrpc_store = RpcIndexesStore::new_without_init(
        jsonrpc_dir.path().to_path_buf(),
        None,
        BTreeSet::from([IndexGroup::JsonRpc]),
    );
    index_checkpoint_for_testing(&jsonrpc_store, &checkpoint);
    assert_eq!(
        accounts_of_key(&jsonrpc_store, &key, None),
        vec![account],
        "a JSON-RPC-only store maintains the shared account_key table"
    );

    // Rotate: the account and its key field are both written.
    let mut builder = builder
        .start_transaction(0)
        .mutate_owned_object(0)
        .mutate_owned_object(1)
        .finish_transaction();
    let mut checkpoint = builder.build_checkpoint();
    replace_object(&mut checkpoint, 0, true, as_smart_account);
    replace_object(&mut checkpoint, 0, false, as_smart_account);
    replace_object(&mut checkpoint, 1, true, |object| {
        as_key_field(object, account, &key)
    });
    replace_object(&mut checkpoint, 1, false, |object| {
        as_key_field(object, account, &rotated_key)
    });
    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(accounts_of_key(&index_store, &key, None), vec![]);
    assert_eq!(
        accounts_of_key(&index_store, &rotated_key, None),
        vec![account]
    );

    // Detach.
    let mut builder = builder
        .start_transaction(0)
        .mutate_owned_object(0)
        .delete_object(1)
        .finish_transaction();
    let mut checkpoint = builder.build_checkpoint();
    replace_object(&mut checkpoint, 0, true, as_smart_account);
    replace_object(&mut checkpoint, 0, false, as_smart_account);
    replace_object(&mut checkpoint, 1, true, |object| {
        as_key_field(object, account, &rotated_key)
    });
    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(accounts_of_key(&index_store, &key, None), vec![]);
    assert_eq!(accounts_of_key(&index_store, &rotated_key, None), vec![]);
    assert_eq!(
        index_store.tables.account_key_backfilled.get(&()).unwrap(),
        Some(2),
        "each indexed checkpoint must advance the marker of a current table"
    );
}

/// A key field under an object that is not a `SmartAccount` gets no row, and
/// its later detach leaves the table unchanged.
#[tokio::test]
async fn key_field_under_other_parent_is_not_indexed() {
    use rand::SeedableRng;

    let dir = iota_common::tempdir();
    let index_store = open_index_store(dir.path().to_path_buf());
    let mut rng = rand::rngs::StdRng::seed_from_u64(2);
    let key = ed25519_move_public_key(&mut rng);
    let account = TestCheckpointDataBuilder::derive_object_id(0);
    let other_type: StructTag = "0x42::custom::Account".parse().unwrap();

    let (builder, checkpoint) = checkpoint_attaching_key(
        TestCheckpointDataBuilder::new(0),
        0,
        other_type.clone(),
        1,
        &key,
    );
    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(accounts_of_key(&index_store, &key, None), vec![]);

    let mut builder = builder
        .start_transaction(0)
        .mutate_owned_object(0)
        .delete_object(1)
        .finish_transaction();
    let mut checkpoint = builder.build_checkpoint();
    replace_object(&mut checkpoint, 0, true, |object| {
        as_typed_object(object, other_type.clone())
    });
    replace_object(&mut checkpoint, 0, false, |object| {
        as_typed_object(object, other_type.clone())
    });
    replace_object(&mut checkpoint, 1, true, |object| {
        as_key_field(object, account, &key)
    });
    index_checkpoint_for_testing(&index_store, &checkpoint);
    assert_eq!(accounts_of_key(&index_store, &key, None), vec![]);
}

/// One key on two accounts lists both, in object-id order, and a page resumes
/// after the cursor.
#[tokio::test]
async fn one_key_lists_every_account_from_the_cursor() {
    use rand::SeedableRng;

    let dir = iota_common::tempdir();
    let index_store = open_index_store(dir.path().to_path_buf());
    let mut rng = rand::rngs::StdRng::seed_from_u64(3);
    let key = ed25519_move_public_key(&mut rng);

    let (builder, checkpoint) = checkpoint_attaching_key(
        TestCheckpointDataBuilder::new(0),
        0,
        smart_account_type(),
        1,
        &key,
    );
    index_checkpoint_for_testing(&index_store, &checkpoint);
    let (_, checkpoint) = checkpoint_attaching_key(builder, 2, smart_account_type(), 3, &key);
    index_checkpoint_for_testing(&index_store, &checkpoint);

    let mut accounts = vec![
        TestCheckpointDataBuilder::derive_object_id(0),
        TestCheckpointDataBuilder::derive_object_id(2),
    ];
    accounts.sort();
    assert_eq!(accounts_of_key(&index_store, &key, None), accounts);
    assert_eq!(
        accounts_of_key(&index_store, &key, Some(accounts[0])),
        vec![accounts[1]]
    );
}

// Public key bytes shared with the indexer's `key_id` tests
// (`iota-indexer/src/models/smart_account_keys.rs`), so the two implementations
// of the key id are pinned to the same values across all five schemes. A key
// field written by a node and read by the indexer must land under the same id.
const ED25519_PK_HEX: &str = "cc62332e34bb2d5cd69f60efbb2a36cb916c7eb458301ea36636c4dbb012bd88";
const SECP256K1_PK_HEX: &str = "02337cca2171fdbfcfd657fa59881f46269f1e590b5ffab6023686c7ad2ecc2c1c";
const SECP256R1_PK_HEX: &str = "0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a";

/// The hex-encoded [`account_key_id`] of the key with raw bytes `raw_hex` under
/// `scheme`.
fn account_key_id_hex(scheme: iota_sdk_types::SignatureScheme, raw_hex: &str) -> String {
    use fastcrypto::encoding::{Encoding, Hex};
    let key = PublicKey::new_unchecked(scheme, Hex::decode(raw_hex).unwrap());
    Hex::encode(account_key_id(&key))
}

#[test]
fn account_key_id_ed25519() {
    assert_eq!(
        account_key_id_hex(iota_sdk_types::SignatureScheme::Ed25519, ED25519_PK_HEX),
        "43541042c153e0e498a08a8db868f1614c9366694fa730bd8a07fc5d7c931f0d"
    );
}

#[test]
fn account_key_id_secp256k1() {
    assert_eq!(
        account_key_id_hex(iota_sdk_types::SignatureScheme::Secp256k1, SECP256K1_PK_HEX),
        "2fecbdf2652b089c64d127158d388621fdbbd156533fbcca5a0082aa0d2939fa"
    );
}

#[test]
fn account_key_id_secp256r1() {
    assert_eq!(
        account_key_id_hex(iota_sdk_types::SignatureScheme::Secp256r1, SECP256R1_PK_HEX),
        "318f591092f10b67a81963954fb9539ea3919444417726be4e1b95ce44fe2fc0"
    );
}

#[test]
fn account_key_id_passkey() {
    assert_eq!(
        account_key_id_hex(
            iota_sdk_types::SignatureScheme::PasskeyAuthenticator,
            SECP256R1_PK_HEX
        ),
        "a2f90cd2552d45ab5ba157dacf19597e2018108c6a80e4d7a4a5680d1542a7e8"
    );
}

#[test]
fn account_key_id_multisig() {
    use fastcrypto::encoding::{Encoding, Hex};
    use iota_sdk_crypto::{secp256k1::Secp256k1PrivateKey, secp256r1::Secp256r1PrivateKey};
    use iota_sdk_types::crypto::{MultisigCommittee, MultisigMember};
    use rand::{SeedableRng, rngs::StdRng};

    let mut rng = StdRng::from_seed([0; 32]);
    let secp256k1_member = Secp256k1PrivateKey::random_with(&mut rng);
    let secp256r1_member = Secp256r1PrivateKey::random_with(&mut rng);
    let committee = MultisigCommittee::new(
        vec![
            MultisigMember::new(secp256k1_member.public_key(), 1),
            MultisigMember::new(secp256r1_member.public_key(), 1),
        ],
        1,
    )
    .unwrap();
    let key = PublicKey::new_multisig(&committee).unwrap();
    assert_eq!(
        Hex::encode(account_key_id(&key)),
        "7fb2f7fa92b6253f80e47fb799de337c124d0ce2032d3a4118fd99970f337052"
    );
}

/// The scheme flag is hashed, so two schemes over the same raw bytes get
/// different ids (secp256r1 and passkey share a key encoding).
#[test]
fn account_key_id_differs_between_schemes_of_the_same_bytes() {
    assert_ne!(
        account_key_id_hex(iota_sdk_types::SignatureScheme::Secp256r1, SECP256R1_PK_HEX),
        account_key_id_hex(
            iota_sdk_types::SignatureScheme::PasskeyAuthenticator,
            SECP256R1_PK_HEX
        )
    );
}

/// A rebuild and a restore seed the `account_key` rows of `SmartAccount`s from
/// the live object set, also when the key field and its account land in
/// different partitions, and skip a key field under another type.
#[tokio::test]
async fn live_scan_seeds_account_keys() {
    use rand::SeedableRng;

    let dir = iota_common::tempdir();
    let mut rng = rand::rngs::StdRng::seed_from_u64(5);
    let key = ed25519_move_public_key(&mut rng);
    let owner = iota_types::base_types::dbg_addr(1);
    let smart_account = typed_object_for_testing(smart_account_type(), Owner::Address(owner));
    let other_account = typed_object_for_testing(
        "0x42::custom::Account".parse().unwrap(),
        Owner::Address(owner),
    );
    let smart_account_field = account_key_field_object(
        smart_account.id(),
        ObjectId::random(),
        Version::MIN_VALID_INCL,
        &key,
    );
    let other_account_field = account_key_field_object(
        other_account.id(),
        ObjectId::random(),
        Version::MIN_VALID_INCL,
        &key,
    );
    // For the restore, the fields come before their accounts, each in a
    // partition of its own.
    let objects = [
        smart_account_field,
        other_account_field,
        smart_account.clone(),
        other_account,
    ];
    let groups = BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]);

    let restored_dir = dir.path().join("restored");
    let restorer =
        RpcIndexesRestorer::open(restored_dir.clone(), groups.clone(), NonZeroUsize::MIN).unwrap();
    for object in &objects {
        let mut partition = restorer.partition_indexer();
        partition.index_object(object).unwrap();
        partition.finish().unwrap();
    }
    restorer
        .finalize(0, &InMemoryStorage::new(objects.to_vec()))
        .await
        .unwrap();
    let restored = open_index_store(restored_dir);

    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(&objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let rebuilt = RpcIndexesStore::new(
        dir.path().join("rebuilt"),
        None,
        &Registry::default(),
        groups,
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    rebuilt.wait_for_history_backfill_for_testing().await;

    for store in [&restored, &*rebuilt] {
        assert_eq!(
            accounts_of_key(store, &key, None),
            vec![smart_account.id()],
            "only the SmartAccount's key must be seeded"
        );
        assert!(
            store
                .tables
                .account_key_backfilled
                .get(&())
                .unwrap()
                .is_some(),
            "a store seeded by the live scan must not run the backfill from the live set"
        );
    }
}

/// A JSON-RPC-only store seeds `account_key` from the live object set: on its
/// first start, and again on a startup backfill after the table was cleared.
#[tokio::test]
async fn json_rpc_store_seeds_account_keys_from_the_live_set() {
    use rand::SeedableRng;

    let dir = iota_common::tempdir();
    let key = ed25519_move_public_key(&mut rand::rngs::StdRng::seed_from_u64(10));
    let (account, field, row) = live_smart_account_with_key(&key);
    let (authority_state, store) = open_store_over_live_objects(
        dir.path(),
        &[account, field],
        BTreeSet::from([IndexGroup::JsonRpc]),
    )
    .await;
    assert_eq!(
        accounts_of_key(&store, &key, None),
        vec![row.account_id],
        "the live object scan of the first start seeds the table"
    );

    store.tables.account_key.remove(&row).unwrap();
    store.tables.account_key_backfilled.remove(&()).unwrap();
    store
        .backfill_from_live_set(
            &authority_state.database_for_testing(),
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert_eq!(accounts_of_key(&store, &key, None), vec![row.account_id]);
    assert_eq!(
        store.tables.account_key_backfilled.get(&()).unwrap(),
        Some(0)
    );
}

/// Opens an RPC index store serving `groups` over an authority store whose
/// genesis holds `objects`, built by the live object scan, as a node's first
/// start does.
async fn open_store_over_live_objects(
    dir: &std::path::Path,
    objects: &[Object],
    groups: BTreeSet<IndexGroup>,
) -> (
    std::sync::Arc<crate::authority::AuthorityState>,
    std::sync::Arc<RpcIndexesStore>,
) {
    let authority_state = crate::authority::test_authority_builder::TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    authority_state.insert_genesis_objects(objects);
    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    let store = RpcIndexesStore::new(
        dir.join("index"),
        None,
        &Registry::default(),
        groups,
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    store.wait_for_history_backfill_for_testing().await;
    (authority_state, store)
}

/// A live `SmartAccount`, the key field that attaches `key` to it, and the
/// `account_key` row the two give.
fn live_smart_account_with_key(
    key: &PublicKey,
) -> (Object, Object, super::schema::AccountKeyIndexKey) {
    let owner = iota_types::base_types::dbg_addr(1);
    let account = typed_object_for_testing(smart_account_type(), Owner::Address(owner));
    let field = account_key_field_object(
        account.id(),
        ObjectId::random(),
        Version::MIN_VALID_INCL,
        key,
    );
    let row = super::schema::AccountKeyIndexKey {
        key_id: account_key_id(key),
        account_id: account.id(),
    };
    (account, field, row)
}

/// The backfill from the live set fills only the tables whose marker is behind the
/// watermark. It clears `account_key` before filling it, and keeps the
/// `display` rows of types with no live `Display<T>`.
#[tokio::test]
async fn backfill_from_live_set_fills_only_the_tables_behind_the_watermark() {
    use rand::SeedableRng;

    let dir = iota_common::tempdir();
    let key = ed25519_move_public_key(&mut rand::rngs::StdRng::seed_from_u64(8));
    let (account, field, row) = live_smart_account_with_key(&key);
    let displayed_type: StructTag = "0x2::hero::Hero".parse().unwrap();
    let display = display_object(&displayed_type, &[("name", "{name}")], 1);
    let (authority_state, store) = open_store_over_live_objects(
        dir.path(),
        &[account, field, display],
        BTreeSet::from([IndexGroup::Grpc]),
    )
    .await;

    // Only `display` is unmarked; `account_key` is marked but empty, so a scan
    // that also filled it would show.
    store.tables.account_key.remove(&row).unwrap();
    store
        .tables
        .display
        .remove(&super::schema::DisplayIndexKey {
            object_type: displayed_type.clone(),
        })
        .unwrap();
    store.tables.display_backfilled.remove(&()).unwrap();

    store
        .backfill_from_live_set(
            &authority_state.database_for_testing(),
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert_eq!(
        store.get_display_fields(&displayed_type).unwrap(),
        Some(vec![("name".to_string(), "{name}".to_string())])
    );
    assert_eq!(store.tables.display_backfilled.get(&()).unwrap(), Some(0));
    assert_eq!(accounts_of_key(&store, &key, None), vec![]);

    // A binary that does not maintain the tables indexed checkpoint 1: the
    // watermark moved past both markers, and the row of a key it detached
    // stayed. A type whose `Display<T>` is no longer live keeps its row.
    // Both tables are seeded again.
    let detached_key = ed25519_move_public_key(&mut rand::rngs::StdRng::seed_from_u64(9));
    let detached_row = super::schema::AccountKeyIndexKey {
        key_id: account_key_id(&detached_key),
        account_id: row.account_id,
    };
    store.tables.account_key.insert(&detached_row, &()).unwrap();
    let wrapped_type: StructTag = "0x2::hero::Villain".parse().unwrap();
    let wrapped_display = store
        .tables
        .display
        .get(&super::schema::DisplayIndexKey {
            object_type: displayed_type.clone(),
        })
        .unwrap()
        .unwrap();
    store
        .tables
        .display
        .insert(
            &super::schema::DisplayIndexKey {
                object_type: wrapped_type.clone(),
            },
            &wrapped_display,
        )
        .unwrap();
    store.tables.watermark.insert(&(), &1).unwrap();

    store
        .backfill_from_live_set(
            &authority_state.database_for_testing(),
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert_eq!(accounts_of_key(&store, &key, None), vec![row.account_id]);
    assert_eq!(accounts_of_key(&store, &detached_key, None), vec![]);
    assert_eq!(
        store.get_display_fields(&displayed_type).unwrap(),
        Some(vec![("name".to_string(), "{name}".to_string())])
    );
    assert_eq!(
        store.get_display_fields(&wrapped_type).unwrap(),
        Some(vec![("name".to_string(), "{name}".to_string())])
    );
    assert_eq!(store.tables.display_backfilled.get(&()).unwrap(), Some(1));
    assert_eq!(
        store.tables.account_key_backfilled.get(&()).unwrap(),
        Some(1)
    );
}
