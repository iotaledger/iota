// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Fills the RPC index store's live-state tables from a stream of live
//! objects: during a rebuild from the local live object set
//! (`LiveObjectSetIndexer`) and during a formal-snapshot restore
//! ([`RpcIndexesRestorer`]). Both use one indexer per partition of the stream,
//! and both write the rows to SST files that are ingested once every
//! partition is done.

use std::{
    collections::{BTreeSet, HashMap},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use iota_sdk_types::{ObjectId, Owner};
use iota_types::{
    messages_checkpoint::CheckpointSequenceNumber,
    object::Object,
    storage::{
        DynamicFieldKey, ObjectStore, PackageVersionInfo, PackageVersionKey,
        error::Error as StorageError,
    },
};
use parking_lot::Mutex;
use serde::Serialize;
use tracing::warn;
use typed_store::{
    TypedStoreError,
    database::wait_for_database_close,
    rocks::{SstFileBuffer, bulk_ingestion_options},
    traits::Map,
};

use super::{
    RpcIndexesStore,
    schema::{
        AccountKeyIndexKey, CURRENT_DB_VERSION, CoinIndexInfo, CoinIndexKey, DisplayIndexInfo,
        DisplayIndexKey, IndexGroup, IndexStoreTables, MetadataInfo, OwnerIndexInfo, OwnerIndexKey,
        is_dynamic_field, is_smart_account, merge_coin_into, try_create_account_key,
        try_create_coin_index_info, try_create_display_index_info_from_object,
        try_create_package_version_info, try_create_regulated_coin_info,
    },
};
use crate::index_rebuild_cancellation::RebuildCancelled;

/// The coin metadata of the objects seen so far. A coin type's metadata,
/// treasury and regulated metadata objects may land in different partitions,
/// so the rows are written once every partition has been indexed.
type CoinMetadata = Mutex<HashMap<CoinIndexKey, CoinIndexInfo>>;

/// The display templates of the live `Display<T>` objects seen so far, kept per
/// object so one object of a type does not hide another. Rare and spread across
/// partitions, so they are gathered here and written once every partition has
/// been indexed.
type DisplayMetadata = Mutex<HashMap<DisplayIndexKey, HashMap<ObjectId, DisplayIndexInfo>>>;

/// How many `account_key` rows go into one write batch when they are written
/// or removed outside the SST files.
const ACCOUNT_KEY_ROWS_PER_BATCH: usize = 10_000;

/// Indexes the live object set into the tables of `groups`, one indexer per
/// scan partition. [`Self::finish`] ingests the rows once every partition is
/// done.
pub(super) struct LiveObjectSetIndexer<'a> {
    tables: &'a IndexStoreTables,
    groups: &'a BTreeSet<IndexGroup>,
    coin_metadata: CoinMetadata,
    display_metadata: DisplayMetadata,
    sst_files: SstFiles,
}

impl<'a> LiveObjectSetIndexer<'a> {
    pub(super) fn new(
        tables: &'a IndexStoreTables,
        groups: &'a BTreeSet<IndexGroup>,
        sst_files: SstFiles,
    ) -> Self {
        Self {
            tables,
            groups,
            coin_metadata: Mutex::new(HashMap::new()),
            display_metadata: Mutex::new(HashMap::new()),
            sst_files,
        }
    }

    /// Ingests the partitions' SST files, writes the coin and display metadata
    /// gathered across them, and, when this store maintains the `account_key`
    /// index, removes the `account_key` rows whose account is not a
    /// `SmartAccount` in `live_objects`, the live object set that was scanned.
    /// Setting `cancelled` makes it fail early with a cancellation error.
    pub(super) fn finish(
        self,
        live_objects: &dyn ObjectStore,
        cancelled: &AtomicBool,
    ) -> Result<(), StorageError> {
        self.sst_files.ingest(self.tables)?;
        write_coin_metadata(self.tables, self.coin_metadata)?;
        write_display_metadata(self.tables, self.display_metadata)?;
        if super::schema::maintains_account_key(self.groups) {
            remove_account_keys_of_other_objects(self.tables, live_objects, cancelled)?;
        }
        Ok(())
    }
}

