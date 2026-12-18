// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashSet, sync::Arc};

use futures::{FutureExt, future::BoxFuture};
use iota_common::sync::notify_read::NotifyRead;
use iota_config::ExecutionCacheConfig;
use iota_sdk_types::{
    ObjectId, ObjectReference, TransactionDigest, TransactionEffects, TransactionEffectsDigest,
    TransactionEvents, Version,
};
use iota_types::{
    attestation::AttestationRecord,
    base_types::{EpochId, VerifiedExecutionData},
    error::{IotaError, IotaResult, UserInputError},
    executable_transaction::VerifiedExecutableTransaction,
    iota_system_state::IotaSystemState,
    messages_checkpoint::CheckpointSequenceNumber,
    object::Object,
    storage::{
        BackingPackageStore, BackingStore, InputKey, MarkerValue, ObjectKey, ObjectOrTombstone,
        ObjectStore, PackageObject,
    },
    transaction::{SenderSignedTransactionAPI, VerifiedSignedTransaction, VerifiedTransaction},
};
use prometheus_filtered::Registry;
use tracing::instrument;
use typed_store::rocks::DBBatch;

use crate::{
    authority::{
        AuthorityStore,
        authority_per_epoch_store::AuthorityPerEpochStore,
        authority_store::{ExecutionLockWriteGuard, IotaLockResult, ObjectLockStatus},
        backpressure::BackpressureManager,
        epoch_start_configuration::{EpochFlag, EpochStartConfiguration},
    },
    global_state_hasher::GlobalStateHashStore,
    transaction_outputs::TransactionOutputs,
};

pub(crate) mod cache_types;
pub mod metrics;
mod object_locks;
pub mod writeback_cache;

#[cfg(test)]
#[path = "execution_cache/unit_tests/notify_read_input_objects_tests.rs"]
mod notify_read_input_objects_tests;

use metrics::ExecutionCacheMetrics;
pub use writeback_cache::WritebackCache;

/// Notify waiters that a written object is now available. Packages are notified
/// via `InputKey::Package`, non-child objects via `InputKey::VersionedObject`.
/// Child objects are never awaited so they are skipped.
fn notify_object_written(object_notify_read: &NotifyRead<InputKey, ()>, object: &Object) {
    if object.is_package() {
        object_notify_read.notify(&InputKey::Package { id: object.id() }, &());
    } else if !object.is_child_object() {
        object_notify_read.notify(
            &InputKey::VersionedObject {
                id: object.id(),
                version: object.version(),
            },
            &(),
        );
    }
}

/// Notify waiters that a marker value has been written. Both `SharedDeleted`
/// and `OwnedDeleted` markers can satisfy an input object read (the latter for
/// a received-then-deleted owned object used as a receiving input), and the
/// deleted object is never written at that version, so no object-write
/// notification will arrive to release the waiter.
///
/// `NotifyRead::notify` resolves registrations without re-checking, so this
/// also wakes a waiter on the same `(id, version)` as a plain, non-receiving
/// input; that transaction would then panic in the input loader. It requires an
/// owned input version that was never live, which input validation rejects.
fn notify_marker_written(
    object_notify_read: &NotifyRead<InputKey, ()>,
    object_key: &ObjectKey,
    marker_value: &MarkerValue,
) {
    if matches!(
        marker_value,
        MarkerValue::SharedDeleted(_) | MarkerValue::OwnedDeleted
    ) {
        object_notify_read.notify(
            &InputKey::VersionedObject {
                id: object_key.0,
                version: object_key.1,
            },
            &(),
        );
    }
}

// If you have Arc<ExecutionCache>, you cannot return a reference to it as
// an &Arc<dyn ExecutionCacheRead> (for example), because the trait object is a
// fat pointer. So, in order to be able to return &Arc<dyn T>, we create all the
// converted trait objects (aka fat pointers) up front and return references to
// them.
#[derive(Clone)]
pub struct ExecutionCacheTraitPointers {
    pub object_cache_reader: Arc<dyn ObjectCacheRead>,
    pub transaction_cache_reader: Arc<dyn TransactionCacheRead>,
    pub cache_writer: Arc<dyn ExecutionCacheWrite>,
    pub backing_store: Arc<dyn BackingStore + Send + Sync>,
    pub backing_package_store: Arc<dyn BackingPackageStore + Send + Sync>,
    pub object_store: Arc<dyn ObjectStore + Send + Sync>,
    pub reconfig_api: Arc<dyn ExecutionCacheReconfigAPI>,
    pub global_state_hash_store: Arc<dyn GlobalStateHashStore>,
    pub checkpoint_cache: Arc<dyn CheckpointCache>,
    pub state_sync_store: Arc<dyn StateSyncAPI>,
    pub cache_commit: Arc<dyn ExecutionCacheCommit>,
    pub testing_api: Arc<dyn TestingAPI>,
}

impl ExecutionCacheTraitPointers {
    pub fn new<T>(cache: Arc<T>) -> Self
    where
        T: ObjectCacheRead
            + TransactionCacheRead
            + ExecutionCacheWrite
            + BackingStore
            + BackingPackageStore
            + ObjectStore
            + ExecutionCacheReconfigAPI
            + GlobalStateHashStore
            + CheckpointCache
            + StateSyncAPI
            + ExecutionCacheCommit
            + TestingAPI
            + 'static,
    {
        Self {
            object_cache_reader: cache.clone(),
            transaction_cache_reader: cache.clone(),
            cache_writer: cache.clone(),
            backing_store: cache.clone(),
            backing_package_store: cache.clone(),
            object_store: cache.clone(),
            reconfig_api: cache.clone(),
            global_state_hash_store: cache.clone(),
            checkpoint_cache: cache.clone(),
            state_sync_store: cache.clone(),
            cache_commit: cache.clone(),
            testing_api: cache,
        }
    }
}

pub fn build_execution_cache(
    cache_config: &ExecutionCacheConfig,
    prometheus_registry: &Registry,
    store: &Arc<AuthorityStore>,
    backpressure_manager: Arc<BackpressureManager>,
) -> ExecutionCacheTraitPointers {
    let execution_cache_metrics = Arc::new(ExecutionCacheMetrics::new(prometheus_registry));

    ExecutionCacheTraitPointers::new(
        WritebackCache::new(
            &cache_config.writeback_cache,
            store.clone(),
            execution_cache_metrics,
            backpressure_manager,
        )
        .into(),
    )
}

