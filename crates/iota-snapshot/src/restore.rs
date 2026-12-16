// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0
//! Logic and abstractions for supporting different databases that the snapshot
//! can restore.

use std::{future::Future, num::NonZeroUsize, sync::Arc};

use anyhow::Result;
use bytes::Bytes;
use iota_core::{
    authority::{AuthorityStore, authority_store_tables::AuthorityPerpetualTables},
    checkpoints::CheckpointStore,
    rpc_indexes::live_scan::RpcIndexesRestorer,
};
use iota_sdk_types::ObjectReference;
use iota_storage::SHA3_BYTES;
use iota_types::storage::{EpochInfoV2, ObjectKey, error::Error as StorageError};

use crate::{FileMetadata, reader::LiveObjectIter};

/// A trait for databases that can be restored from a formal snapshot.
pub trait Restore {
    /// Inserts a partition of live objects.
    ///
    /// The checksum of the partition can be computed as the SHA3 hash of all
    /// objects' digests included. Then it can be verified against the given
    /// expected value.
    ///
    /// An implementation that blocks its thread can stall downloads while it
    /// runs. Such an implementation should move its work to the blocking pool.
    fn insert_partition(
        &self,
        file_metadata: FileMetadata,
        bytes: Bytes,
        expected_checksum: &[u8; SHA3_BYTES],
    ) -> impl Future<Output = Result<()>> + Send;

    /// How many partitions the reader may insert at the same time. Each
    /// insert in progress holds one downloaded partition in memory.
    ///
    /// A value above one helps only if `insert_partition` does not block its
    /// thread.
    fn max_concurrent_inserts(&self) -> NonZeroUsize {
        NonZeroUsize::MIN
    }

    /// Whether the database already holds the partition whose last object is
    /// `last_object`. The reader does not download or insert such a
    /// partition.
    ///
    /// May return `true` only if `insert_partition` writes a partition
    /// completely or not at all, and the database holds partitions of this
    /// snapshot only.
    fn partition_is_inserted(
        &self,
        _last_object: &ObjectReference,
    ) -> impl Future<Output = Result<bool>> + Send {
        std::future::ready(Ok(false))
    }
}

/// Whether `perpetual_tables` hold exactly `object`.
fn holds_object(
    perpetual_tables: &AuthorityPerpetualTables,
    object: &ObjectReference,
) -> Result<bool> {
    let key = ObjectKey(object.object_id, object.version);
    let Some((found_key, store_object)) =
        perpetual_tables.find_object_lt_or_eq_version(object.object_id, object.version)?
    else {
        return Ok(false);
    };
    if found_key != key {
        return Ok(false);
    }
    Ok(perpetual_tables.object_reference(&found_key, store_object)? == *object)
}

impl Restore for AuthorityPerpetualTables {
    async fn insert_partition(
        &self,
        file_metadata: FileMetadata,
        bytes: Bytes,
        expected_checksum: &[u8; SHA3_BYTES],
    ) -> Result<()> {
        let live_objects = LiveObjectIter::new(&file_metadata, bytes)?;
        AuthorityStore::bulk_insert_live_objects(self, live_objects, expected_checksum)
            .expect("Failed to insert live objects");
        Ok(())
    }

    /// Blocks its thread for one database lookup.
    async fn partition_is_inserted(&self, last_object: &ObjectReference) -> Result<bool> {
        holds_object(self, last_object)
    }
}

/// Restore target that, given an [`RpcIndexesRestorer`], also indexes each
/// partition's objects as they stream into the perpetual tables.
///
/// After the read finishes, the caller must still call
/// [`RpcIndexesRestorer::finalize`].
///
/// An insert that was handed to the blocking pool finishes there, also when
/// its future or the read is dropped. It holds its `Arc`s until then.
#[derive(Clone)]
pub struct RestoreWithIndexes {
    perpetual_tables: Arc<AuthorityPerpetualTables>,
    rpc_indexes_restorer: Option<Arc<RpcIndexesRestorer>>,
    max_concurrent_inserts: NonZeroUsize,
}

impl RestoreWithIndexes {
    /// Makes a restore target that inserts into `perpetual_tables` and, when
    /// given, indexes through `rpc_indexes_restorer`.
    ///
    /// `max_concurrent_inserts` is how many partitions the reader may insert
    /// at the same time. Each insert in progress holds one downloaded
    /// partition and its write batch in memory.
    ///
    /// # Panics
    ///
    /// If `rpc_indexes_restorer` was opened for fewer partitions at once than
    /// `max_concurrent_inserts`.
    pub fn new(
        perpetual_tables: Arc<AuthorityPerpetualTables>,
        rpc_indexes_restorer: Option<Arc<RpcIndexesRestorer>>,
        max_concurrent_inserts: NonZeroUsize,
    ) -> Self {
        if let Some(restorer) = &rpc_indexes_restorer {
            assert!(
                restorer.partitions_at_once() >= max_concurrent_inserts,
                "the RPC indexes restorer is opened for {} partitions at once, fewer than the {} \
                 concurrent inserts",
                restorer.partitions_at_once(),
                max_concurrent_inserts
            );
        }
        Self {
            perpetual_tables,
            rpc_indexes_restorer,
            max_concurrent_inserts,
        }
    }