impl crate::par_index_live_object_set::ParMakeLiveObjectIndexer for LiveObjectSetIndexer<'_> {
    type ObjectIndexer<'a>
        = RpcIndexesPartitionIndexer<'a>
    where
        Self: 'a;

    fn make_live_object_indexer(&self) -> Self::ObjectIndexer<'_> {
        RpcIndexesPartitionIndexer::new(
            self.groups,
            &self.coin_metadata,
            &self.display_metadata,
            &self.sst_files,
        )
    }
}

/// Where a rebuild or a restore keeps its SST files inside the index
/// database's directory until it ingests them. One that stops before that
/// leaves them for the next, which clears the whole directory.
pub(super) const BULK_INGESTION_SST_DIR: &str = "bulk_ingestion";

/// The rows the partitions of a bulk ingestion index, written to SST files
/// and moved into the tables by [`Self::ingest`].
///
/// A partition takes a set of buffers from a shared pool, fills it, and hands
/// it back when it is done, for the next partition to keep filling. A buffer
/// is written to a file only once it is full, so the number of files follows
/// the amount of data rather than the number of partitions; and there are no
/// more buffers than partitions indexed at once.
pub(super) struct SstFiles {
    dir: PathBuf,
    /// The options the tables are open with, compressing with LZ4 on every
    /// level.
    options: typed_store::rocksdb::Options,
    /// How much memory one set of buffers may take before it is written out.
    buffer_limit: usize,
    next_file: AtomicUsize,
    /// The buffers no partition is filling right now.
    idle: Mutex<Vec<SstBuffers>>,
    owner: Mutex<Vec<PathBuf>>,
    dynamic_field: Mutex<Vec<PathBuf>>,
    package_version: Mutex<Vec<PathBuf>>,
    account_key: Mutex<Vec<PathBuf>>,
}

impl SstFiles {
    /// For a bulk ingestion into the database at `db_path`, whose tables are
    /// open with `table_options`, by `partitions_at_once` partitions indexing
    /// at the same time, which share the memory budget.
    pub(super) fn new(
        db_path: &Path,
        table_options: &typed_store::rocksdb::Options,
        partitions_at_once: usize,
    ) -> Result<Self, StorageError> {
        Self::with_buffer_limit(
            db_path,
            table_options,
            bulk_ingestion_options().sst_buffer_limit(partitions_at_once),
        )
    }

    pub(super) fn with_buffer_limit(
        db_path: &Path,
        table_options: &typed_store::rocksdb::Options,
        buffer_limit: usize,
    ) -> Result<Self, StorageError> {
        // Ingested files land in level 0 and are rewritten by compaction, so
        // they only need to be quick to write. The SST writer would use the
        // tables' Zstd for the bottommost level.
        let mut options = table_options.clone();
        options.set_bottommost_compression_type(typed_store::rocksdb::DBCompressionType::Lz4);
        let dir = db_path.join(BULK_INGESTION_SST_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| {
            StorageError::custom(format!(
                "unable to create the SST file directory {dir:?}: {e}"
            ))
        })?;
        Ok(Self {
            dir,
            options,
            buffer_limit,
            next_file: AtomicUsize::new(0),
            idle: Mutex::new(Vec::new()),
            owner: Mutex::new(Vec::new()),
            dynamic_field: Mutex::new(Vec::new()),
            package_version: Mutex::new(Vec::new()),
            account_key: Mutex::new(Vec::new()),
        })
    }

    fn take_buffers(&self) -> SstBuffers {
        self.idle.lock().pop().unwrap_or_default()
    }

    fn return_buffers(&self, buffers: SstBuffers) {
        self.idle.lock().push(buffers);
    }

