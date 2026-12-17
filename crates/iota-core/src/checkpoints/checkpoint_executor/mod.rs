// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! CheckpointExecutor is a Node component that executes all checkpoints for the
//! given epoch. It acts as a Consumer to StateSync
//! for newly synced checkpoints, taking these checkpoints and
//! scheduling and monitoring their execution. Its primary goal is to allow
//! for catching up to the current checkpoint sequence number of the network
//! as quickly as possible so that a newly joined, or recovering Node can
//! participate in a timely manner. To that end, CheckpointExecutor attempts
//! to saturate the CPU with executor tasks (one per checkpoint), each of which
//! handle scheduling and awaiting checkpoint transaction execution.
//!
//! CheckpointExecutor is made recoverable in the event of Node shutdown by way
//! of a watermark, highest_executed_checkpoint, which is guaranteed to be
//! updated sequentially in order, despite checkpoints themselves potentially
//! being executed nonsequentially and in parallel. CheckpointExecutor
//! parallelizes checkpoints of the same epoch as much as possible.
//! CheckpointExecutor enforces the invariant that if `run` returns
//! successfully, we have reached the end of epoch. This allows us to use it as
//! a signal for reconfig.

use std::{
    collections::BTreeSet,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use futures::{StreamExt, TryStreamExt};
use iota_common::{debug_fatal, fatal};
use iota_config::node::{CheckpointExecutorConfig, RunWithRange};
use iota_macros::{fail_point, fail_point_async};
use iota_sdk_types::{
    CheckpointContents, CheckpointSummary, RandomnessRound, TransactionDigest, TransactionEffects,
    TransactionEffectsDigest, TransactionKind,
};
use iota_types::{
    attestation::{AttestationRecord, AttestationTotals, AttestationVerdict},
    base_types::{AuthorityName, ExecutionData},
    committee::{Committee, EpochId},
    effects::TransactionEffectsAPI,
    executable_transaction::VerifiedExecutableTransaction,
    full_checkpoint_content::CheckpointData,
    global_state_hash::GlobalStateHash,
    messages_checkpoint::{
        CheckpointContentsExt, CheckpointSequenceNumber, CheckpointSummaryExt,
        CheckpointVersionSpecificData, FullCheckpointContents, VerifiedCheckpoint,
    },
    transaction::{SenderSignedTransactionAPI, TransactionAPI, VerifiedTransaction},
};
use parking_lot::Mutex;
use tap::{TapFallible, TapOptional};
use tokio::task::JoinError;
use tracing::{debug, info, instrument, warn};

use crate::{
    authority::{
        AuthorityState, ExecutionEnv, attestation::attestors_taking_whole_score,
        authority_per_epoch_store::AuthorityPerEpochStore, backpressure::BackpressureManager,
        shared_object_version_manager::gas_object_cancellation_version_from_effects,
    },
    checkpoint_progress_tracker::CheckpointProgressTracker,
    checkpoints::CheckpointStore,
    execution_cache::{ObjectCacheRead, TransactionCacheRead},
    execution_scheduler::{
        ExecutionSchedulerAPI, ExecutionSchedulerWrapper, transaction_manager::AttestationSource,
    },
    global_state_hasher::GlobalStateHasher,
};

mod data_ingestion_handler;
pub mod metrics;
pub(crate) mod utils;

#[cfg(test)]
pub(crate) mod tests;

use data_ingestion_handler::{
    load_checkpoint_data, load_epoch_boundary_data, store_checkpoint_locally,
};
use metrics::CheckpointExecutorMetrics;
use utils::*;

type CheckpointDataSender = Box<dyn Fn(&CheckpointData) + Send + Sync>;

#[derive(PartialEq, Eq, Debug)]
pub enum StopReason {
    EpochComplete,
    RunWithRangeCondition,
    /// The tokio runtime is shutting down and cancelled checkpoint execution
    /// work.
    RuntimeShutdown,
}

pub(crate) struct CheckpointExecutionData {
    pub checkpoint: VerifiedCheckpoint,
    pub checkpoint_contents: CheckpointContents,
    pub tx_digests: Vec<TransactionDigest>,
    pub fx_digests: Vec<TransactionEffectsDigest>,
    /// Parsed once from the summary.
    pub version_specific_data: Option<CheckpointVersionSpecificData>,
}

impl CheckpointExecutionData {
    /// The records the summary certifies, one slot per transaction in contents
    /// order; `None` where the attestation was valid or there was none.
    ///
    /// # Panics
    ///
    /// If a certified entry lies outside the checkpoint, which a certified
    /// checkpoint cannot do without a protocol bug.
    fn certified_attestations(&self) -> Vec<Option<AttestationRecord>> {
        let mut records = vec![None; self.tx_digests.len()];
        if let Some(CheckpointVersionSpecificData::V2(data)) = &self.version_specific_data {
            for entry in &data.attestation_entries {
                let slot = records
                    .get_mut(entry.position as usize)
                    .expect("a certified entry position is within the checkpoint");
                *slot = Some(entry.record);
            }
        }
        records
    }

    /// Whether the summary certifies a refuted record. Only such a record
    /// changes the epoch's totals.
    fn certifies_refuted_record(&self) -> bool {
        self.version_specific_data.as_ref().is_some_and(|data| {
            data.attestation_entries()
                .iter()
                .any(|entry| matches!(entry.record.verdict, AttestationVerdict::Refuted { .. }))
        })
    }
}

pub(crate) struct CheckpointTransactionData {
    pub transactions: Vec<VerifiedExecutableTransaction>,
    pub effects: Vec<TransactionEffects>,
}

pub(crate) struct CheckpointExecutionState {
    pub data: CheckpointExecutionData,
    state_hash: Option<GlobalStateHash>,
    full_data: Option<CheckpointData>,
}

impl CheckpointExecutionState {
    pub fn new(data: CheckpointExecutionData) -> Self {
        Self {
            data,
            state_hash: None,
            full_data: None,
        }
    }

    pub fn new_with_global_state_hash(
        data: CheckpointExecutionData,
        hash: GlobalStateHash,
    ) -> Self {
        Self {
            data,
            state_hash: Some(hash),
            full_data: None,
        }
    }
}

macro_rules! finish_stage {
    ($handle:expr, $stage:ident) => {
        $handle.finish_stage(PipelineStage::$stage).await;
    };
}

pub struct CheckpointExecutor {
    epoch_store: Arc<AuthorityPerEpochStore>,
    state: Arc<AuthorityState>,
    checkpoint_store: Arc<CheckpointStore>,
    object_cache_reader: Arc<dyn ObjectCacheRead>,
    transaction_cache_reader: Arc<dyn TransactionCacheRead>,
    execution_scheduler: Arc<ExecutionSchedulerWrapper>,
    global_state_hasher: Arc<GlobalStateHasher>,
    backpressure_manager: Arc<BackpressureManager>,
    config: CheckpointExecutorConfig,
    metrics: Arc<CheckpointExecutorMetrics>,
    tps_estimator: Mutex<TPSEstimator>,
    checkpoint_progress_tracker: Option<Arc<CheckpointProgressTracker>>,
    data_sender: Option<CheckpointDataSender>,
    /// The next synced checkpoint whose randomness has not been forwarded
    /// yet; `CheckpointSequenceNumber::MAX` once every synced checkpoint of
    /// this epoch has been.
    next_randomness_to_forward: Mutex<CheckpointSequenceNumber>,
    /// Whether this executor has executed a checkpoint yet.
    executed_any_checkpoint: AtomicBool,
}

impl CheckpointExecutor {
    pub fn new(
        epoch_store: Arc<AuthorityPerEpochStore>,
        checkpoint_store: Arc<CheckpointStore>,
        state: Arc<AuthorityState>,
        global_state_hasher: Arc<GlobalStateHasher>,
        backpressure_manager: Arc<BackpressureManager>,
        config: CheckpointExecutorConfig,
        metrics: Arc<CheckpointExecutorMetrics>,
        data_sender: Option<CheckpointDataSender>,
        checkpoint_progress_tracker: Option<Arc<CheckpointProgressTracker>>,
    ) -> Self {
        Self {
            epoch_store,
            state: state.clone(),
            checkpoint_store,
            object_cache_reader: state.get_object_cache_reader().clone(),
            transaction_cache_reader: state.get_transaction_cache_reader().clone(),
            execution_scheduler: state.execution_scheduler().clone(),
            global_state_hasher,
            backpressure_manager,
            config,
            metrics,
            tps_estimator: Mutex::new(TPSEstimator::default()),
            checkpoint_progress_tracker,
            data_sender,
            next_randomness_to_forward: Mutex::new(0),
            executed_any_checkpoint: AtomicBool::new(false),
        }
    }

    pub fn new_for_tests(
        epoch_store: Arc<AuthorityPerEpochStore>,
        checkpoint_store: Arc<CheckpointStore>,
        state: Arc<AuthorityState>,
        global_state_hasher: Arc<GlobalStateHasher>,
    ) -> Self {
        Self::new(
            epoch_store,
            checkpoint_store.clone(),
            state,
            global_state_hasher,
            BackpressureManager::new_from_checkpoint_store(&checkpoint_store),
            Default::default(),
            CheckpointExecutorMetrics::new_for_tests(),
            None, // No callback for data
            None, // No progress tracker for tests
        )
    }

    // Gets the next checkpoint to schedule for execution. If the epoch is already
    // completed, returns None.
    fn get_next_to_schedule(&self) -> Option<CheckpointSequenceNumber> {
        // Decide the first checkpoint to schedule for execution.
        // If we haven't executed anything in the past, we schedule checkpoint 0.
        // Otherwise we schedule the one after highest executed.
        let highest_executed = self
            .checkpoint_store
            .get_highest_executed_checkpoint()
            .unwrap();

        if let Some(highest_executed) = &highest_executed {
            if self.epoch_store.epoch() == highest_executed.epoch()
                && highest_executed.is_last_checkpoint_of_epoch()
            {
                // We can arrive at this point if we bump the highest_executed_checkpoint
                // watermark, and then crash before completing reconfiguration.
                info!(seq = ?highest_executed.sequence_number, "final checkpoint of epoch has already been executed");
                return None;
            }
        }

        Some(
            highest_executed
                .as_ref()
                .map(|c| c.sequence_number() + 1)
                .unwrap_or_else(|| {
                    // TODO this invariant may no longer hold once we introduce snapshots
                    assert_eq!(self.epoch_store.epoch(), 0);
                    // we need to execute the genesis checkpoint
                    0
                }),
        )
    }

    /// Execute all checkpoints for the current epoch, ensuring that the node
    /// has not forked, and return when finished.
    /// If `run_with_range` is set, execution will stop early.
    #[instrument(level = "error", skip_all, fields(epoch = ?self.epoch_store.epoch()))]
    pub async fn run_epoch(self, run_with_range: Option<RunWithRange>) -> StopReason {
        let _metrics_scope = iota_metrics::monitored_scope("CheckpointExecutor::run_epoch");
        info!(?run_with_range, "CheckpointExecutor::run_epoch");
        debug!(
            "Checkpoint executor running for epoch {:?}",
            self.epoch_store.epoch(),
        );

        // check if we want to run this epoch based on RunWithRange condition value
        // we want to be inclusive of the defined RunWithRangeEpoch::Epoch
        // i.e Epoch(N) means we will execute epoch N and stop when reaching N+1
        if run_with_range.is_some_and(|rwr| rwr.is_epoch_gt(self.epoch_store.epoch())) {
            info!("RunWithRange condition satisfied at {:?}", run_with_range,);
            return StopReason::RunWithRangeCondition;
        };

        self.metrics
            .checkpoint_exec_epoch
            .set(self.epoch_store.epoch() as i64);
        // The totals start empty in every epoch, and the hostnames are those
        // of the epoch's committee.
        self.metrics.attestation_certified_totals.reset();

        let Some(next_to_schedule) = self.get_next_to_schedule() else {
            return StopReason::EpochComplete;
        };
        self.seed_cut_off_attestors();

        let this = Arc::new(self);

        let concurrency = std::env::var("IOTA_CHECKPOINT_EXECUTION_MAX_CONCURRENCY")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(this.config.checkpoint_execution_max_concurrency);

        let pipeline_stages = PipelineStages::new(
            next_to_schedule,
            this.metrics.clone(),
            this.checkpoint_progress_tracker.clone(),
        );

        let final_checkpoint_executed = stream_synced_checkpoints(
            this.checkpoint_store.clone(),
            next_to_schedule,
            run_with_range.and_then(|rwr| rwr.into_checkpoint_bound()),
        )
        // Checkpoint loading and execution is parallelized: each
        // checkpoint's task loads its transaction data before awaiting
        // admission to the ordered pipeline stages.
        .map(|checkpoint| {
            let this = this.clone();
            let pipeline_stages = pipeline_stages.clone();
            async move {
                let seq = checkpoint.sequence_number();
                let pipeline_handle = async move { pipeline_stages.handle(seq).await };
                tokio::spawn(this.execute_checkpoint(checkpoint, pipeline_handle))
                    .await
                    .and_then(|result| result)
            }
        })
        .buffered(concurrency)
        // Take the last value from the stream to determine if we completed the epoch
        .try_fold(false, |state, is_final_checkpoint| async move {
            assert!(!state, "Cannot execute checkpoint after epoch end");
            Ok(is_final_checkpoint)
        })
        .await;

        match final_checkpoint_executed {
            Ok(true) => StopReason::EpochComplete,
            Ok(false) => StopReason::RunWithRangeCondition,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            // Tasks are only cancelled when the runtime shuts down.
            Err(e) => {
                info!("Checkpoint execution cancelled by runtime shutdown: {e}");
                StopReason::RuntimeShutdown
            }
        }
    }
}

impl CheckpointExecutor {
    /// Load all data for a checkpoint, ensure all transactions are executed,
    /// and check for forks.
    #[instrument(level = "debug", skip_all, fields(seq = ?checkpoint.sequence_number()))]
    async fn execute_checkpoint(
        self: Arc<Self>,
        checkpoint: VerifiedCheckpoint,
        pipeline_handle: impl Future<Output = PipelineHandle> + Send,
    ) -> Result<bool /* is final checkpoint */, JoinError> {
        debug!("executing checkpoint");
        let sequence_number = checkpoint.sequence_number;
        let is_last_checkpoint_of_epoch = checkpoint.is_last_checkpoint_of_epoch();
        if is_last_checkpoint_of_epoch {
            self.epoch_store.record_epoch_close_stage(
                "last_checkpoint_execution_started",
                std::time::Instant::now(),
            );
        }

        checkpoint.report_checkpoint_age(&self.metrics.checkpoint_contents_age);
        self.backpressure_manager
            .update_highest_certified_checkpoint(sequence_number);

        // Load the transaction data before awaiting admission to the
        // pipeline: it reads only state-sync-written data (contents,
        // transactions, and expected effects), so it can run in parallel
        // across the buffered checkpoints instead of inside the ordered
        // ExecuteTransactions stage. The clone is needed because the
        // locally-built-checkpoint path below wants the checkpoint too.
        let loaded = (self.state.is_fullnode(&self.epoch_store) || is_last_checkpoint_of_epoch)
            .then(|| {
                let _scope = iota_metrics::monitored_scope(
                    "CheckpointExecutor::load_checkpoint_transactions",
                );
                self.load_checkpoint_transactions(checkpoint.clone())
            });

        let mut pipeline_handle = pipeline_handle.await;

        if is_last_checkpoint_of_epoch && sequence_number > 0 {
            let _wait_for_previous_checkpoints_guard =
                iota_metrics::monitored_scope("CheckpointExecutor::wait_for_previous_checkpoints");

            info!(
                "Reached end of epoch checkpoint, waiting for all previous checkpoints to be executed"
            );
            self.checkpoint_store
                .notify_read_executed_checkpoint(sequence_number - 1)
                .await;
        }

        // A committee validator that has not built the last checkpoint itself
        // executes it from synced data like the checkpoints before, so it
        // switches first.
        if is_last_checkpoint_of_epoch
            && self.epoch_store.pcool_bookkeeping_enabled()
            && self
                .checkpoint_store
                .get_locally_computed_checkpoint(sequence_number)
                .expect("db error")
                .is_none()
        {
            self.epoch_store.start_executing_synced_checkpoints().await;
        }

        // The last checkpoint is executed from synced data even when this node
        // built it, which schedules every transaction in it not executed yet.
        // The epoch's last checkpoint is already known here, so the call below
        // does not wait for the consensus handler: unless the handler has
        // executed every transaction in it, the call switches this node to
        // executing synced checkpoints.
        if let Some((_, tx_data)) = loaded
            .as_ref()
            .filter(|_| is_last_checkpoint_of_epoch && self.epoch_store.pcool_bookkeeping_enabled())
        {
            let digests: Vec<_> = tx_data
                .transactions
                .iter()
                .filter(|tx| !tx.transaction().is_end_of_epoch_tx())
                .map(|tx| *tx.digest())
                .collect();
            self.wait_for_handler_execution(&checkpoint, &digests).await;
        }

        let _parallel_step_guard =
            iota_metrics::monitored_scope("CheckpointExecutor::parallel_step");

        // Note: only `execute_transactions_from_synced_checkpoint` has end-of-epoch
        // logic. It is also the only branch that stages index updates, so a
        // divergence here would stamp the watermark over unstaged checkpoints.
        let exec_start = Instant::now();
        let ckpt_state = match loaded {
            Some((ckpt_state, tx_data)) => {
                self.execute_transactions_from_synced_checkpoint(
                    ckpt_state,
                    tx_data,
                    &mut pipeline_handle,
                )
                .await
            }
            None => {
                self.verify_locally_built_checkpoint(checkpoint, &mut pipeline_handle)
                    .await
            }
        };

        let tps = self.tps_estimator.lock().update(
            Instant::now(),
            ckpt_state.data.checkpoint.network_total_transactions,
        );
        self.metrics.checkpoint_exec_sync_tps.set(tps as i64);

        self.backpressure_manager
            .update_highest_executed_checkpoint(ckpt_state.data.checkpoint.sequence_number());

        let is_final_checkpoint = ckpt_state.data.checkpoint.is_last_checkpoint_of_epoch();

        let seq = ckpt_state.data.checkpoint.sequence_number;

        let batch = self.state.get_cache_commit().build_db_batch(
            self.epoch_store.epoch(),
            seq,
            &ckpt_state.data.tx_digests,
        );

        // Before the outputs, so no durable object lacks its bookkeeping. In
        // this stage, so the write overlaps the output writes of earlier
        // checkpoints and still runs in checkpoint order. A transaction whose
        // outputs are already durable is not in `batch` and needs nothing:
        // its bookkeeping was written before them.
        let batch = if self.epoch_store.pcool_bookkeeping_enabled() {
            tokio::task::spawn_blocking({
                let this = self.clone();
                move || {
                    this.epoch_store
                        .persist_checkpoint_bookkeeping(
                            batch.0.iter().map(|outputs| &outputs.effects),
                        )
                        .expect(
                            "the epoch tables should accept the checkpoint's bookkeeping batch",
                        );
                    batch
                }
            })
            .await?
        } else {
            batch
        };

        finish_stage!(pipeline_handle, BuildDbBatch);

        let (ckpt_state, written_outputs) = tokio::task::spawn_blocking({
            let this = self.clone();
            move || {
                // Commit all transaction effects to disk
                let cache_commit = this.state.get_cache_commit();
                debug!(?seq, "committing checkpoint transactions to disk");
                let written_outputs = cache_commit
                    .write_transaction_outputs_batch(batch, &ckpt_state.data.tx_digests);
                fail_point!("crash-after-checkpoint-outputs-commit");
                (ckpt_state, written_outputs)
            }
        })
        .await?;

        finish_stage!(pipeline_handle, CommitTransactionOutputs);

        // In this stage, so the flush overlaps the next checkpoint's write.
        // It relies on the stage running in checkpoint order, after this
        // checkpoint's write.
        tokio::task::spawn_blocking({
            let this = self.clone();
            move || {
                this.state
                    .get_cache_commit()
                    .flush_committed_transaction_outputs(
                        this.epoch_store.epoch(),
                        &written_outputs,
                    );
            }
        })
        .await?;

        self.epoch_store
            .handle_finalized_checkpoint(&ckpt_state.data.checkpoint, &ckpt_state.data.tx_digests)
            .expect("cannot fail");

        let randomness_rounds = self.extract_randomness_rounds(
            &ckpt_state.data.checkpoint,
            &ckpt_state.data.checkpoint_contents,
        );

        // Once the checkpoint is finalized, we know that any randomness contained in
        // this checkpoint has been successfully included in a checkpoint
        // certified by quorum of validators. (RandomnessManager/
        // RandomnessReporter is only present on validators.)
        if let Some(randomness_reporter) = self.epoch_store.randomness_reporter() {
            for round in randomness_rounds {
                debug!(
                    ?round,
                    "notifying RandomnessReporter that randomness update was executed in checkpoint"
                );
                randomness_reporter
                    .notify_randomness_in_checkpoint(round)
                    .expect("epoch cannot have ended");
            }
        }

        finish_stage!(pipeline_handle, FinalizeCheckpoint);

        if self.state.rpc_indexes_store.is_some() {
            // The commit writes RocksDB and takes the caches' owner locks.
            tokio::task::spawn_blocking({
                let this = self.clone();
                move || this.commit_index_updates(seq)
            })
            .await?;
        }

        finish_stage!(pipeline_handle, UpdateRpcIndex);

        self.global_state_hasher
            .accumulate_running_root(&self.epoch_store, seq, ckpt_state.state_hash)
            .expect("Failed to accumulate running root");

        if is_final_checkpoint {
            self.checkpoint_store
                .insert_epoch_last_checkpoint(self.epoch_store.epoch(), &ckpt_state.data.checkpoint)
                .expect("Failed to insert epoch last checkpoint");

            self.global_state_hasher
                .accumulate_epoch(self.epoch_store.clone(), seq)
                .expect("Accumulating epoch cannot fail");

            self.checkpoint_store
                .prune_local_summaries()
                .tap_err(|e| debug_fatal!("Failed to prune local summaries: {}", e))
                .ok();
        }

        fail_point!("crash");

        // Before the watermark, so whoever sees the checkpoint executed also sees
        // the attestors it cuts off.
        if ckpt_state.data.certifies_refuted_record() {
            self.store_cut_off_attestors(ckpt_state.data.version_specific_data.as_ref());
        }

        // Keep this after the index commit: `wait_for_checkpoint_inclusion`
        // reads this bump as "the checkpoint is indexed".
        self.bump_highest_executed_checkpoint(&ckpt_state.data.checkpoint);
        self.report_certified_attestation_totals(&ckpt_state.data);
        self.state
            .record_executed_for_object_retention(ckpt_state.data.checkpoint.sequence_number());

        self.broadcast_checkpoint(&ckpt_state.data, ckpt_state.full_data.as_ref());

        finish_stage!(pipeline_handle, BumpHighestExecutedCheckpoint);

        if let Some(tracker) = &self.checkpoint_progress_tracker {
            tracker.add_execution_time(exec_start.elapsed());
        }

        // Important: code after the last pipeline stage is finished can run out of
        // checkpoint order.

        Ok(is_final_checkpoint)
    }

    // On validators, checkpoints have often already been constructed locally, in
    // which case we can skip many steps of the checkpoint execution process.
    #[instrument(level = "info", skip_all)]
    async fn verify_locally_built_checkpoint(
        &self,
        checkpoint: VerifiedCheckpoint,
        pipeline_handle: &mut PipelineHandle,
    ) -> CheckpointExecutionState {
        assert!(
            !checkpoint.is_last_checkpoint_of_epoch(),
            "only fullnode path has end-of-epoch logic"
        );

        let sequence_number = checkpoint.sequence_number;
        let Some(locally_built_checkpoint) =
            self.wait_for_locally_built_checkpoint(&checkpoint).await
        else {
            let (ckpt_state, tx_data) = self.load_checkpoint_transactions(checkpoint);
            return self
                .execute_transactions_from_synced_checkpoint(ckpt_state, tx_data, pipeline_handle)
                .await;
        };
        fail_point_async!("execute-locally-built-checkpoint");

        self.metrics.checkpoint_executor_validator_path.inc();

        // Check for fork
        assert_checkpoint_not_forked(
            &locally_built_checkpoint,
            &checkpoint,
            &self.checkpoint_store,
        );

        let checkpoint_contents = self
            .checkpoint_store
            .get_checkpoint_contents(&checkpoint.contents_digest)
            .expect("db error")
            .expect("checkpoint contents not found");

        let (tx_digests, fx_digests): (Vec<_>, Vec<_>) = checkpoint_contents
            .iter()
            .map(|digests| (digests.transaction, digests.effects))
            .unzip();

        let state_hash = if self.epoch_store.pcool_bookkeeping_enabled() {
            if !self
                .wait_for_handler_execution(&checkpoint, &tx_digests)
                .await
            {
                let (ckpt_state, tx_data) = self.load_checkpoint_transactions(checkpoint);
                return self
                    .execute_transactions_from_synced_checkpoint(
                        ckpt_state,
                        tx_data,
                        pipeline_handle,
                    )
                    .await;
            }
            // Every transaction of the checkpoint has executed here, so hash
            // its effects now instead of waiting for the builder's hash. The
            // builder saves a checkpoint's hash a moment after its summary, so
            // a crash can leave the summary without it, and after the restart
            // the builder rebuilds the checkpoint only once the consensus
            // replay is done. The replay waits on this executor, through the
            // handler's wait for fully executed commits, so waiting here for
            // the builder could wait forever.
            let effects: Vec<_> = self
                .transaction_cache_reader
                .multi_get_executed_effects(&tx_digests)
                .into_iter()
                .zip(&tx_digests)
                .zip(&fx_digests)
                .map(|((effects, tx_digest), expected_fx_digest)| {
                    let effects = effects
                        .expect("every transaction of a checkpoint this node built has executed");
                    assert_not_forked(
                        &checkpoint,
                        tx_digest,
                        expected_fx_digest,
                        &effects.digest(),
                        &*self.transaction_cache_reader,
                    );
                    effects
                })
                .collect();
            self.global_state_hasher
                .accumulate_checkpoint(&effects, sequence_number, &self.epoch_store)
                .expect("epoch cannot have ended")
        } else {
            // Checkpoint builder triggers accumulation of the checkpoint, so
            // this is guaranteed to finish.
            let _metrics_scope =
                iota_metrics::monitored_scope("CheckpointExecutor::notify_read_state_hash");
            self.epoch_store
                .notify_read_checkpoint_state_hasher(&[sequence_number])
                .await
                .unwrap()
                .pop()
                .unwrap()
        };

        pipeline_handle
            .skip_to(PipelineStage::FinalizeTransactions)
            .await;

        // Currently this code only runs on validators, where this method call does
        // nothing. But in the future, fullnodes may follow the consensus dag
        // and build their own checkpoints.
        self.insert_finalized_transactions(&tx_digests, sequence_number, checkpoint.timestamp_ms);

        pipeline_handle.skip_to(PipelineStage::BuildDbBatch).await;

        let version_specific_data = self.parse_version_specific_data(&checkpoint);
        CheckpointExecutionState::new_with_global_state_hash(
            CheckpointExecutionData {
                checkpoint,
                checkpoint_contents,
                tx_digests,
                fx_digests,
                version_specific_data,
            },
            state_hash,
        )
    }

    /// Returns this node's own summary of `checkpoint`, waiting for the
    /// checkpoint builder if needed. Returns `None` when the caller should
    /// execute the synced checkpoint instead: always without
    /// `enable_pcool_flow`; with it, for the genesis
    /// checkpoint, and for any checkpoint once the certified last checkpoint of this epoch
    /// is known, because peers then stop serving this epoch's consensus
    /// commits. In that last case it first switches this node to executing
    /// synced checkpoints for the rest of the epoch, which stops the consensus
    /// handler and the checkpoint builder. Once switched, it returns `None`
    /// for every checkpoint, built locally or not.
    async fn wait_for_locally_built_checkpoint(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> Option<CheckpointSummary> {
        let seq = checkpoint.sequence_number;
        let skip_synced_execution = self.epoch_store.protocol_config().enable_pcool_flow();
        // Once switched, the builder no longer runs, so the state hash of a
        // checkpoint it built may never be computed; the synced path computes
        // it.
        if skip_synced_execution && self.epoch_store.is_executing_synced_checkpoints() {
            return None;
        }
        if let Some(summary) = self
            .checkpoint_store
            .get_locally_computed_checkpoint(seq)
            .expect("db error")
        {
            return Some(summary);
        }
        if seq == 0 || !skip_synced_execution {
            return None;
        }
        let epoch = self.epoch_store.epoch();
        if self
            .checkpoint_store
            .get_epoch_last_checkpoint_seq_number(epoch)
            .expect("db error")
            .is_some()
        {
            self.epoch_store.start_executing_synced_checkpoints().await;
            return None;
        }
        let _backpressure_guard = self.backpressure_manager.wait_for_local_build();
        // The builder resolves every randomness round of a build before it
        // writes any chunk of it, so the round this checkpoint waits for may
        // only appear in a later synced chunk. Forward from all of them, each
        // once per epoch.
        let mut next_to_forward = (*self.next_randomness_to_forward.lock()).max(seq);
        loop {
            let highest_synced = self
                .checkpoint_store
                .get_highest_synced_checkpoint_seq_number()
                .expect("db error")
                .unwrap_or_default();
            while next_to_forward <= highest_synced {
                let synced = self
                    .checkpoint_store
                    .get_checkpoint_by_sequence_number(next_to_forward)
                    .expect("db error")
                    .expect("synced checkpoint should be in the store");
                if synced.epoch() != epoch {
                    next_to_forward = CheckpointSequenceNumber::MAX;
                    break;
                }
                self.forward_randomness_from_checkpoint(synced);
                next_to_forward += 1;
                tokio::task::yield_now().await;
            }
            *self.next_randomness_to_forward.lock() = next_to_forward;
            tokio::select! {
                summary = self.checkpoint_store.notify_read_locally_computed_checkpoint(seq) => return Some(summary),
                _ = self.checkpoint_store.notify_read_epoch_last_checkpoint_seq_number(epoch) => {
                    self.epoch_store.start_executing_synced_checkpoints().await;
                    return None;
                }
                _ = self.checkpoint_store.notify_read_synced_checkpoint(next_to_forward), if next_to_forward != CheckpointSequenceNumber::MAX => {}
            }
        }
    }

    /// Waits until every transaction in `digests`, all of `checkpoint`, has
    /// executed, and returns `true`. Returns `false` once this node executes
    /// synced checkpoints for the rest of the epoch instead, switching first
    /// when the certified last checkpoint of the epoch becomes known.
    ///
    /// Called only on a committee validator keeping the P-COOL flow's
    /// bookkeeping, which writes a transaction's handler rows only when the
    /// consensus handler has assigned its commit. Until the switch only the
    /// handler schedules these transactions, so they execute with their rows.
    /// Normally they have executed before this node built the checkpoint. A
    /// checkpoint built before a restart is the exception: its outputs were
    /// only in memory, and the handler executes them again only once it
    /// replays their commits.
    async fn wait_for_handler_execution(
        &self,
        checkpoint: &VerifiedCheckpoint,
        digests: &[TransactionDigest],
    ) -> bool {
        if self.epoch_store.is_executing_synced_checkpoints() {
            return false;
        }
        // The transactions of a checkpoint execute in its epoch, so only that
        // epoch's records are read.
        if self
            .transaction_cache_reader
            .multi_get_executed_effects_digests_in_epoch(checkpoint.epoch(), digests)
            .iter()
            .all(Option::is_some)
        {
            return true;
        }
        let _backpressure_guard = self.backpressure_manager.wait_for_local_build();
        // Peers drop their partial signatures for a round they completed, so
        // the handler may get this checkpoint's randomness only from here.
        self.forward_randomness_from_synced_contents(checkpoint);
        let epoch = self.epoch_store.epoch();
        tokio::select! {
            biased;
            _ = self.epoch_store.wait_for_synced_checkpoint_execution() => false,
            _ = self.checkpoint_store.notify_read_epoch_last_checkpoint_seq_number(epoch) => {
                self.epoch_store.start_executing_synced_checkpoints().await;
                false
            }
            _ = self.transaction_cache_reader.notify_read_executed_effects_digests(
                "CheckpointExecutor::wait_for_handler_execution",
                digests,
            ) => true,
        }
    }

    /// [`Self::forward_randomness_from_checkpoint`] when state sync stored the
    /// checkpoint's full contents; does nothing otherwise, since the
    /// transactions of a checkpoint this node built may not be stored.
    fn forward_randomness_from_synced_contents(&self, checkpoint: &VerifiedCheckpoint) {
        let Some(reporter) = self.epoch_store.randomness_reporter() else {
            return;
        };
        let Some(full_contents) = self
            .checkpoint_store
            .get_full_checkpoint_contents_by_sequence_number(checkpoint.sequence_number)
        else {
            return;
        };
        for execution_data in full_contents.iter() {
            if let TransactionKind::RandomnessStateUpdate(rsu) =
                execution_data.transaction.transaction().kind()
            {
                reporter
                    .forward_randomness_from_checkpoint(rsu.randomness_round, &rsu.random_bytes);
            }
        }
    }

    fn forward_randomness_from_checkpoint(&self, checkpoint: VerifiedCheckpoint) {
        let Some(reporter) = self.epoch_store.randomness_reporter() else {
            return;
        };
        let contents = self
            .checkpoint_store
            .get_checkpoint_contents(&checkpoint.contents_digest)
            .expect("db error")
            .expect("checkpoint contents not found");
        if self
            .extract_randomness_rounds(&checkpoint, &contents)
            .is_empty()
        {
            return;
        }
        let (_, tx_data) = self.load_checkpoint_transactions(checkpoint);
        for tx in &tx_data.transactions {
            if let TransactionKind::RandomnessStateUpdate(rsu) = tx.transaction().kind() {
                reporter
                    .forward_randomness_from_checkpoint(rsu.randomness_round, &rsu.random_bytes);
            }
        }
    }

    #[instrument(level = "info", skip_all)]
    async fn execute_transactions_from_synced_checkpoint(
        &self,
        mut ckpt_state: CheckpointExecutionState,
        tx_data: CheckpointTransactionData,
        pipeline_handle: &mut PipelineHandle,
    ) -> CheckpointExecutionState {
        let sequence_number = ckpt_state.data.checkpoint.sequence_number;

        let (unexecuted_tx_digests, unexecuted_expected_fx_digests) = {
            let _scope = iota_metrics::monitored_scope("CheckpointExecutor::execute_transactions");
            self.schedule_transaction_execution(&ckpt_state, &tx_data)
        };

        finish_stage!(pipeline_handle, ExecuteTransactions);

        {
            let actual_fx_digests = self
                .transaction_cache_reader
                .notify_read_executed_effects_digests(
                    "CheckpointExecutor::notify_read_executed_effects_digests",
                    &unexecuted_tx_digests,
                )
                .await;

            // A transaction scheduled here can also be scheduled from consensus,
            // and whichever enqueue arrives second is dropped along with its
            // environment — so the expected digest passed above may never have
            // reached execution. Compare here, where the checkpoint's digests are
            // known, so a fork is caught regardless of which enqueue won.
            for (tx_digest, expected, actual) in itertools::izip!(
                unexecuted_tx_digests.iter(),
                unexecuted_expected_fx_digests.iter(),
                actual_fx_digests.iter()
            ) {
                assert_not_forked(
                    &ckpt_state.data.checkpoint,
                    tx_digest,
                    expected,
                    actual,
                    &*self.transaction_cache_reader,
                );
            }
        }

        finish_stage!(pipeline_handle, WaitForTransactions);

        if ckpt_state.data.checkpoint.is_last_checkpoint_of_epoch() {
            self.execute_change_epoch_tx(&tx_data).await;
        }

        let _scope = iota_metrics::monitored_scope("CheckpointExecutor::finalize_checkpoint");

        if self.state.is_fullnode(&self.epoch_store) {
            self.state.congestion_tracker.process_checkpoint_effects(
                &*self.transaction_cache_reader,
                &ckpt_state.data.checkpoint,
                &tx_data.effects,
            );
        }

        self.insert_finalized_transactions(
            &ckpt_state.data.tx_digests,
            sequence_number,
            ckpt_state.data.checkpoint.timestamp_ms,
        );

        // The early versions of the hasher (prior to effectsv2) rely on db
        // state, so we must wait until all transactions have been executed
        // before accumulating the checkpoint.
        ckpt_state.state_hash = Some(
            self.global_state_hasher
                .accumulate_checkpoint(&tx_data.effects, sequence_number, &self.epoch_store)
                .expect("epoch cannot have ended"),
        );

        finish_stage!(pipeline_handle, FinalizeTransactions);

        ckpt_state.full_data = self.process_checkpoint_data(&ckpt_state.data, &tx_data);

        finish_stage!(pipeline_handle, ProcessCheckpointData);

        ckpt_state
    }

    fn checkpoint_data_enabled(&self) -> bool {
        self.state.rpc_indexes_store.is_some()
            || self.config.data_ingestion_dir.is_some()
            || self.data_sender.is_some()
    }

    fn insert_finalized_transactions(
        &self,
        tx_digests: &[TransactionDigest],
        sequence_number: CheckpointSequenceNumber,
        timestamp_ms: u64,
    ) {
        self.epoch_store
            .insert_finalized_transactions(tx_digests, sequence_number, timestamp_ms)
            .expect("failed to insert finalized transactions");

        if self.state.is_fullnode(&self.epoch_store) {
            // TODO remove once we no longer need to support this table for read RPC
            self.state
                .get_checkpoint_cache()
                .insert_finalized_transactions_perpetual_checkpoints(
                    tx_digests,
                    self.epoch_store.epoch(),
                    sequence_number,
                );
        }
    }

    #[instrument(level = "info", skip_all)]
    fn process_checkpoint_data(
        &self,
        ckpt_data: &CheckpointExecutionData,
        tx_data: &CheckpointTransactionData,
    ) -> Option<CheckpointData> {
        let is_checkpoint_data_enabled = self.checkpoint_data_enabled();
        let is_last_checkpoint_of_epoch = ckpt_data.checkpoint.is_last_checkpoint_of_epoch();
        if !is_checkpoint_data_enabled && !is_last_checkpoint_of_epoch {
            return None;
        }

        if !is_checkpoint_data_enabled {
            // With no checkpoint data consumer, the `epoch_info` row is the only
            // user of this data, and it reads just the epoch-change transaction,
            // so the other transactions are not loaded.
            let boundary_data = load_epoch_boundary_data(
                ckpt_data,
                tx_data,
                self.state.get_object_store(),
                self.state.get_historic_objects(),
                &*self.transaction_cache_reader,
            )
            .expect("failed to load epoch boundary data");
            self.checkpoint_store
                .index_epoch_boundary(&boundary_data)
                .expect("failed to persist epoch info at boundary");
            return None;
        }

        let checkpoint_data = load_checkpoint_data(
            ckpt_data,
            tx_data,
            self.state.get_object_store(),
            self.state.get_historic_objects(),
            &*self.transaction_cache_reader,
        )
        .expect("failed to load checkpoint data");

        if is_last_checkpoint_of_epoch {
            self.checkpoint_store
                .index_epoch_boundary(&checkpoint_data)
                .expect("failed to persist epoch info at boundary");
        }

        // The RPC indexes accumulate non-idempotent state, so each update must
        // land exactly once. The transaction outputs are not durable yet, so
        // the writes are only staged here and committed, in checkpoint order,
        // after `FinalizeCheckpoint` via `commit_index_updates`.
        if let Some(rpc_indexes_store) = &self.state.rpc_indexes_store {
            rpc_indexes_store
                .index_checkpoint(&checkpoint_data)
                .expect("failed to stage the RPC index update");
        }

        if let Some(path) = &self.config.data_ingestion_dir {
            store_checkpoint_locally(path, &checkpoint_data)
                .expect("failed to store checkpoint locally");
        }

        Some(checkpoint_data)
    }

    // Load all required transaction and effects data for the checkpoint.
    #[instrument(level = "info", skip_all)]
    fn load_checkpoint_transactions(
        &self,
        checkpoint: VerifiedCheckpoint,
    ) -> (CheckpointExecutionState, CheckpointTransactionData) {
        let seq = checkpoint.sequence_number;
        let epoch = checkpoint.epoch;

        let checkpoint_contents = self
            .checkpoint_store
            .get_checkpoint_contents(&checkpoint.contents_digest)
            .expect("db error")
            .expect("checkpoint contents not found");
        let version_specific_data = self.parse_version_specific_data(&checkpoint);

        // attempt to load full checkpoint contents in bulk
        if let Some(full_contents) = self
            .checkpoint_store
            .get_full_checkpoint_contents_by_sequence_number(seq)
            .tap_some(|_| debug!("loaded full checkpoint contents in bulk for sequence {seq}"))
        {
            let num_txns = full_contents.size();
            let mut tx_digests = Vec::with_capacity(num_txns);
            let mut transactions = Vec::with_capacity(num_txns);
            let mut effects = Vec::with_capacity(num_txns);
            let mut fx_digests = Vec::with_capacity(num_txns);

            full_contents
                .iter()
                .zip(checkpoint_contents.iter())
                .for_each(|(execution_data, digests)| {
                    let tx_digest = digests.transaction;
                    let fx_digest = digests.effects;
                    debug_assert_eq!(tx_digest, *execution_data.transaction.digest());
                    debug_assert_eq!(fx_digest, execution_data.effects.digest());

                    tx_digests.push(tx_digest);
                    transactions.push(VerifiedExecutableTransaction::new_from_checkpoint(
                        VerifiedTransaction::new_unchecked(execution_data.transaction.clone()),
                        epoch,
                        seq,
                    ));
                    effects.push(execution_data.effects.clone());
                    fx_digests.push(fx_digest);
                });

            (
                CheckpointExecutionState::new(CheckpointExecutionData {
                    checkpoint,
                    checkpoint_contents,
                    tx_digests,
                    fx_digests,
                    version_specific_data,
                }),
                CheckpointTransactionData {
                    transactions,
                    effects,
                },
            )
        } else {
            // load items one-by-one

            let digests = checkpoint_contents.transactions();

            let (tx_digests, fx_digests): (Vec<_>, Vec<_>) =
                digests.iter().map(|d| (d.transaction, d.effects)).unzip();
            let verified_transactions: Vec<VerifiedTransaction> = self
                .transaction_cache_reader
                .multi_get_transaction_blocks(&tx_digests)
                .into_iter()
                .enumerate()
                .map(|(i, tx)| {
                    let tx = tx
                        .unwrap_or_else(|| fatal!("transaction not found for {:?}", tx_digests[i]));
                    Arc::try_unwrap(tx).unwrap_or_else(|tx| (*tx).clone())
                })
                .collect();
            let effects: Vec<TransactionEffects> = self
                .transaction_cache_reader
                .multi_get_effects(&fx_digests)
                .into_iter()
                .enumerate()
                .map(|(i, effect)| {
                    effect.unwrap_or_else(|| {
                        fatal!("checkpoint effect not found for {:?}", digests[i])
                    })
                })
                .collect();

            // Reached when the contents were not already cached: a fullnode
            // syncing from a peer, or a node catching up. Cache the assembled
            // contents so this node can in turn serve state-sync peers without
            // reconstruction. (Validators' locally built checkpoints are cached
            // by the checkpoint builder and take the bulk path above instead.)
            //
            // The assembly clones every transaction and effect, so skip it
            // when the cache wouldn't retain the entry (see `should_cache`).
            if self
                .checkpoint_store
                .should_cache_full_checkpoint_contents(seq)
            {
                let execution_data = verified_transactions
                    .iter()
                    .zip(effects.iter())
                    .map(|(tx, fx)| ExecutionData::new(tx.clone().into_inner(), fx.clone()));
                let full_contents = FullCheckpointContents::from_contents_and_local_execution_data(
                    checkpoint_contents.clone(),
                    execution_data,
                )
                // Both were loaded for this checkpoint's own contents above,
                // one transaction and one effects entry per digest.
                .expect("checkpoint has one executed transaction per pinned signature set");
                self.checkpoint_store.cache_full_checkpoint_contents(
                    seq,
                    checkpoint.contents_digest,
                    full_contents,
                );
            }

            let transactions = verified_transactions
                .into_iter()
                .map(|tx| VerifiedExecutableTransaction::new_from_checkpoint(tx, epoch, seq))
                .collect();

            (
                CheckpointExecutionState::new(CheckpointExecutionData {
                    checkpoint,
                    checkpoint_contents,
                    tx_digests,
                    fx_digests,
                    version_specific_data,
                }),
                CheckpointTransactionData {
                    transactions,
                    effects,
                },
            )
        }
    }

    /// Compares the records this node recorded for the already-executed
    /// transactions with the certified ones.
    fn check_executed_attestation_records(
        &self,
        epoch: EpochId,
        tx_digests: &[TransactionDigest],
        executed_fx_digests: &[Option<TransactionEffectsDigest>],
        certified_attestations: &[Option<AttestationRecord>],
    ) {
        // Without attestation no transaction has a record to read.
        if !self
            .epoch_store
            .protocol_config()
            .enable_validator_attestation()
        {
            return;
        }
        let (digests, certified): (Vec<_>, Vec<_>) =
            itertools::izip!(tx_digests, executed_fx_digests, certified_attestations)
                .filter_map(|(digest, executed, record)| executed.map(|_| (*digest, *record)))
                .unzip();
        if digests.is_empty() {
            return;
        }
        let local = self
            .transaction_cache_reader
            .multi_get_attestation_records_in_epoch(epoch, &digests);
        for (digest, certified, local) in itertools::izip!(digests, certified, local) {
            if attestation_record_differs(local, certified) {
                self.metrics
                    .checkpoint_exec_attestation_verdict_mismatches
                    .inc();
                warn!(
                    ?digest,
                    ?local,
                    ?certified,
                    "locally recorded attestation verdict differs from the certified one"
                );
            }
        }
    }

    /// Enqueues the checkpoint's not-yet-executed transactions, and returns
    /// their digests together with the effects digest the checkpoint expects
    /// for each, so the caller can check for a fork once they execute.
    #[instrument(level = "info", skip_all)]
    fn schedule_transaction_execution(
        &self,
        ckpt_state: &CheckpointExecutionState,
        tx_data: &CheckpointTransactionData,
    ) -> (Vec<TransactionDigest>, Vec<TransactionEffectsDigest>) {
        // Which transactions have already been executed must be read here, in
        // the ordered pipeline stage, and not when the checkpoint data is
        // loaded: execution progresses in between, and a stale answer would
        // skip the fork check for a transaction that executed since loading.
        let executed_fx_digests = self
            .transaction_cache_reader
            .multi_get_executed_effects_digests_in_epoch(
                ckpt_state.data.checkpoint.epoch(),
                &ckpt_state.data.tx_digests,
            );
        let certified_attestations = ckpt_state.data.certified_attestations();
        self.check_executed_attestation_records(
            ckpt_state.data.checkpoint.epoch(),
            &ckpt_state.data.tx_digests,
            &executed_fx_digests,
            &certified_attestations,
        );

        // Find unexecuted transactions and their expected effects digests
        let (unexecuted_tx_digests, unexecuted_expected_fx_digests, unexecuted_txns): (
            Vec<_>,
            Vec<_>,
            Vec<_>,
        ) = itertools::multiunzip(
            itertools::izip!(
                tx_data.transactions.iter(),
                ckpt_state.data.tx_digests.iter(),
                ckpt_state.data.fx_digests.iter(),
                tx_data.effects.iter(),
                executed_fx_digests.iter(),
                certified_attestations.iter().copied()
            )
            .filter_map(
                |(txn, tx_digest, expected_fx_digest, effects, executed_fx_digest, record)| {
                    if let Some(executed_fx_digest) = executed_fx_digest {
                        assert_not_forked(
                            &ckpt_state.data.checkpoint,
                            tx_digest,
                            expected_fx_digest,
                            executed_fx_digest,
                            &*self.transaction_cache_reader,
                        );
                        None
                    } else if txn.transaction().is_end_of_epoch_tx() {
                        None
                    } else {
                        // A transaction without shared inputs normally needs no version
                        // assignments, but one cancelled for congestion or for a pending
                        // transaction dependency carries its cancellation version on the
                        // gas object, which re-execution must reproduce.
                        let assigned_versions = if txn.contains_shared_object()
                            || gas_object_cancellation_version_from_effects(effects).is_some()
                        {
                            self.epoch_store
                                .acquire_shared_version_assignments_from_effects(
                                    txn,
                                    effects,
                                    &*self.object_cache_reader,
                                )
                                .expect("failed to initialize shared object versions from effects")
                        } else {
                            Default::default()
                        };

                        let env = ExecutionEnv::new()
                            .with_assigned_versions(assigned_versions)
                            .with_expected_effects_digest(*expected_fx_digest)
                            .with_attestation(AttestationSource::Certified(record));

                        Some((tx_digest, *expected_fx_digest, (txn.clone(), env)))
                    }
                },
            ),
        );

        // Enqueue unexecuted transactions with their expected effects digests
        self.execution_scheduler
            .enqueue_transactions(unexecuted_txns, &self.epoch_store);

        (unexecuted_tx_digests, unexecuted_expected_fx_digests)
    }

    // Execute the change epoch txn
    #[instrument(level = "error", skip_all)]
    async fn execute_change_epoch_tx(&self, tx_data: &CheckpointTransactionData) {
        let change_epoch_tx = tx_data.transactions.last().unwrap();
        let change_epoch_fx = tx_data.effects.last().unwrap();
        assert_eq!(
            change_epoch_tx.digest(),
            change_epoch_fx.transaction_digest()
        );
        assert!(
            change_epoch_tx.transaction().is_end_of_epoch_tx(),
            "final txn must be an end of epoch txn"
        );

        // Ordinarily we would assert that the change epoch txn has not been executed
        // yet. However, during crash recovery, it is possible that we already
        // passed this point and the txn has been executed. You can uncomment
        // this assert if you are debugging a problem related to reconfig. If
        // you hit this assert and it is not because of crash-recovery,
        // it may indicate a bug in the checkpoint executor.
        //
        //     if self
        //         .transaction_cache_reader
        //         .get_executed_effects(change_epoch_tx.digest())
        //         .is_some()
        //     {
        //         fatal!(
        //             "end of epoch txn must not have been executed: {:?}",
        //             change_epoch_tx.digest()
        //         );
        //     }

        let assigned_versions = self
            .epoch_store
            .acquire_shared_version_assignments_from_effects(
                change_epoch_tx,
                change_epoch_fx,
                self.object_cache_reader.as_ref(),
            )
            .expect("failed to initialize shared object versions for the change epoch transaction");

        info!(
            "scheduling change epoch txn with digest: {:?}, expected effects digest: {:?}, \
            assigned versions: {:?}",
            change_epoch_tx.digest(),
            change_epoch_fx.digest(),
            assigned_versions
        );
        self.execution_scheduler.enqueue_transactions(
            vec![(
                change_epoch_tx.clone(),
                ExecutionEnv::new()
                    .with_assigned_versions(assigned_versions)
                    .with_expected_effects_digest(change_epoch_fx.digest()),
            )],
            &self.epoch_store,
        );

        self.transaction_cache_reader
            .notify_read_executed_effects_digests(
                "CheckpointExecutor::notify_read_advance_epoch_tx",
                &[*change_epoch_tx.digest()],
            )
            .await;
    }

    // Increment the highest executed checkpoint watermark
    #[instrument(level = "debug", skip_all)]
    fn bump_highest_executed_checkpoint(&self, checkpoint: &VerifiedCheckpoint) {
        // Ensure that we are not skipping checkpoints at any point
        let seq = checkpoint.sequence_number();
        debug!("Bumping highest_executed_checkpoint watermark to {seq:?}");
        if let Some(prev_highest) = self
            .checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
        {
            assert_eq!(prev_highest + 1, seq);
        } else {
            assert_eq!(seq, 0);
        }
        fail_point!("highest-executed-checkpoint");

        self.checkpoint_store
            .update_highest_executed_checkpoint(checkpoint)
            .unwrap();
        self.metrics.last_executed_checkpoint.set(seq as i64);
        // The executor runs from the end of the previous epoch after an epoch
        // change, so its first checkpoint is the first of the epoch.
        if !self.executed_any_checkpoint.swap(true, Ordering::Relaxed) {
            self.epoch_store.metrics.record_epoch_change_stage_now(
                self.epoch_store.epoch(),
                "first_checkpoint_executed",
            );
        }

        self.metrics
            .last_executed_checkpoint_timestamp_ms
            .set(checkpoint.timestamp_ms as i64);
        checkpoint.report_checkpoint_age(&self.metrics.last_executed_checkpoint_age);
    }

    /// Sets `attestation_certified_totals` to the attestation totals that the
    /// checkpoint of `data` certifies.
    fn report_certified_attestation_totals(&self, data: &CheckpointExecutionData) {
        let Some(totals) = data
            .version_specific_data
            .as_ref()
            .and_then(CheckpointVersionSpecificData::attestation_totals)
        else {
            return;
        };
        for (&attestor, &units_squared) in &totals.refuted_units_squared {
            let hostname = self
                .epoch_store
                .hostname_by_authority_index(u32::from(attestor));
            if let Some(hostname) = hostname {
                self.metrics
                    .attestation_certified_totals
                    .with_label_values(&[hostname])
                    .set(i64::try_from(units_squared).unwrap_or(i64::MAX));
            }
        }
    }

    /// Send the finished checkpoint to the checkpoint data channel, if set.
    fn broadcast_checkpoint(
        &self,
        checkpoint_exec_data: &CheckpointExecutionData,
        checkpoint_data: Option<&CheckpointData>,
    ) {
        if let Some(data_sender) = &self.data_sender {
            let loaded;
            let checkpoint_data = match checkpoint_data {
                Some(data) => data,
                None => {
                    // Rare: a data channel without `checkpoint_data_enabled`.
                    let (_, tx_data) =
                        self.load_checkpoint_transactions(checkpoint_exec_data.checkpoint.clone());
                    loaded = load_checkpoint_data(
                        checkpoint_exec_data,
                        &tx_data,
                        self.state.get_object_store(),
                        self.state.get_historic_objects(),
                        self.transaction_cache_reader.as_ref(),
                    )
                    .expect("Failed to load full CheckpointData");
                    &loaded
                }
            };
            data_sender(checkpoint_data);
        }

        debug!(
            "[Fullnode] Full CheckpointData is available: seq={}",
            checkpoint_exec_data.checkpoint.sequence_number()
        );
    }

    /// If configured, commit the pending index updates for the checkpoint.
    #[instrument(level = "info", skip_all)]
    fn commit_index_updates(&self, sequence_number: CheckpointSequenceNumber) {
        if let Some(rpc_indexes_store) = &self.state.rpc_indexes_store {
            rpc_indexes_store
                .commit_update_for_checkpoint(sequence_number)
                .expect("failed to update the RPC indexes");
        }
    }

    fn parse_version_specific_data(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> Option<CheckpointVersionSpecificData> {
        checkpoint
            .parse_version_specific_data(self.epoch_store.protocol_config())
            .expect("unable to get version_specific_data")
    }

    /// Stores on the epoch store the attestors that the epoch's totals in
    /// `data` cut off. Does nothing when the cutoff is off.
    fn store_cut_off_attestors(&self, data: Option<&CheckpointVersionSpecificData>) {
        let Some(max_refuted_units_squared) = self
            .epoch_store
            .protocol_config()
            .attestation_max_refuted_units_squared_as_option()
        else {
            return;
        };
        let Some(totals) = data.and_then(|data| data.attestation_totals()) else {
            return;
        };
        self.epoch_store.set_cut_off_attestors(cut_off_attestors(
            totals,
            max_refuted_units_squared,
            self.epoch_store.committee(),
        ));
    }

    /// Stores the cut-off attestors as of the highest executed checkpoint, so
    /// a node restarted during the epoch does not start without them. Does
    /// nothing when no checkpoint of this epoch has executed yet.
    ///
    /// # Panics
    ///
    /// If the checkpoint store cannot be read, or the checkpoint's
    /// `version_specific_data` does not decode.
    fn seed_cut_off_attestors(&self) {
        let highest_executed = self
            .checkpoint_store
            .get_highest_executed_checkpoint()
            .expect("db error");
        // Checked before parsing: an earlier epoch's summary may not parse
        // under this epoch's protocol config.
        if let Some(checkpoint) =
            highest_executed.filter(|checkpoint| checkpoint.epoch() == self.epoch_store.epoch())
        {
            self.store_cut_off_attestors(self.parse_version_specific_data(&checkpoint).as_ref());
        }
    }

    // Extract randomness rounds from the checkpoint version-specific data (if
    // available). Otherwise, extract randomness rounds from the first
    // transaction in the checkpoint
    #[instrument(level = "debug", skip_all)]
    fn extract_randomness_rounds(
        &self,
        checkpoint: &VerifiedCheckpoint,
        checkpoint_contents: &CheckpointContents,
    ) -> Vec<RandomnessRound> {
        if let Some(version_specific_data) = self.parse_version_specific_data(checkpoint) {
            // With version-specific data, randomness rounds are stored in checkpoint
            // summary.
            version_specific_data.randomness_rounds().to_vec()
        } else {
            // Before version-specific data, checkpoint batching must be disabled. In this
            // case, randomness state update tx must be first if it exists,
            // because all other transactions in a checkpoint that includes a
            // randomness state update are causally dependent on it.
            assert_eq!(
                0,
                self.epoch_store
                    .protocol_config()
                    .min_checkpoint_interval_ms_as_option()
                    .unwrap_or_default(),
            );
            if let Some(first_digest) = checkpoint_contents.transactions().first() {
                let maybe_randomness_tx = self.transaction_cache_reader.get_transaction_block(&first_digest.transaction)
                .unwrap_or_else(||
                    fatal!(
                        "state-sync should have ensured that transaction with digests {first_digest:?} exists for checkpoint: {}",
                        checkpoint.sequence_number()
                    )
                );
                if let TransactionKind::RandomnessStateUpdate(rsu) =
                    maybe_randomness_tx.data().transaction().kind()
                {
                    vec![rsu.randomness_round]
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        }
    }
}

/// Whether the record a node stored for an executed transaction disagrees
/// with the certified one. Only records other than `Valid` are certified, so
/// a valid local record matches no certified one.
fn attestation_record_differs(
    local: Option<AttestationRecord>,
    certified: Option<AttestationRecord>,
) -> bool {
    local.filter(|record| !record.verdict.is_valid()) != certified
}

/// The committee members whose `totals` take their whole score.
fn cut_off_attestors(
    totals: &AttestationTotals,
    max_refuted_units_squared: u64,
    committee: &Committee,
) -> BTreeSet<AuthorityName> {
    attestors_taking_whole_score(totals, max_refuted_units_squared)
        .into_iter()
        .filter_map(|attestor| committee.authority_by_index(u32::from(attestor)).copied())
        .collect()
}