    /// Inserts the partition. Blocks its thread.
    fn insert_partition_blocking(
        &self,
        file_metadata: FileMetadata,
        bytes: Bytes,
        expected_checksum: &[u8; SHA3_BYTES],
    ) -> Result<()> {
        let mut partition_indexer = self
            .rpc_indexes_restorer
            .as_ref()
            .map(|restorer| restorer.partition_indexer());
        // An index error must not cut the stream short: `bulk_insert_live_objects`
        // has to consume every object to verify the partition's checksum.
        let mut index_error: Option<StorageError> = None;
        let live_objects = LiveObjectIter::new(&file_metadata, bytes)?.inspect(|live_object| {
            if index_error.is_some() {
                return;
            }
            if let Some(indexer) = &mut partition_indexer {
                if let Err(e) = indexer.index_object(&live_object.object) {
                    index_error = Some(e);
                }
            }
        });
        AuthorityStore::bulk_insert_live_objects(
            &self.perpetual_tables,
            live_objects,
            expected_checksum,
        )
        .expect("Failed to insert live objects");
        if let Some(e) = index_error {
            return Err(e.into());
        }
        if let Some(indexer) = partition_indexer {
            indexer.finish()?;
        }
        Ok(())
    }
}

impl Restore for RestoreWithIndexes {
    /// Inserts the partition on the blocking pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the partition cannot be decoded or indexed, or if
    /// the insert was cancelled.
    ///
    /// # Panics
    ///
    /// Panics if there is no Tokio runtime. A panic of the insert is re-raised.
    /// A partition that fails its checksum, or whose write fails, panics.
    async fn insert_partition(
        &self,
        file_metadata: FileMetadata,
        bytes: Bytes,
        expected_checksum: &[u8; SHA3_BYTES],
    ) -> Result<()> {
        let this = self.clone();
        let expected_checksum = *expected_checksum;
        match tokio::task::spawn_blocking(move || {
            this.insert_partition_blocking(file_metadata, bytes, &expected_checksum)
        })
        .await
        {
            Ok(result) => result,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => Err(anyhow::Error::new(e).context("inserting a partition was cancelled")),
        }
    }

    fn max_concurrent_inserts(&self) -> NonZeroUsize {
        self.max_concurrent_inserts
    }

    /// Always `false` for a target that builds RPC indexes: the indexes of a
    /// partition inserted by an earlier run are not kept. Otherwise looks the
    /// object up on the blocking pool.
    ///
    /// # Panics
    ///
    /// Panics if there is no Tokio runtime. A panic of the lookup is
    /// re-raised.
    async fn partition_is_inserted(&self, last_object: &ObjectReference) -> Result<bool> {
        if self.rpc_indexes_restorer.is_some() {
            return Ok(false);
        }
        let perpetual_tables = self.perpetual_tables.clone();
        let last_object = *last_object;
        match tokio::task::spawn_blocking(move || holds_object(&perpetual_tables, &last_object))
            .await
        {
            Ok(result) => result,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => Err(anyhow::Error::new(e).context("looking up an object was cancelled")),
        }
    }
}

/// A database that can persist a snapshot's `EPOCH_INFO` rows.
///
/// Deliberately separate from [`Restore`]: the two cover different snapshot
/// payloads with different targets (live objects vs. epoch metadata), and a
/// database implements only the traits for the data it hosts — the node's
/// perpetual tables take live objects, the CheckpointStore takes epoch info,
/// and an external indexer bootstrapping from a snapshot takes both. Keeping
/// them separate lets each call site require exactly the capability it uses,
/// instead of forcing no-op stubs that would let an incomplete restore pass
/// silently.
///
/// The insert must be idempotent: a caller may re-restore rows that are
/// already present (e.g. on a retried bootstrap), and implementations must
/// tolerate that. Rows are passed as one `Vec` because the on-disk
/// `EPOCH_INFO` file is a single BCS blob the reader fully materializes
/// anyway; a streaming signature only makes sense once the format itself is
/// chunked.
pub trait RestoreEpochInfo {
    fn restore_epoch_info(&self, rows: Vec<EpochInfoV2>)
    -> impl Future<Output = Result<()>> + Send;
}

impl RestoreEpochInfo for CheckpointStore {
    async fn restore_epoch_info(&self, rows: Vec<EpochInfoV2>) -> Result<()> {
        // Pure optimization: skip rows below the watermark. `insert_epoch_info`
        // is idempotent.
        let highest_indexed = self
            .highest_indexed_epoch()
            .map_err(|e| anyhow::anyhow!("failed to read the epoch_info watermark: {e}"))?;
        let rows: Vec<EpochInfoV2> = rows
            .into_iter()
            .filter(|row| highest_indexed.is_none_or(|highest| row.epoch > highest))
            .collect();
        self.insert_epoch_info(rows)
            .map_err(|e| anyhow::anyhow!("failed to seed epoch_info from snapshot: {e}"))
    }
}