    /// Writes `buffer` to a new file of `table`'s list, if it holds any rows.
    fn write<K: Serialize, V: Serialize>(
        &self,
        buffer: &mut SstFileBuffer<K, V>,
        table: &Mutex<Vec<PathBuf>>,
    ) -> Result<(), TypedStoreError> {
        if buffer.is_empty() {
            return Ok(());
        }
        let path = self.dir.join(format!(
            "{}.sst",
            self.next_file.fetch_add(1, Ordering::Relaxed)
        ));
        buffer.write_file(&path, &self.options)?;
        table.lock().push(path);
        Ok(())
    }

    /// Writes the rows still buffered, moves every file into its table and
    /// removes the directory. Every partition indexer must have been dropped.
    fn ingest(self, tables: &IndexStoreTables) -> Result<(), StorageError> {
        let idle = std::mem::take(&mut *self.idle.lock());
        let files = &self;
        // One thread per set, as after a rebuild every scan task leaves one.
        std::thread::scope(|scope| {
            idle.into_iter()
                .map(|mut buffers| scope.spawn(move || buffers.write(files)))
                .collect::<Vec<_>>()
                .into_iter()
                .try_for_each(|writer| {
                    writer.join().unwrap_or_else(|_| {
                        Err(TypedStoreError::RocksDB(
                            "an SST file writer thread panicked".to_string(),
                        ))
                    })
                })
        })?;
        tables.owner.ingest_sst_files(&self.owner.into_inner())?;
        tables
            .dynamic_field
            .ingest_sst_files(&self.dynamic_field.into_inner())?;
        tables
            .package_version
            .ingest_sst_files(&self.package_version.into_inner())?;
        tables
            .account_key
            .ingest_sst_files(&self.account_key.into_inner())?;
        // Not an error: the index is complete by now, and the ingestion moved
        // the files into the database, so at most an empty directory is left.
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            warn!(
                "unable to remove the SST file directory {:?}: {e}",
                self.dir
            );
        }
        Ok(())
    }
}

/// One buffer per table.
#[derive(Default)]
struct SstBuffers {
    owner: SstFileBuffer<OwnerIndexKey, OwnerIndexInfo>,
    dynamic_field: SstFileBuffer<DynamicFieldKey, ()>,
    package_version: SstFileBuffer<PackageVersionKey, PackageVersionInfo>,
    account_key: SstFileBuffer<AccountKeyIndexKey, ()>,
}

impl SstBuffers {
    fn size_in_bytes(&self) -> usize {
        self.owner.size_in_bytes()
            + self.dynamic_field.size_in_bytes()
            + self.package_version.size_in_bytes()
            + self.account_key.size_in_bytes()
    }

    fn write(&mut self, files: &SstFiles) -> Result<(), TypedStoreError> {
        files.write(&mut self.owner, &files.owner)?;
        files.write(&mut self.dynamic_field, &files.dynamic_field)?;
        files.write(&mut self.package_version, &files.package_version)?;
        files.write(&mut self.account_key, &files.account_key)
    }
}

/// Indexes one partition into a set of buffers taken from `SstFiles`, and
/// hands them back when dropped.
pub struct RpcIndexesPartitionIndexer<'a> {
    groups: &'a BTreeSet<IndexGroup>,
    coin_metadata: &'a CoinMetadata,
    display_metadata: &'a DisplayMetadata,
    files: &'a SstFiles,
    buffers: SstBuffers,
}

impl<'a> RpcIndexesPartitionIndexer<'a> {
    fn new(
        groups: &'a BTreeSet<IndexGroup>,
        coin_metadata: &'a CoinMetadata,
        display_metadata: &'a DisplayMetadata,
        files: &'a SstFiles,
    ) -> Self {
        Self {
            groups,
            coin_metadata,
            display_metadata,
            files,
            buffers: files.take_buffers(),
        }
    }