/// Should only be used for iota-tool or tests.
pub fn build_execution_cache_from_env(
    prometheus_registry: &Registry,
    store: &Arc<AuthorityStore>,
) -> ExecutionCacheTraitPointers {
    let execution_cache_metrics = Arc::new(ExecutionCacheMetrics::new(prometheus_registry));
    let config = ExecutionCacheConfig::default();
    ExecutionCacheTraitPointers::new(
        WritebackCache::new(
            &config.writeback_cache,
            store.clone(),
            execution_cache_metrics,
            BackpressureManager::new_for_tests(),
        )
        .into(),
    )
}

pub type Batch = (Vec<Arc<TransactionOutputs>>, DBBatch);

pub trait ExecutionCacheCommit: Send + Sync {
    /// Build a DBBatch containing the given transaction outputs.
    ///
    /// `checkpoint_sequence_number` is the sequence number of the checkpoint
    /// that contains these transactions; it is stamped onto each newly
    /// written object's `previous_transaction_checkpoint` field.
    fn build_db_batch(
        &self,
        epoch: EpochId,
        checkpoint_sequence_number: CheckpointSequenceNumber,
        digests: &[TransactionDigest],
    ) -> Batch;

    /// Durably commit the outputs of the given transactions to the database.
    /// Will be called by CheckpointExecutor to ensure that transaction outputs
    /// are written durably before marking a checkpoint as finalized.
    fn try_commit_transaction_outputs(
        &self,
        epoch: EpochId,
        batch: Batch,
        digests: &[TransactionDigest],
    ) -> IotaResult;

    /// The first half of [`Self::commit_transaction_outputs`]: writes `batch`
    /// to the database and returns the outputs to pass to
    /// [`Self::flush_committed_transaction_outputs`].
    ///
    /// # Panics
    ///
    /// Panics if the database write fails.
    fn write_transaction_outputs_batch(
        &self,
        batch: Batch,
        digests: &[TransactionDigest],
    ) -> Vec<Arc<TransactionOutputs>>;

    /// The second half of [`Self::commit_transaction_outputs`]: releases the
    /// in-memory copies of outputs that
    /// [`Self::write_transaction_outputs_batch`] wrote. Call it once per
    /// written batch, in the order the batches were written, and before
    /// the epoch's state is cleared.
    ///
    /// Outputs written and not yet flushed stay in memory without counting
    /// as pending, so backpressure does not see them. The checkpoint executor
    /// holds at most `checkpoint_execution_max_concurrency` checkpoints in
    /// that state.
    ///
    /// # Panics
    ///
    /// Panics if called out of that order or for outputs not written.
    fn flush_committed_transaction_outputs(
        &self,
        epoch: EpochId,
        outputs: &[Arc<TransactionOutputs>],
    );

    /// Non-fallible version of `try_commit_transaction_outputs`.
    fn commit_transaction_outputs(
        &self,
        epoch: EpochId,
        batch: Batch,
        digests: &[TransactionDigest],
    ) {
        self.try_commit_transaction_outputs(epoch, batch, digests)
            .expect("storage access failed");
    }

    /// Durably commit a transaction to the database. Used to store any
    /// transactions that cannot be reconstructed at start-up by consensus
    /// replay. Currently the only case of this is RandomnessStateUpdate.
    fn try_persist_transaction(&self, tx: &VerifiedExecutableTransaction) -> IotaResult;

    /// Non-fallible version of `try_persist_transactions`.
    fn persist_transaction(&self, tx: &VerifiedExecutableTransaction) {
        self.try_persist_transaction(tx)
            .expect("storage access failed")
    }

    // Number of pending uncommitted transactions
    fn approximate_pending_transaction_count(&self) -> u64;
}

pub trait ObjectCacheRead: Send + Sync {
    fn try_get_package_object(&self, id: &ObjectId) -> IotaResult<Option<PackageObject>>;

    /// Non-fallible version of `try_get_package_object`.
    fn get_package_object(&self, id: &ObjectId) -> Option<PackageObject> {
        self.try_get_package_object(id)
            .expect("storage access failed")
    }

    fn force_reload_system_packages(&self, system_package_ids: &[ObjectId]);

    fn try_get_object(&self, id: &ObjectId) -> IotaResult<Option<Object>>;

    /// Non-fallible version of `try_get_object`.
    fn get_object(&self, id: &ObjectId) -> Option<Object> {
        self.try_get_object(id).expect("storage access failed")
    }

    fn try_get_objects(&self, objects: &[ObjectId]) -> IotaResult<Vec<Option<Object>>> {
        let mut ret = Vec::with_capacity(objects.len());
        for object_id in objects {
            ret.push(self.try_get_object(object_id)?);
        }
        Ok(ret)
    }

    /// Non-fallible version of `try_get_objects`.
    fn get_objects(&self, objects: &[ObjectId]) -> Vec<Option<Object>> {
        self.try_get_objects(objects)
            .expect("storage access failed")
    }

    fn try_get_latest_object_ref_or_tombstone(
        &self,
        object_id: ObjectId,
    ) -> IotaResult<Option<ObjectReference>>;

    /// Non-fallible version of `try_get_latest_object_ref_or_tombstone`.
    fn get_latest_object_ref_or_tombstone(&self, object_id: ObjectId) -> Option<ObjectReference> {
        self.try_get_latest_object_ref_or_tombstone(object_id)
            .expect("storage access failed")
    }

    fn try_get_latest_object_or_tombstone(
        &self,
        object_id: ObjectId,
    ) -> IotaResult<Option<(ObjectKey, ObjectOrTombstone)>>;

    /// Non-fallible version of `try_get_latest_object_or_tombstone`.
    fn get_latest_object_or_tombstone(
        &self,
        object_id: ObjectId,
    ) -> Option<(ObjectKey, ObjectOrTombstone)> {
        self.try_get_latest_object_or_tombstone(object_id)
            .expect("storage access failed")
    }

    fn try_get_object_by_key(
        &self,
        object_id: &ObjectId,
        version: Version,
    ) -> IotaResult<Option<Object>>;

    /// Non-fallible version of `try_get_object_by_key`.
    fn get_object_by_key(&self, object_id: &ObjectId, version: Version) -> Option<Object> {
        self.try_get_object_by_key(object_id, version)
            .expect("storage access failed")
    }