    /// Stages `object`'s rows in every table the store's groups maintain.
    pub fn index_object(&mut self, object: &Object) -> Result<(), StorageError> {
        match object.owner {
            Owner::Address(owner) => {
                if let Some((key, info)) = OwnerIndexKey::for_object(owner, object) {
                    self.buffers.owner.insert(&key, &info)?;
                }
            }
            Owner::Object(parent) => {
                if is_dynamic_field(object) {
                    self.buffers
                        .dynamic_field
                        .insert(&DynamicFieldKey::new(parent, object.id()), &())?;
                }
            }
            Owner::Shared(_) | Owner::Immutable => {}
            _ => unimplemented!("a new Owner enum variant was added and needs to be handled"),
        }

        if let Some((key, info)) = try_create_coin_index_info(object) {
            merge_coin_into(&mut self.coin_metadata.lock(), key, info);
        }
        if let Some((key, object_id)) = try_create_regulated_coin_info(object) {
            merge_coin_into(
                &mut self.coin_metadata.lock(),
                key,
                CoinIndexInfo {
                    regulated_coin_metadata_object_id: Some(object_id),
                    ..Default::default()
                },
            );
        }
        if self.groups.contains(&IndexGroup::Grpc) {
            if let Some((key, info)) = try_create_package_version_info(object) {
                self.buffers.package_version.insert(&key, &info)?;
            }
        }
        // `display` is shared by both API groups, unlike `package_version`.
        if super::schema::maintains_display(self.groups) {
            if let Some((key, info)) = try_create_display_index_info_from_object(object) {
                self.display_metadata
                    .lock()
                    .entry(key)
                    .or_default()
                    .insert(info.object_id, info);
            }
        }
        // `account_key` is shared by both API groups, unlike `package_version`.
        if super::schema::maintains_account_key(self.groups) {
            // Staged for every parent: the rows of parents that are not a
            // `SmartAccount` are removed once the whole set is ingested.
            if let Some(key) = try_create_account_key(object) {
                self.buffers.account_key.insert(&key, &())?;
            }
        }

        if self.buffers.size_in_bytes() >= self.files.buffer_limit {
            self.buffers.write(self.files)?;
        }
        Ok(())
    }

    /// Ends this partition, handing its buffers back for the next one.
    pub fn finish(self) -> Result<(), StorageError> {
        drop(self);
        Ok(())
    }
}

/// Hands the buffers back even when the partition fails, so the rows of the
/// partitions indexed into them earlier are not lost.
impl Drop for RpcIndexesPartitionIndexer<'_> {
    fn drop(&mut self) {
        self.files.return_buffers(std::mem::take(&mut self.buffers));
    }
}

impl crate::par_index_live_object_set::LiveObjectIndexer for RpcIndexesPartitionIndexer<'_> {
    fn index_object(&mut self, object: &Object) -> Result<(), StorageError> {
        RpcIndexesPartitionIndexer::index_object(self, object)
    }

    fn finish(self) -> Result<(), StorageError> {
        RpcIndexesPartitionIndexer::finish(self)
    }
}

/// Seeds the shared RPC index tables that a store built before them lacks, from
/// the live object set: `display` from the live `Display<T>` objects, and
/// `account_key` from the live public key fields of `SmartAccount`s. Only the
/// tables it was created for are filled, so one pass serves any of them.
///
/// Unlike [`LiveObjectSetIndexer`] it touches no other table and does not
/// bulk-ingest. The display rows are few, so [`Self::finish`] writes them at
/// the end. The `account_key` rows grow with the number of accounts, so each
/// partition writes them in batches as it goes.
pub(super) struct LiveSetBackfill<'a> {
    tables: &'a IndexStoreTables,
    display_metadata: Option<DisplayMetadata>,
    fill_account_key: bool,
}

impl<'a> LiveSetBackfill<'a> {
    /// A backfill into `tables` of `display` if `display` is set, and of
    /// `account_key` if `account_key` is set.
    pub(super) fn new(tables: &'a IndexStoreTables, display: bool, account_key: bool) -> Self {
        Self {
            tables,
            display_metadata: display.then(|| Mutex::new(HashMap::new())),
            fill_account_key: account_key,
        }
    }

    /// Writes the gathered display templates, and removes the `account_key`
    /// rows whose account is not a `SmartAccount` in `live_objects`, the live
    /// object set that was scanned. Setting `cancelled` makes it fail early
    /// with a cancellation error.
    pub(super) fn finish(
        self,
        live_objects: &dyn ObjectStore,
        cancelled: &AtomicBool,
    ) -> Result<(), StorageError> {
        if let Some(display_metadata) = self.display_metadata {
            write_display_metadata(self.tables, display_metadata)?;
        }
        if self.fill_account_key {
            remove_account_keys_of_other_objects(self.tables, live_objects, cancelled)?;
        }
        Ok(())
    }
}

impl crate::par_index_live_object_set::ParMakeLiveObjectIndexer for LiveSetBackfill<'_> {
    type ObjectIndexer<'a>
        = LiveSetBackfillPartition<'a>
    where
        Self: 'a;

    fn make_live_object_indexer(&self) -> Self::ObjectIndexer<'_> {
        LiveSetBackfillPartition {
            tables: self.tables,
            display_metadata: self.display_metadata.as_ref(),
            account_key_rows: self.fill_account_key.then(Vec::new),
        }
    }
}

/// Collects the rows of one partition of the live object set.
pub(super) struct LiveSetBackfillPartition<'a> {
    tables: &'a IndexStoreTables,
    display_metadata: Option<&'a DisplayMetadata>,
    /// The `account_key` rows not written yet, or `None` if the backfill does
    /// not fill `account_key`.
    account_key_rows: Option<Vec<AccountKeyIndexKey>>,
}