    /// [`Self::try_get_object_by_key`], or else the version `epoch`'s
    /// historic objects bucket holds, where the commit moves every version a
    /// transaction of that epoch superseded. Reads no other epoch's bucket, so
    /// the answer does not depend on how many epochs the node retains.
    fn try_get_object_by_key_with_historic_fallback(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch: EpochId,
    ) -> IotaResult<Option<Object>>;

    /// The lowest version of `object_id` above `version` that is uncommitted,
    /// the newest in the live table, relocated into `epoch`'s historic objects
    /// bucket, or a tombstone written during `epoch`, and whether it is still
    /// uncommitted: only then can its writer be yet to record its effects.
    /// Reads no other epoch's bucket, but the newest live row may be an
    /// earlier epoch's tombstone, kept only while that epoch is retained: the
    /// caller checks that the writer ran in `epoch`.
    fn try_find_lowest_version_above_in_epoch(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch: EpochId,
    ) -> IotaResult<Option<(Version, bool)>>;

    fn try_multi_get_objects_by_key(
        &self,
        object_keys: &[ObjectKey],
    ) -> IotaResult<Vec<Option<Object>>>;

    /// Non-fallible version of `try_multi_get_objects_by_key`.
    fn multi_get_objects_by_key(&self, object_keys: &[ObjectKey]) -> Vec<Option<Object>> {
        self.try_multi_get_objects_by_key(object_keys)
            .expect("storage access failed")
    }

    fn try_object_exists_by_key(&self, object_id: &ObjectId, version: Version) -> IotaResult<bool>;

    /// Non-fallible version of `try_object_exists_by_key`.
    fn object_exists_by_key(&self, object_id: &ObjectId, version: Version) -> bool {
        self.try_object_exists_by_key(object_id, version)
            .expect("storage access failed")
    }

    fn try_multi_object_exists_by_key(&self, object_keys: &[ObjectKey]) -> IotaResult<Vec<bool>>;

    /// Non-fallible version of `try_multi_object_exists_by_key`.
    fn multi_object_exists_by_key(&self, object_keys: &[ObjectKey]) -> Vec<bool> {
        self.try_multi_object_exists_by_key(object_keys)
            .expect("storage access failed")
    }

    /// Load a list of objects from the store by object reference.
    /// If they exist in the store, they are returned directly.
    /// If any object missing, we try to figure out the best error to return.
    /// If the object we are asking is currently locked at a future version, we
    /// know this transaction is out-of-date and we return a
    /// ObjectVersionUnavailableForConsumption, which indicates this is not
    /// retriable. Otherwise, we return a ObjectNotFound error, which
    /// indicates this is retriable.
    fn try_multi_get_objects_with_more_accurate_error_return(
        &self,
        object_refs: &[ObjectReference],
    ) -> Result<Vec<Object>, IotaError> {
        let objects = self.try_multi_get_objects_by_key(
            &object_refs.iter().map(ObjectKey::from).collect::<Vec<_>>(),
        )?;
        let mut result = Vec::new();
        for (object_opt, object_ref) in objects.into_iter().zip(object_refs) {
            match object_opt {
                None => {
                    let live_objref = self._try_get_live_objref(object_ref.object_id)?;
                    let error = if live_objref.version >= object_ref.version {
                        UserInputError::ObjectVersionUnavailableForConsumption {
                            provided_obj_ref: *object_ref,
                            current_version: live_objref.version,
                        }
                    } else {
                        UserInputError::ObjectNotFound {
                            object_id: object_ref.object_id,
                            version: Some(object_ref.version),
                        }
                    };
                    return Err(IotaError::UserInput { error });
                }
                Some(object) => {
                    result.push(object);
                }
            }
        }
        assert_eq!(result.len(), object_refs.len());
        Ok(result)
    }

    /// Non-fallible version of
    /// `try_multi_get_objects_with_more_accurate_error_return`.
    fn multi_get_objects_with_more_accurate_error_return(
        &self,
        object_refs: &[ObjectReference],
    ) -> Vec<Object> {
        self.try_multi_get_objects_with_more_accurate_error_return(object_refs)
            .expect("storage access failed")
    }

    /// Used by transaction manager to determine if input objects are ready.
    /// Distinct from multi_get_object_by_key because it also consults
    /// markers to handle the case where an object will never become available
    /// (e.g. because it has been received by some other transaction
    /// already).
    fn try_multi_input_objects_available(
        &self,
        keys: &[InputKey],
        receiving_objects: &HashSet<InputKey>,
        epoch: EpochId,
    ) -> Result<Vec<bool>, IotaError> {
        // Cancelled (shared) objects are always available immediately. Filter
        // them out before the version-based check, which would otherwise treat
        // their sentinel versions as a real (never-appearing) version.
        let mut cancelled_results = vec![];
        let mut keys_with_version = vec![];
        let mut keys_without_version = vec![];
        let mut executed_transaction_keys = vec![];
        for (idx, key) in keys.iter().enumerate() {
            if key.is_cancelled() {
                cancelled_results.push((idx, true));
                continue;
            }
            match key {
                InputKey::VersionedObject { id, version } => {
                    keys_with_version.push((idx, key, *id, *version))
                }
                InputKey::Package { id } => keys_without_version.push((idx, *id)),
                InputKey::ExecutedTransaction { digest } => {
                    executed_transaction_keys.push((idx, *digest))
                }
            }
        }

        let mut versioned_results = vec![];
        for ((idx, input_key, id, version), has_key) in keys_with_version.iter().zip(
            self.try_multi_object_exists_by_key(
                &keys_with_version
                    .iter()
                    .map(|(_, _, id, version)| ObjectKey(*id, *version))
                    .collect::<Vec<_>>(),
            )?,
        ) {
            // If the key exists at the specified version, then the object is available.
            if has_key {
                versioned_results.push((*idx, true))
            } else if receiving_objects.contains(input_key) {
                // There could be a more recent version of this object, and the object at the
                // specified version could have already been pruned. In such a case `has_key`
                // will be false, but since this is a receiving object we should
                // mark it as available if we can determine that an object with
                // a version greater than or equal to the specified version
                // exists or was deleted. We will then let mark it as available
                // to let the transaction through so it can fail at execution.
                let is_available = self
                    .try_get_object(id)?
                    .map(|obj| obj.version() >= *version)
                    .unwrap_or(false)
                    || self
                        .try_have_deleted_owned_object_at_version_or_after(id, *version, epoch)?;
                versioned_results.push((*idx, is_available));
            } else if self
                .try_get_deleted_shared_object_previous_tx_digest(id, *version, epoch)?
                .is_some()
            {
                // If the object is an already deleted shared object, mark it as available if
                // the version for that object is in the shared deleted marker
                // table.
                versioned_results.push((*idx, true));
            } else {
                versioned_results.push((*idx, false));
            }
        }

        let unversioned_results = keys_without_version.into_iter().map(|(idx, id)| {
            (
                idx,
                match self
                    .try_get_latest_object_ref_or_tombstone(id)
                    .expect("read cannot fail")
                {
                    None => false,
                    Some(entry) => entry.digest.is_alive(),
                },
            )
        });

        let executed_transaction_results = if executed_transaction_keys.is_empty() {
            vec![]
        } else {
            executed_transaction_keys
                .iter()
                .map(|(idx, _)| *idx)
                .zip(
                    self.try_multi_transactions_executed(
                        &executed_transaction_keys
                            .iter()
                            .map(|(_, digest)| *digest)
                            .collect::<Vec<_>>(),
                    )?,
                )
                .collect()
        };

        let mut results = versioned_results
            .into_iter()
            .chain(unversioned_results)
            .chain(executed_transaction_results)
            .chain(cancelled_results)
            .collect::<Vec<_>>();
        results.sort_by_key(|(idx, _)| *idx);
        Ok(results.into_iter().map(|(_, result)| result).collect())
    }