impl crate::par_index_live_object_set::LiveObjectIndexer for LiveSetBackfillPartition<'_> {
    fn index_object(&mut self, object: &Object) -> Result<(), StorageError> {
        if let Some(display_metadata) = self.display_metadata {
            if let Some((key, info)) = try_create_display_index_info_from_object(object) {
                display_metadata
                    .lock()
                    .entry(key)
                    .or_default()
                    .insert(info.object_id, info);
            }
        }
        if let Some(rows) = &mut self.account_key_rows {
            // Written for every parent: the rows of parents that are not a
            // `SmartAccount` are removed by `LiveSetBackfill::finish`.
            if let Some(key) = try_create_account_key(object) {
                rows.push(key);
                if rows.len() >= ACCOUNT_KEY_ROWS_PER_BATCH {
                    self.tables
                        .account_key
                        .multi_insert(rows.drain(..).map(|key| (key, ())))?;
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<(), StorageError> {
        if let Some(rows) = self.account_key_rows {
            self.tables
                .account_key
                .multi_insert(rows.into_iter().map(|key| (key, ())))?;
        }
        Ok(())
    }
}

/// Writes the coin metadata gathered across a stream's partitions. Must run
/// before the markers are written, so the flush that makes the build durable
/// covers these rows.
fn write_coin_metadata(
    tables: &IndexStoreTables,
    coin_metadata: CoinMetadata,
) -> Result<(), TypedStoreError> {
    tables.coin.multi_insert(coin_metadata.into_inner())
}

/// Writes the display templates gathered across a stream's partitions. Must
/// run before the markers are written, so the flush that makes the build
/// durable covers these rows.
///
/// The event path keeps each type's row current per checkpoint, so against a
/// type that already has a row this fills nothing new: it only advances that
/// row's own `Display` object to a newer live version, for a store that
/// stopped maintaining the table (for example a binary built before it did)
/// and so never indexed the events past the stored version. A row from a
/// different object is the event path's current template for the type and is
/// left as is. A type with no row yet is filled from its highest-versioned
/// live object.
fn write_display_metadata(
    tables: &IndexStoreTables,
    display_metadata: DisplayMetadata,
) -> Result<(), TypedStoreError> {
    let mut rows = Vec::new();
    for (key, candidates) in display_metadata.into_inner() {
        let row = match tables.display.get(&key)? {
            Some(stored) => candidates
                .get(&stored.object_id)
                .filter(|candidate| candidate.version > stored.version)
                .cloned(),
            // The object id breaks ties so the fill does not depend on the
            // order the live objects were scanned in.
            None => candidates
                .into_values()
                .max_by_key(|candidate| (candidate.version, candidate.object_id)),
        };
        if let Some(row) = row {
            rows.push((key, row));
        }
    }
    tables.display.multi_insert(rows)
}

/// Removes the `account_key` rows whose account is not a `SmartAccount` in
/// `live_objects`. The live object scans write a row for every public key
/// field, whatever its parent, since a field and its parent can be indexed in
/// any order. Must run before the markers are written, so the flush that makes
/// the build durable covers the removals. Setting `cancelled` makes it fail
/// early with a cancellation error.
fn remove_account_keys_of_other_objects(
    tables: &IndexStoreTables,
    live_objects: &dyn ObjectStore,
    cancelled: &AtomicBool,
) -> Result<(), StorageError> {
    let mut other_rows = Vec::new();
    for row in tables.account_key.safe_iter() {
        if cancelled.load(Ordering::Relaxed) {
            return Err(RebuildCancelled::error(
                "the removal of the account keys of other objects was cancelled",
            ));
        }
        let (key, ()) = row?;
        let parent_is_smart_account = live_objects
            .try_get_object(&key.account_id)?
            .is_some_and(|account| is_smart_account(&account));
        if !parent_is_smart_account {
            other_rows.push(key);
            if other_rows.len() >= ACCOUNT_KEY_ROWS_PER_BATCH {
                tables.account_key.multi_remove(other_rows.drain(..))?;
            }
        }
    }
    tables.account_key.multi_remove(other_rows)?;
    Ok(())
}

/// The RPC index tables opened for a formal-snapshot restore.
///
/// Feed the live objects, in any order, through [`Self::partition_indexer`],
/// then call [`Self::finalize`] so a node opens the store in place instead of
/// rebuilding it.
pub struct RpcIndexesRestorer {
    tables: IndexStoreTables,
    groups: BTreeSet<IndexGroup>,
    coin_metadata: CoinMetadata,
    display_metadata: DisplayMetadata,
    sst_files: SstFiles,
    partitions_at_once: NonZeroUsize,
}

impl RpcIndexesRestorer {
    /// Opens the store for bulk ingestion and records this schema version and
    /// `groups`. The watermark is written only by [`Self::finalize`], so a
    /// node opening the store of an interrupted restore rebuilds it.
    ///
    /// `partitions_at_once` is the maximum number of partition indexers that the
    /// caller keeps alive at the same time. They share one memory budget.
    pub fn open(
        path: PathBuf,
        groups: BTreeSet<IndexGroup>,
        partitions_at_once: NonZeroUsize,
    ) -> Result<Self, StorageError> {
        // After the open, which clears a database directory it finds in use.
        let (tables, table_options) = IndexStoreTables::open_for_bulk_ingestion(path.clone());
        let sst_files = SstFiles::new(&path, &table_options, partitions_at_once.get())?;
        tables.meta.insert(
            &(),
            &MetadataInfo {
                version: CURRENT_DB_VERSION,
                groups: groups.clone(),
            },
        )?;
        Ok(Self {
            tables,
            groups,
            coin_metadata: Mutex::new(HashMap::new()),
            display_metadata: Mutex::new(HashMap::new()),
            sst_files,
            partitions_at_once,
        })
    }

    /// The number of partition indexers this restorer is sized for.
    pub fn partitions_at_once(&self) -> NonZeroUsize {
        self.partitions_at_once
    }

    #[cfg(test)]
    pub(super) fn buffer_limit(&self) -> usize {
        self.sst_files.buffer_limit
    }

    /// Returns an indexer for one partition of the snapshot's live objects.
    pub fn partition_indexer(&self) -> RpcIndexesPartitionIndexer<'_> {
        RpcIndexesPartitionIndexer::new(
            &self.groups,
            &self.coin_metadata,
            &self.display_metadata,
            &self.sst_files,
        )
    }

    /// Ingests the restored rows, writes the markers at `restore_checkpoint`,
    /// the restore's highest executed checkpoint, flushes the bulk writes and
    /// closes the database, so the caller can move its directory once this
    /// returns.
    ///
    /// Callers must have restored the complete live object set first, through
    /// [`Self::partition_indexer`], and dropped every partition indexer.
    /// `live_objects` must hold that set, to look up the parents of the public
    /// key fields.
    pub async fn finalize(
        self,
        restore_checkpoint: CheckpointSequenceNumber,
        live_objects: &(dyn ObjectStore + Sync),
    ) -> Result<(), StorageError> {
        let Self {
            tables,
            coin_metadata,
            display_metadata,
            sst_files,
            groups,
            ..
        } = self;
        sst_files.ingest(&tables)?;
        write_coin_metadata(&tables, coin_metadata)?;
        write_display_metadata(&tables, display_metadata)?;
        // A restore offers no way to cancel it part way.
        remove_account_keys_of_other_objects(&tables, live_objects, &AtomicBool::new(false))?;
        tables.adopt_bulk_ingestion(Some(restore_checkpoint), &groups)?;

        let weak_db = tables.meta.db.close_handle();
        drop(tables);
        if !wait_for_database_close(weak_db).await {
            return Err(StorageError::custom(
                "unable to close the RPC index database after the restore",
            ));
        }
        Ok(())
    }

    /// Reopens the finalized store as a node does and checks its markers, and
    /// that the `owner` table is non-empty if `live_object_count` objects were
    /// restored, so a store the node would rebuild fails the restore instead.
    /// `historic_db_path` is as for [`RpcIndexesStore::new`].
    pub async fn verify_restored(
        path: &Path,
        historic_db_path: Option<&Path>,
        restore_checkpoint: CheckpointSequenceNumber,
        live_object_count: u64,
    ) -> Result<(), StorageError> {
        let reopened = RpcIndexesStore::open_index_db(
            path,
            &crate::epoch_buckets::historic_root(path, historic_db_path),
        )
        .map_err(|e| {
            StorageError::custom(format!(
                "unable to reopen the restored RPC index database: {e}"
            ))
        })?;
        let metadata = reopened.tables.meta.get(&())?.ok_or_else(|| {
            StorageError::custom("the restored RPC index database has no metadata")
        })?;
        if metadata.version != CURRENT_DB_VERSION {
            return Err(StorageError::custom(format!(
                "restored RPC index database version mismatch: expected {}, found {}",
                CURRENT_DB_VERSION, metadata.version
            )));
        }
        if metadata.groups.is_empty() {
            return Err(StorageError::custom(
                "the restored RPC index database records no API groups",
            ));
        }
        let watermark = reopened.tables.watermark.get(&())?;
        if watermark != Some(restore_checkpoint) {
            return Err(StorageError::custom(format!(
                "the restored RPC index is watermarked at {watermark:?}, expected \
                 {restore_checkpoint}"
            )));
        }
        // Not `is_empty`, which reads an unreadable table as non-empty.
        let owner_is_empty = reopened
            .tables
            .owner
            .safe_iter()
            .next()
            .transpose()?
            .is_none();
        if live_object_count > 0 && owner_is_empty {
            return Err(StorageError::custom(format!(
                "the restored RPC index has an empty owner index after {live_object_count} live \
                 objects"
            )));
        }

        let weak_db = reopened.tables.meta.db.close_handle();
        drop(reopened);
        if !wait_for_database_close(weak_db).await {
            return Err(StorageError::custom(
                "unable to close the RPC index database after verifying the restore",
            ));
        }
        Ok(())
    }
}