    /// Whether each transaction has executed, i.e. its effects are available
    /// to a dependent waiting on `InputKey::ExecutedTransaction`. Looked up in
    /// the perpetual store, so a transaction executed in an earlier epoch
    /// counts as executed.
    fn try_multi_transactions_executed(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<bool>>;

    /// Non-fallible version of `try_multi_input_objects_available`.
    fn multi_input_objects_available(
        &self,
        keys: &[InputKey],
        receiving_objects: &HashSet<InputKey>,
        epoch: EpochId,
    ) -> Vec<bool> {
        self.try_multi_input_objects_available(keys, receiving_objects, epoch)
            .expect("storage access failed")
    }

    /// Like `multi_input_objects_available`, but consults only the in-memory
    /// cache (no store reads). Used as a fast-path availability check before
    /// registering for change notifications.
    ///
    /// Implementations MUST NOT read the store: this check runs on the hot
    /// scheduling path and is meant to stay free of store I/O. Reporting an
    /// available input as unavailable is safe — the caller then waits on the
    /// full, marker-aware path, which reads the store.
    fn multi_input_objects_available_cache_only(&self, keys: &[InputKey]) -> Vec<bool>;

    /// Return the object with version less then or eq to the provided seq
    /// number. This is used by indexer to find the correct version of
    /// dynamic field child object. We do not store the version of the child
    /// object, but because of lamport timestamp, we know the child must
    /// have version number less then or eq to the parent.
    fn try_find_object_lt_or_eq_version(
        &self,
        object_id: ObjectId,
        version: Version,
    ) -> IotaResult<Option<Object>>;

    /// Non-fallible version of `try_find_object_lt_or_eq_version`.
    fn find_object_lt_or_eq_version(
        &self,
        object_id: ObjectId,
        version: Version,
    ) -> Option<Object> {
        self.try_find_object_lt_or_eq_version(object_id, version)
            .expect("storage access failed")
    }

    fn try_get_lock(
        &self,
        obj_ref: ObjectReference,
        epoch_store: &AuthorityPerEpochStore,
    ) -> IotaLockResult;

    /// Non-fallible version of `try_get_lock`.
    fn get_lock(
        &self,
        obj_ref: ObjectReference,
        epoch_store: &AuthorityPerEpochStore,
    ) -> ObjectLockStatus {
        self.try_get_lock(obj_ref, epoch_store)
            .expect("storage access failed")
    }

    // This method is considered "private" - only used by
    // multi_get_objects_with_more_accurate_error_return
    fn _try_get_live_objref(&self, object_id: ObjectId) -> IotaResult<ObjectReference>;

    // Check that the given set of objects are live at the given version. This is
    // used as a safety check before execution, and could potentially be deleted
    // or changed to a debug_assert
    fn try_check_owned_objects_are_live(&self, owned_object_refs: &[ObjectReference])
    -> IotaResult;

    /// Non-fallible version of `try_check_owned_objects_are_live`.
    fn check_owned_objects_are_live(&self, owned_object_refs: &[ObjectReference]) {
        self.try_check_owned_objects_are_live(owned_object_refs)
            .expect("storage access failed")
    }

    fn try_get_iota_system_state_object_unsafe(&self) -> IotaResult<IotaSystemState>;

    /// Non-fallible version of `try_get_iota_system_state_object_unsafe`.
    fn get_iota_system_state_object_unsafe(&self) -> IotaSystemState {
        self.try_get_iota_system_state_object_unsafe()
            .expect("storage access failed")
    }

    // Marker methods

    /// Get the marker at a specific version
    fn try_get_marker_value(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch_id: EpochId,
    ) -> IotaResult<Option<MarkerValue>>;

    /// Non-fallible version of `try_get_marker_value`.
    fn get_marker_value(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch_id: EpochId,
    ) -> Option<MarkerValue> {
        self.try_get_marker_value(object_id, version, epoch_id)
            .expect("storage access failed")
    }

    /// Get the latest marker for a given object.
    fn try_get_latest_marker(
        &self,
        object_id: &ObjectId,
        epoch_id: EpochId,
    ) -> IotaResult<Option<(Version, MarkerValue)>>;

    /// Non-fallible version of `try_get_latest_marker`.
    fn get_latest_marker(
        &self,
        object_id: &ObjectId,
        epoch_id: EpochId,
    ) -> Option<(Version, MarkerValue)> {
        self.try_get_latest_marker(object_id, epoch_id)
            .expect("storage access failed")
    }

    /// If the shared object was deleted, return deletion info for the current
    /// live version
    fn try_get_last_shared_object_deletion_info(
        &self,
        object_id: &ObjectId,
        epoch_id: EpochId,
    ) -> IotaResult<Option<(Version, TransactionDigest)>> {
        match self.try_get_latest_marker(object_id, epoch_id)? {
            Some((version, MarkerValue::SharedDeleted(digest))) => Ok(Some((version, digest))),
            _ => Ok(None),
        }
    }

    /// Non-fallible version of `try_get_last_shared_object_deletion_info`.
    fn get_last_shared_object_deletion_info(
        &self,
        object_id: &ObjectId,
        epoch_id: EpochId,
    ) -> Option<(Version, TransactionDigest)> {
        self.try_get_last_shared_object_deletion_info(object_id, epoch_id)
            .expect("storage access failed")
    }

    /// If the shared object was deleted, return deletion info for the specified
    /// version.
    fn try_get_deleted_shared_object_previous_tx_digest(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch_id: EpochId,
    ) -> IotaResult<Option<TransactionDigest>> {
        match self.try_get_marker_value(object_id, version, epoch_id)? {
            Some(MarkerValue::SharedDeleted(digest)) => Ok(Some(digest)),
            _ => Ok(None),
        }
    }

    /// Non-fallible version of
    /// `try_get_deleted_shared_object_previous_tx_digest`.
    fn get_deleted_shared_object_previous_tx_digest(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch_id: EpochId,
    ) -> Option<TransactionDigest> {
        self.try_get_deleted_shared_object_previous_tx_digest(object_id, version, epoch_id)
            .expect("storage access failed")
    }

    fn try_have_received_object_at_version(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch_id: EpochId,
    ) -> IotaResult<bool> {
        match self.try_get_marker_value(object_id, version, epoch_id)? {
            Some(MarkerValue::Received) => Ok(true),
            _ => Ok(false),
        }
    }

    /// Non-fallible version of `try_have_received_object_at_version`.
    fn have_received_object_at_version(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch_id: EpochId,
    ) -> bool {
        self.try_have_received_object_at_version(object_id, version, epoch_id)
            .expect("storage access failed")
    }

    fn try_have_deleted_owned_object_at_version_or_after(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch_id: EpochId,
    ) -> IotaResult<bool> {
        match self.try_get_latest_marker(object_id, epoch_id)? {
            Some((marker_version, MarkerValue::OwnedDeleted)) if marker_version >= version => {
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Non-fallible version of
    /// `try_have_deleted_owned_object_at_version_or_after`.
    fn have_deleted_owned_object_at_version_or_after(
        &self,
        object_id: &ObjectId,
        version: Version,
        epoch_id: EpochId,
    ) -> bool {
        self.try_have_deleted_owned_object_at_version_or_after(object_id, version, epoch_id)
            .expect("storage access failed")
    }

    /// Given a list of input and receiving objects for a transaction,
    /// wait until all of them become available, so that the transaction
    /// can start execution.
    /// `input_and_receiving_keys` contains both input objects and receiving
    /// input objects, including canceled objects. An
    /// `InputKey::ExecutedTransaction` is never notified here; wait for it with
    /// `TransactionCacheRead::notify_read_executed_effects_digests`.
    /// TODO: Eventually this can return the objects read results,
    /// so that execution does not need to load them again.
    fn notify_read_input_objects<'a>(
        &'a self,
        input_and_receiving_keys: &'a [InputKey],
        receiving_keys: &'a HashSet<InputKey>,
        epoch: EpochId,
    ) -> BoxFuture<'a, ()>;
}

pub trait TransactionCacheRead: Send + Sync {
    fn try_multi_get_transaction_blocks(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<Arc<VerifiedTransaction>>>>;

    /// Non-fallible version of `try_multi_get_transaction_blocks`.
    fn multi_get_transaction_blocks(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<Arc<VerifiedTransaction>>> {
        self.try_multi_get_transaction_blocks(digests)
            .expect("storage access failed")
    }

    /// [`Self::try_multi_get_transaction_blocks`] for transactions that can
    /// only be stored under `epoch`, such as those of a checkpoint of that
    /// epoch. A store may answer from that epoch's records alone, so a
    /// transaction stored under another epoch can be reported as absent.
    fn try_multi_get_transaction_blocks_in_epoch(
        &self,
        _epoch: EpochId,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<Arc<VerifiedTransaction>>>> {
        self.try_multi_get_transaction_blocks(digests)
    }

    fn try_get_transaction_block(
        &self,
        digest: &TransactionDigest,
    ) -> IotaResult<Option<Arc<VerifiedTransaction>>> {
        self.try_multi_get_transaction_blocks(&[*digest])
            .map(|mut blocks| {
                blocks
                    .pop()
                    .expect("multi-get must return correct number of items")
            })
    }

    /// Non-fallible version of `try_get_transaction_block`.
    fn get_transaction_block(
        &self,
        digest: &TransactionDigest,
    ) -> Option<Arc<VerifiedTransaction>> {
        self.try_get_transaction_block(digest)
            .expect("storage access failed")
    }

    #[instrument(level = "trace", skip_all)]
    fn try_get_transactions_and_serialized_sizes(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<(VerifiedTransaction, usize)>>> {
        let txns = self.try_multi_get_transaction_blocks(digests)?;
        txns.into_iter()
            .map(|txn| {
                txn.map(|txn| {
                    // Note: if the transaction is read from the db, we are wasting some
                    // effort relative to reading the raw bytes from the db instead of
                    // calling serialized_size. However, transactions should usually be
                    // fetched from cache.
                    match txn.serialized_size() {
                        Ok(size) => Ok(((*txn).clone(), size)),
                        Err(e) => Err(e),
                    }
                })
                .transpose()
            })
            .collect::<Result<Vec<_>, _>>()
    }

    /// Non-fallible version of `try_get_transactions_and_serialized_sizes`.
    fn get_transactions_and_serialized_sizes(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<(VerifiedTransaction, usize)>> {
        self.try_get_transactions_and_serialized_sizes(digests)
            .expect("storage access failed")
    }

    fn try_multi_get_executed_effects_digests(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<TransactionEffectsDigest>>>;

    /// Non-fallible version of `try_multi_get_executed_effects_digests`.
    fn multi_get_executed_effects_digests(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEffectsDigest>> {
        self.try_multi_get_executed_effects_digests(digests)
            .expect("storage access failed")
    }

    /// [`Self::try_multi_get_executed_effects_digests`] for transactions that
    /// can only have been executed in `epoch`, such as those of a checkpoint
    /// of that epoch. A store may answer from that epoch's records alone, so
    /// a transaction executed in another epoch can be reported as not
    /// executed.
    fn try_multi_get_executed_effects_digests_in_epoch(
        &self,
        _epoch: EpochId,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<TransactionEffectsDigest>>> {
        self.try_multi_get_executed_effects_digests(digests)
    }

    /// Non-fallible version of
    /// `try_multi_get_executed_effects_digests_in_epoch`.
    fn multi_get_executed_effects_digests_in_epoch(
        &self,
        epoch: EpochId,
        digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEffectsDigest>> {
        self.try_multi_get_executed_effects_digests_in_epoch(epoch, digests)
            .expect("storage access failed")
    }

    /// [`Self::try_multi_get_executed_effects_digests()`] for transactions
    /// that cannot have been executed before `epoch`, such as those scheduled
    /// in it. A store may answer from the records of `epoch` and later epochs
    /// alone. It may also remember the digests it does not find there as not
    /// executed, for later reads of any epoch, so a transaction executed
    /// before `epoch` must not be passed.
    fn try_multi_get_executed_effects_digests_since_epoch(
        &self,
        _epoch: EpochId,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<TransactionEffectsDigest>>> {
        self.try_multi_get_executed_effects_digests(digests)
    }

    /// Non-fallible version of
    /// [`Self::try_multi_get_executed_effects_digests_since_epoch()`].
    fn multi_get_executed_effects_digests_since_epoch(
        &self,
        epoch: EpochId,
        digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEffectsDigest>> {
        self.try_multi_get_executed_effects_digests_since_epoch(epoch, digests)
            .expect("storage access failed")
    }

    fn try_is_tx_already_executed(&self, digest: &TransactionDigest) -> IotaResult<bool> {
        self.try_multi_get_executed_effects_digests(&[*digest])
            .map(|mut digests| {
                digests
                    .pop()
                    .expect("multi-get must return correct number of items")
                    .is_some()
            })
    }

    /// Non-fallible version of `try_is_tx_already_executed`.
    fn is_tx_already_executed(&self, digest: &TransactionDigest) -> bool {
        self.try_is_tx_already_executed(digest)
            .expect("storage access failed")
    }

    /// [`Self::try_is_tx_already_executed()`] for a transaction that cannot
    /// have been executed before `epoch`; see
    /// [`Self::try_multi_get_executed_effects_digests_since_epoch()`].
    fn try_is_tx_already_executed_since_epoch(
        &self,
        epoch: EpochId,
        digest: &TransactionDigest,
    ) -> IotaResult<bool> {
        self.try_multi_get_executed_effects_digests_since_epoch(epoch, &[*digest])
            .map(|mut digests| {
                digests
                    .pop()
                    .expect("multi-get must return correct number of items")
                    .is_some()
            })
    }

    /// Non-fallible version of
    /// [`Self::try_is_tx_already_executed_since_epoch()`].
    fn is_tx_already_executed_since_epoch(
        &self,
        epoch: EpochId,
        digest: &TransactionDigest,
    ) -> bool {
        self.try_is_tx_already_executed_since_epoch(epoch, digest)
            .expect("storage access failed")
    }

    fn try_multi_get_executed_effects(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<TransactionEffects>>> {
        let effects_digests = self.try_multi_get_executed_effects_digests(digests)?;
        assert_eq!(effects_digests.len(), digests.len());

        let mut results = vec![None; digests.len()];
        let mut fetch_digests = Vec::with_capacity(digests.len());
        let mut fetch_indices = Vec::with_capacity(digests.len());

        for (i, digest) in effects_digests.into_iter().enumerate() {
            if let Some(digest) = digest {
                fetch_digests.push(digest);
                fetch_indices.push(i);
            }
        }

        let effects = self.try_multi_get_effects(&fetch_digests)?;
        for (i, effects) in fetch_indices.into_iter().zip(effects) {
            results[i] = effects;
        }

        Ok(results)
    }

    /// Non-fallible version of `try_multi_get_executed_effects`.
    fn multi_get_executed_effects(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEffects>> {
        self.try_multi_get_executed_effects(digests)
            .expect("storage access failed")
    }

    fn try_get_executed_effects(
        &self,
        digest: &TransactionDigest,
    ) -> IotaResult<Option<TransactionEffects>> {
        self.try_multi_get_executed_effects(&[*digest])
            .map(|mut effects| {
                effects
                    .pop()
                    .expect("multi-get must return correct number of items")
            })
    }

    /// Non-fallible version of `try_get_executed_effects`.
    fn get_executed_effects(&self, digest: &TransactionDigest) -> Option<TransactionEffects> {
        self.try_get_executed_effects(digest)
            .expect("storage access failed")
    }

    /// [`Self::try_get_executed_effects()`] for a transaction that cannot have
    /// been executed before `epoch`; see
    /// [`Self::try_multi_get_executed_effects_digests_since_epoch()`].
    fn try_get_executed_effects_since_epoch(
        &self,
        epoch: EpochId,
        digest: &TransactionDigest,
    ) -> IotaResult<Option<TransactionEffects>> {
        let effects_digest = self
            .try_multi_get_executed_effects_digests_since_epoch(epoch, &[*digest])?
            .pop()
            .expect("multi-get must return correct number of items");

        match effects_digest {
            Some(effects_digest) => self.try_get_effects(&effects_digest),
            None => Ok(None),
        }
    }

    fn try_multi_get_effects(
        &self,
        digests: &[TransactionEffectsDigest],
    ) -> IotaResult<Vec<Option<TransactionEffects>>>;

    /// Non-fallible version of `try_multi_get_effects`.
    fn multi_get_effects(
        &self,
        digests: &[TransactionEffectsDigest],
    ) -> Vec<Option<TransactionEffects>> {
        self.try_multi_get_effects(digests)
            .expect("storage access failed")
    }

    /// [`Self::try_multi_get_effects`] for effects that can only be stored
    /// under `epoch`, such as those of a checkpoint of that epoch. A store may
    /// answer from that epoch's records alone, so effects stored under
    /// another epoch can be reported as absent.
    fn try_multi_get_effects_in_epoch(
        &self,
        _epoch: EpochId,
        digests: &[TransactionEffectsDigest],
    ) -> IotaResult<Vec<Option<TransactionEffects>>> {
        self.try_multi_get_effects(digests)
    }

    fn try_get_effects(
        &self,
        digest: &TransactionEffectsDigest,
    ) -> IotaResult<Option<TransactionEffects>> {
        self.try_multi_get_effects(&[*digest]).map(|mut effects| {
            effects
                .pop()
                .expect("multi-get must return correct number of items")
        })
    }

    /// Non-fallible version of `try_get_effects`.
    fn get_effects(&self, digest: &TransactionEffectsDigest) -> Option<TransactionEffects> {
        self.try_get_effects(digest).expect("storage access failed")
    }

    /// The attestation records of `digests`, which can only have been executed
    /// in `epoch`: `None` for an unattested transaction or one executed in
    /// another epoch.
    fn try_multi_get_attestation_records_in_epoch(
        &self,
        epoch: EpochId,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<AttestationRecord>>>;

    /// Non-fallible version of `try_multi_get_attestation_records_in_epoch`.
    fn multi_get_attestation_records_in_epoch(
        &self,
        epoch: EpochId,
        digests: &[TransactionDigest],
    ) -> Vec<Option<AttestationRecord>> {
        self.try_multi_get_attestation_records_in_epoch(epoch, digests)
            .expect("storage access failed")
    }

    fn try_multi_get_events(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<TransactionEvents>>>;

    /// Non-fallible version of `try_multi_get_events`.
    fn multi_get_events(&self, digests: &[TransactionDigest]) -> Vec<Option<TransactionEvents>> {
        self.try_multi_get_events(digests)
            .expect("storage access failed")
    }

    fn try_get_events(&self, digest: &TransactionDigest) -> IotaResult<Option<TransactionEvents>> {
        self.try_multi_get_events(&[*digest]).map(|mut events| {
            events
                .pop()
                .expect("multi-get must return correct number of items")
        })
    }

    /// Non-fallible version of `try_get_events`.
    fn get_events(&self, digest: &TransactionDigest) -> Option<TransactionEvents> {
        self.try_get_events(digest).expect("storage access failed")
    }

    fn try_notify_read_executed_effects_digests<'a>(
        &'a self,
        task_name: &'static str,
        digests: &'a [TransactionDigest],
    ) -> BoxFuture<'a, IotaResult<Vec<TransactionEffectsDigest>>>;

    /// Non-fallible version of `try_notify_read_executed_effects_digests`.
    fn notify_read_executed_effects_digests<'a>(
        &'a self,
        task_name: &'static str,
        digests: &'a [TransactionDigest],
    ) -> BoxFuture<'a, Vec<TransactionEffectsDigest>> {
        Box::pin(async move {
            self.try_notify_read_executed_effects_digests(task_name, digests)
                .await
                .expect("storage access failed")
        })
    }

    /// Wait until the effects of the given transactions are available and
    /// return them. WARNING: If calling this on a transaction that could be
    /// reverted, you must be sure that this function cannot be called
    /// during reconfiguration. The best way to do this is to wrap your
    /// future in EpochStore::within_alive_epoch. Holding an
    /// ExecutionLockReadGuard would also prevent reconfig from happening while
    /// waiting, but this is very dangerous, as it could prevent
    /// reconfiguration from ever occurring!
    ///
    /// Returns an error if any of the requested effects have been pruned from
    /// the database.
    fn try_notify_read_executed_effects<'a>(
        &'a self,
        task_name: &'static str,
        digests: &'a [TransactionDigest],
    ) -> BoxFuture<'a, IotaResult<Vec<TransactionEffects>>> {
        async move {
            let effects_digests = self
                .try_notify_read_executed_effects_digests(task_name, digests)
                .await?;
            self.try_multi_get_effects(&effects_digests)?
                .into_iter()
                .zip(digests)
                .map(|(effects, digest)| {
                    effects.ok_or(IotaError::TransactionEffectsNotFound { digest: *digest })
                })
                .collect()
        }
        .boxed()
    }

    /// Non-fallible version of `try_notify_read_executed_effects`.
    ///
    /// Panics if any of the requested effects are not found. For paths where
    /// effects may have been pruned, use `try_notify_read_executed_effects`.
    fn notify_read_executed_effects_for_testing<'a>(
        &'a self,
        task_name: &'static str,
        digests: &'a [TransactionDigest],
    ) -> BoxFuture<'a, Vec<TransactionEffects>> {
        Box::pin(async move {
            self.try_notify_read_executed_effects(task_name, digests)
                .await
                .unwrap_or_else(|e| panic!("effects must exist: {e}"))
        })
    }
}

pub trait ExecutionCacheWrite: Send + Sync {
    /// Write the output of a transaction.
    ///
    /// Because of the child object consistency rule (readers that observe
    /// parents must observe all children of that parent, up to the parent's
    /// version bound), implementations of this method must not write any
    /// top-level (address-owned or shared) objects before they have written all
    /// of the object-owned objects (i.e. child objects) in the `objects` list.
    ///
    /// In the future, we may modify this method to expose finer-grained
    /// information about parent/child relationships. (This may be
    /// especially necessary for distributed object storage, but is unlikely
    /// to be an issue before we tackle that problem).
    ///
    /// This function may evict the mutable input objects (and successfully
    /// received objects) of transaction from the cache, since they cannot
    /// be read by any other transaction.
    ///
    /// Any write performed by this method immediately notifies any waiter that
    /// has previously called notify_read_objects_for_execution or
    /// notify_read_objects_for_signing for the object in question.
    fn try_write_transaction_outputs(
        &self,
        epoch_id: EpochId,
        tx_outputs: Arc<TransactionOutputs>,
    ) -> IotaResult;

    /// Writes a single object entry directly to the cache, for tests that need
    /// to make an input object available without constructing full transaction
    /// outputs. Notifies any waiter (e.g. the execution scheduler) registered
    /// for the object.
    #[cfg(test)]
    fn write_object_entry_for_test(&self, object: Object);

    /// Non-fallible version of `try_write_transaction_outputs`.
    fn write_transaction_outputs(&self, epoch_id: EpochId, tx_outputs: Arc<TransactionOutputs>) {
        self.try_write_transaction_outputs(epoch_id, tx_outputs)
            .expect("storage access failed")
    }

    /// Attempt to acquire object locks for all of the owned input locks.
    fn try_acquire_transaction_locks(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        owned_input_objects: &[ObjectReference],
        transaction: VerifiedSignedTransaction,
    ) -> IotaResult;

    /// Non-fallible version of `try_acquire_transaction_locks`.
    fn acquire_transaction_locks(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        owned_input_objects: &[ObjectReference],
        transaction: VerifiedSignedTransaction,
    ) {
        self.try_acquire_transaction_locks(epoch_store, owned_input_objects, transaction)
            .expect("storage access failed")
    }

    /// Validates that all owned input objects exist and their versions/digests
    /// match the live objects. Does not acquire any locks.
    fn validate_owned_object_versions(&self, owned_input_objects: &[ObjectReference])
    -> IotaResult;
}

pub trait CheckpointCache: Send + Sync {
    // TODO: In addition to the methods below, this will eventually
    // include access to the CheckpointStore.

    // Note, the methods below were deemed deprecated before.
    // Currently, they are only used to implement `get_transaction_block`
    // for JSON RPC `ReadApi`.

    fn try_get_transaction_perpetual_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> IotaResult<Option<(EpochId, CheckpointSequenceNumber)>>;

    /// Non-fallible version of `try_get_transaction_perpetual_checkpoint`.
    fn get_transaction_perpetual_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> Option<(EpochId, CheckpointSequenceNumber)> {
        self.try_get_transaction_perpetual_checkpoint(digest)
            .expect("storage access failed")
    }

    fn try_multi_get_transactions_perpetual_checkpoints(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<(EpochId, CheckpointSequenceNumber)>>>;

    /// Non-fallible version of
    /// `try_multi_get_transactions_perpetual_checkpoints`.
    fn multi_get_transactions_perpetual_checkpoints(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<(EpochId, CheckpointSequenceNumber)>> {
        self.try_multi_get_transactions_perpetual_checkpoints(digests)
            .expect("storage access failed")
    }

    fn try_insert_finalized_transactions_perpetual_checkpoints(
        &self,
        digests: &[TransactionDigest],
        epoch: EpochId,
        sequence: CheckpointSequenceNumber,
    ) -> IotaResult;

    /// Non-fallible version of
    /// `try_insert_finalized_transactions_perpetual_checkpoints`.
    fn insert_finalized_transactions_perpetual_checkpoints(
        &self,
        digests: &[TransactionDigest],
        epoch: EpochId,
        sequence: CheckpointSequenceNumber,
    ) {
        self.try_insert_finalized_transactions_perpetual_checkpoints(digests, epoch, sequence)
            .expect("storage access failed")
    }
}

pub trait ExecutionCacheReconfigAPI: Send + Sync {
    fn try_insert_genesis_object(&self, object: Object) -> IotaResult;

    /// Non-fallible version of `try_insert_genesis_object`.
    fn insert_genesis_object(&self, object: Object) {
        self.try_insert_genesis_object(object)
            .expect("storage access failed")
    }

    fn try_bulk_insert_genesis_objects(&self, objects: &[Object]) -> IotaResult;

    /// Non-fallible version of `try_bulk_insert_genesis_objects`.
    fn bulk_insert_genesis_objects(&self, objects: &[Object]) {
        self.try_bulk_insert_genesis_objects(objects)
            .expect("storage access failed")
    }

    fn try_revert_state_update(&self, digest: &TransactionDigest) -> IotaResult;

    /// Non-fallible version of `try_revert_state_update`.
    fn revert_state_update(&self, digest: &TransactionDigest) {
        self.try_revert_state_update(digest)
            .expect("storage access failed")
    }

    fn try_set_epoch_start_configuration(
        &self,
        epoch_start_config: &EpochStartConfiguration,
    ) -> IotaResult;

    /// Non-fallible version of `try_set_epoch_start_configuration`.
    fn set_epoch_start_configuration(&self, epoch_start_config: &EpochStartConfiguration) {
        self.try_set_epoch_start_configuration(epoch_start_config)
            .expect("storage access failed")
    }

    fn update_epoch_flags_metrics(&self, old: &[EpochFlag], new: &[EpochFlag]);

    fn clear_state_end_of_epoch(&self, execution_guard: &ExecutionLockWriteGuard<'_>);

    /// Drops the marker buckets of every epoch below `new_epoch`. Call once
    /// the scheduler and the execution lock are on `new_epoch`, so that no
    /// read of an earlier epoch's markers can still follow.
    fn expire_epoch_markers(
        &self,
        new_epoch: EpochId,
        execution_guard: &ExecutionLockWriteGuard<'_>,
    ) -> IotaResult<()>;

    fn try_expensive_check_iota_conservation(
        &self,
        old_epoch_store: &AuthorityPerEpochStore,
        epoch_supply_change: Option<i64>,
    ) -> IotaResult;

    /// Non-fallible version of `try_expensive_check_iota_conservation`.
    fn expensive_check_iota_conservation(
        &self,
        old_epoch_store: &AuthorityPerEpochStore,
        epoch_supply_change: Option<i64>,
    ) {
        self.try_expensive_check_iota_conservation(old_epoch_store, epoch_supply_change)
            .expect("storage access failed")
    }
}

// StateSyncAPI is for writing any data that was not the result of transaction
// execution, but that arrived via state sync. The fact that it came via state
// sync implies that it is certified output, and can be immediately persisted to
// the store.
pub trait StateSyncAPI: Send + Sync {
    fn try_insert_transaction_and_effects(
        &self,
        transaction: &VerifiedTransaction,
        transaction_effects: &TransactionEffects,
    ) -> IotaResult;

    /// Non-fallible version of `try_insert_transaction_and_effects`.
    fn insert_transaction_and_effects(
        &self,
        transaction: &VerifiedTransaction,
        transaction_effects: &TransactionEffects,
    ) {
        self.try_insert_transaction_and_effects(transaction, transaction_effects)
            .expect("storage access failed")
    }

    fn try_multi_insert_transaction_and_effects(
        &self,
        transactions_and_effects: &[VerifiedExecutionData],
    ) -> IotaResult;

    /// Non-fallible version of `try_multi_insert_transaction_and_effects`.
    fn multi_insert_transaction_and_effects(
        &self,
        transactions_and_effects: &[VerifiedExecutionData],
    ) {
        self.try_multi_insert_transaction_and_effects(transactions_and_effects)
            .expect("storage access failed");
    }
}

pub trait TestingAPI: Send + Sync {
    fn database_for_testing(&self) -> Arc<AuthorityStore>;

    /// Drops the committed versions of `id` held in memory, so the next read
    /// of a committed version goes to the database.
    #[cfg(test)]
    fn evict_committed_object_for_testing(&self, id: &ObjectId);

    /// Drops the cached copies of committed data, so that reads issued
    /// afterwards answer from the store.
    fn clear_caches_for_testing(&self);

    /// The executed transactions whose outputs are not committed yet.
    #[cfg(test)]
    fn uncommitted_transactions_for_testing(&self) -> Vec<TransactionDigest>;
}

pub trait ExecutionCacheAPI:
    ObjectCacheRead
    + ExecutionCacheWrite
    + ExecutionCacheCommit
    + ExecutionCacheReconfigAPI
    + CheckpointCache
    + StateSyncAPI
{
}
