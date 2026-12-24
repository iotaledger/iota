// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

// Transaction Orchestrator is a Node component that utilizes Quorum Driver or
// TransactionDriver (selected per request by the P-COOL protocol flag) to
// submit transactions to validators for finality, and proactively executes
// finalized transactions locally.

use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    net::SocketAddr,
    ops::Deref,
    path::Path,
    sync::Arc,
    time::Duration,
};

use futures::{
    FutureExt,
    future::{Either, Future, select},
};
use iota_common::{debug_fatal, sync::notify_read::NotifyRead};
use iota_config::NodeConfig;
use iota_metrics::{
    TX_TYPE_SHARED_OBJ_TX, TX_TYPE_SINGLE_WRITER_TX, add_server_timing,
    spawn_logged_monitored_task, spawn_monitored_task,
};
use iota_sdk_types::{Transaction, TransactionDigest};
use iota_storage::write_path_pending_tx_log::WritePathPendingTransactionLog;
use iota_types::{
    effects::TransactionEffectsAPI,
    error::{IotaError, IotaResult},
    iota_system_state::IotaSystemState,
    messages_checkpoint::CheckpointSequenceNumber,
    quorum_driver_types::{
        EffectsFinalityInfo, ExecuteTransactionRequestType, ExecuteTransactionRequestV1,
        ExecuteTransactionResponseV1, FinalizedEffects, GroupedErrors,
        IsTransactionExecutedLocally, QuorumDriverEffectsQueueResult, QuorumDriverError,
        QuorumDriverResponse, QuorumDriverResult,
    },
    transaction::{SenderSignedTransactionAPI, VerifiedTransaction},
    transaction_driver_types::{
        EffectsFinalityInfo as TdEffectsFinalityInfo, FinalizedEffects as TdFinalizedEffects,
    },
    transaction_executor::{SimulateTransactionResult, TransactionExecutionMetrics, VmChecks},
};
use parking_lot::Mutex;
use prometheus_filtered::{
    Histogram, MetricLevel, Registry,
    core::{AtomicI64, AtomicU64, GenericCounter, GenericGauge},
    register_histogram_vec_with_registry, register_int_counter_vec_with_registry,
    register_int_counter_with_registry, register_int_gauge_vec_with_registry,
    register_int_gauge_with_registry,
};
use tokio::{
    sync::{
        broadcast::{Receiver, error::RecvError},
        watch,
    },
    task::JoinHandle,
    time::timeout,
};
use tracing::{Instrument, debug, error, info, instrument, trace_span, warn};

use crate::{
    authority::{AuthorityState, authority_per_epoch_store::AuthorityPerEpochStore},
    authority_aggregator::AuthorityAggregator,
    authority_client::{AuthorityAPI, NetworkAuthorityClient},
    quorum_driver::{
        QuorumDriverHandler, QuorumDriverHandlerBuilder, QuorumDriverMetrics,
        reconfig_observer::{OnsiteReconfigObserver, ReconfigObserver},
    },
    transaction_driver::{
        AggregatedRequestErrors, QuorumTransactionResponse, SubmitTransactionOptions,
        TransactionDriver, TransactionDriverError, TransactionDriverMetrics,
        reconfig_observer::OnsiteReconfigObserver as TdOnsiteReconfigObserver,
    },
    validator_client_monitor::ValidatorClientMetrics,
};

const WAIT_FOR_FINALITY_TIMEOUT: Duration = Duration::from_secs(30);

/// The submission flow for a transaction, selected per request by the
/// epoch's P-COOL flag.
enum Driver<A: Clone> {
    /// Certificate-based flow (P-COOL disabled).
    Quorum(Arc<QuorumDriverHandler<A>>),
    /// Direct-to-consensus P-COOL flow.
    Transaction(Arc<TransactionDriver<A>>),
}

/// Transaction Orchestrator is a Node component that supports both QuorumDriver
/// and TransactionDriver for submitting transactions to validators for
/// finality. It adds inflight deduplication, waiting for local execution,
/// recovery, and epoch change handling.
///
/// The epoch's P-COOL flag selects the flow serving a request. The
/// TransactionDriver always exists, so it tracks epochs before the flag
/// enables it. The QuorumDriver exists only when the node booted with
/// P-COOL disabled and ran WAL recovery then; after a rollback a node
/// booted under P-COOL must be restarted.
pub struct TransactionOrchestrator<A: Clone> {
    quorum_driver: Option<Arc<QuorumDriverHandler<A>>>,
    transaction_driver: Arc<TransactionDriver<A>>,
    validator_state: Arc<AuthorityState>,
    /// Handle to the pending-tx-log cleanup loop; present only with the
    /// quorum driver.
    _local_executor_handle: Option<JoinHandle<()>>,
    pending_tx_log: Arc<WritePathPendingTransactionLog>,
    /// Digests currently being driven to finality by the TransactionDriver;
    /// used to deduplicate concurrent submissions of the same transaction,
    /// with a channel per digest through which the driving submission
    /// publishes its outcome to concurrent duplicates. Kept in memory only:
    /// the driver path is best-effort, so there is nothing to recover after
    /// a restart. The QuorumDriver path tracks its submissions in
    /// `pending_tx_log` instead.
    in_flight_transactions: InFlightTransactions,
    notifier: Arc<NotifyRead<TransactionDigest, QuorumDriverResult>>,
    metrics: Arc<TransactionOrchestratorMetrics>,
}

impl TransactionOrchestrator<NetworkAuthorityClient> {
    pub fn new_with_auth_aggregator(
        validators: Arc<AuthorityAggregator<NetworkAuthorityClient>>,
        validator_state: Arc<AuthorityState>,
        reconfig_channel: Receiver<IotaSystemState>,
        parent_path: &Path,
        prometheus_registry: &Registry,
        node_config: Option<&NodeConfig>,
    ) -> Self {
        let td_reconfig_observer = TdOnsiteReconfigObserver::new(
            reconfig_channel.resubscribe(),
            validator_state.get_object_cache_reader().clone(),
            validator_state.clone_committee_store(),
            validators.safe_client_metrics_base.clone(),
        );

        let qd_reconfig_observer = OnsiteReconfigObserver::new(
            reconfig_channel.resubscribe(),
            validator_state.get_object_cache_reader().clone(),
            validator_state.clone_committee_store(),
            validators.safe_client_metrics_base.clone(),
            validators.metrics.deref().clone(),
        );

        TransactionOrchestrator::new(
            validators,
            validator_state,
            parent_path,
            prometheus_registry,
            qd_reconfig_observer,
            td_reconfig_observer,
            node_config,
        )
    }
}

impl<A> TransactionOrchestrator<A>
where
    A: AuthorityAPI + Send + Sync + 'static + Clone,
    OnsiteReconfigObserver: ReconfigObserver<A>,
    TdOnsiteReconfigObserver: crate::transaction_driver::reconfig_observer::ReconfigObserver<A>,
{
    pub fn new(
        validators: Arc<AuthorityAggregator<A>>,
        validator_state: Arc<AuthorityState>,
        parent_path: &Path,
        prometheus_registry: &Registry,
        reconfig_observer: OnsiteReconfigObserver,
        td_reconfig_observer: TdOnsiteReconfigObserver,
        node_config: Option<&NodeConfig>,
    ) -> Self {
        let epoch_store = validator_state.load_epoch_store_one_call_per_task();
        let use_transaction_driver = epoch_store.protocol_config().enable_pcool_flow();

        let notifier = Arc::new(NotifyRead::new());
        let metrics = Arc::new(TransactionOrchestratorMetrics::new(prometheus_registry));
        let pending_tx_log = Arc::new(WritePathPendingTransactionLog::new(
            parent_path.join("fullnode_pending_transactions"),
        ));

        // Registered for both flows even when the quorum driver is not
        // built, so metric presence does not depend on the boot mode.
        let quorum_driver_metrics = Arc::new(QuorumDriverMetrics::new(prometheus_registry));
        let transaction_driver_metrics =
            Arc::new(TransactionDriverMetrics::new(prometheus_registry));
        let client_metrics = Arc::new(ValidatorClientMetrics::new(prometheus_registry));

        let (quorum_driver, _local_executor_handle) = if use_transaction_driver {
            (None, None)
        } else {
            let quorum_driver = Arc::new(
                QuorumDriverHandlerBuilder::new(validators.clone(), quorum_driver_metrics)
                    .with_notifier(notifier.clone())
                    .with_reconfig_observer(Arc::new(reconfig_observer))
                    .start(),
            );
            // The cleanup loop must exist before WAL recovery runs, so a
            // recovered transaction cannot complete before its receiver
            // exists.
            let effects_receiver = quorum_driver.subscribe_to_effects();
            let pending_tx_log_clone = pending_tx_log.clone();
            let local_executor_handle = spawn_monitored_task!(async move {
                Self::loop_pending_transaction_log(effects_receiver, pending_tx_log_clone).await;
            });
            Self::schedule_txes_in_log(pending_tx_log.clone(), quorum_driver.clone());
            (Some(quorum_driver), Some(local_executor_handle))
        };

        // `Weak` so detached driver tasks cannot pin the authority state.
        let pcool_flow_enabled: Arc<dyn Fn() -> bool + Send + Sync> = {
            let validator_state = Arc::downgrade(&validator_state);
            Arc::new(move || {
                validator_state.upgrade().is_some_and(|state| {
                    state
                        .load_epoch_store_one_call_per_task()
                        .protocol_config()
                        .enable_pcool_flow()
                })
            })
        };
        let transaction_driver = TransactionDriver::new(
            validators,
            Arc::new(td_reconfig_observer),
            transaction_driver_metrics,
            node_config.and_then(|config| config.validator_client_monitor_config.clone()),
            client_metrics,
            pcool_flow_enabled,
        );

        Self {
            quorum_driver,
            transaction_driver,
            validator_state,
            _local_executor_handle,
            pending_tx_log,
            in_flight_transactions: Default::default(),
            notifier,
            metrics,
        }
    }
}

impl<A> TransactionOrchestrator<A>
where
    A: AuthorityAPI + Send + Sync + 'static + Clone,
{
    /// Returns the flow selected by `epoch_store`'s P-COOL flag. Call with
    /// the request's own epoch store snapshot so the flag and the submission
    /// see the same epoch. Errors when the quorum driver is selected on a
    /// node that booted under P-COOL: such a node never ran WAL recovery and
    /// must be restarted.
    fn select_driver(
        &self,
        epoch_store: &AuthorityPerEpochStore,
    ) -> Result<Driver<A>, QuorumDriverError> {
        if epoch_store.protocol_config().enable_pcool_flow() {
            return Ok(Driver::Transaction(self.transaction_driver.clone()));
        }
        self.quorum_driver
            .clone()
            .map(Driver::Quorum)
            .ok_or_else(|| {
                error!(
                    "This fullnode started while P-COOL was enabled and must be restarted to \
                     serve the certificate-based flow"
                );
                QuorumDriverError::QuorumDriverInternal(IotaError::UnsupportedFeature {
                    error: "this fullnode started while P-COOL was enabled and must be \
                            restarted to serve the certificate-based flow"
                        .to_string(),
                })
            })
    }

    #[instrument(name = "tx_orchestrator_execute_transaction_block", level = "trace", skip_all,
        fields(
        tx_digest = ?request.transaction.digest(),
        tx_type = ?request_type,
        ),
        err)]
    pub async fn execute_transaction_block(
        &self,
        request: ExecuteTransactionRequestV1,
        request_type: ExecuteTransactionRequestType,
        client_addr: Option<SocketAddr>,
    ) -> Result<(ExecuteTransactionResponseV1, IsTransactionExecutedLocally), QuorumDriverError>
    {
        let epoch_store = self.validator_state.load_epoch_store_one_call_per_task();

        let transaction = epoch_store
            .verify_transaction(request.transaction.clone())
            .map_err(QuorumDriverError::InvalidUserSignature)?;

        // Captured before `request` moves so the skip-cert reconcile reads
        // caller intent, not whatever the submitter happened to return — a
        // Byzantine submitter could otherwise censor a field by returning
        // `None`.
        let include_events = request.include_events;
        let include_input_objects = request.include_input_objects;
        let include_output_objects = request.include_output_objects;

        let tx_digest = *transaction.digest();
        let wait_for_local_execution = matches!(
            request_type,
            ExecuteTransactionRequestType::WaitForLocalExecution
        );

        // Responses built from the local store read the object versions the
        // transaction superseded, which the expiry of historic object buckets
        // drops once their epoch falls out of the object retention.
        let _object_retention = (include_input_objects || include_output_objects)
            .then(|| self.validator_state.retain_objects());

        // A resubmission of an already-executed transaction is answered from
        // the local cache instead of being driven through the validators
        // again.
        if let Some(response) = Self::build_response_from_local_effects(
            &self.validator_state,
            &tx_digest,
            include_events,
            include_input_objects,
            include_output_objects,
        )? {
            self.metrics.early_cached_response.inc();
            debug!(
                ?tx_digest,
                "Returning cached results for already-executed transaction"
            );
            // Executed here. A caller waiting for local execution also gets
            // the read-after-write guarantee, so for them it is only confirmed
            // once its checkpoint is indexed too, as below. A transaction
            // executed in an earlier epoch has its checkpoint indexed already:
            // an epoch ends only once all its checkpoints are executed, each
            // after its index commit. The current epoch's table knows only the
            // current epoch's transactions, so it is not asked for those.
            let executed_locally = !wait_for_local_execution
                || (response.effects.effects.epoch() < epoch_store.epoch()
                    || self
                        .validator_state
                        .wait_for_checkpoint_inclusion(&[tx_digest], WAIT_FOR_FINALITY_TIMEOUT)
                        .await
                        .is_ok_and(|inclusion| self.is_indexed(&inclusion, &tx_digest)));
            return Ok((response, executed_locally));
        }

        // Reject malformed transactions before either driver inspects shared
        // inputs or `MoveAuthenticator`. Runs after the cache lookup so that,
        // as on the upstream flow, a resubmission of an executed transaction
        // gets its cached results even if it no longer passes the current
        // epoch's checks (e.g. its expiration epoch has passed).
        transaction
            .validity_check(&epoch_store.tx_validity_check_context())
            .map_err(QuorumDriverError::InvalidTransaction)?;
        // A dependency this fullnode already knows failed, or knows ran in an
        // earlier epoch, can never let the transaction execute.
        self.validator_state
            .check_transaction_dependency_known_outcome(
                transaction.data().transaction(),
                epoch_store.epoch(),
            )
            .map_err(map_dependency_check_error_to_qd)?;

        let driver = self.select_driver(&epoch_store)?;
        let track_request = matches!(&driver, Driver::Transaction(_));
        let contains_shared_object = transaction.contains_shared_object();
        let execute = async {
            let (mut response, seq) = match (driver, wait_for_local_execution) {
                (Driver::Transaction(td), true) => {
                    let in_flight_transactions = self.in_flight_transactions.clone();
                    let validator_state = self.validator_state.clone();
                    let metrics = self.metrics.clone();
                    // Detached so a client disconnect (this future dropped) does
                    // not cancel a submission that may already be in consensus;
                    // the task drives the transaction to finality on its own.
                    join_submission_task(spawn_monitored_task!(Self::submit_with_checkpoint_race(
                        td,
                        in_flight_transactions,
                        validator_state,
                        metrics,
                        request,
                        client_addr,
                        tx_digest,
                    )))
                    .await?
                }
                (Driver::Transaction(td), false) => {
                    let in_flight_transactions = self.in_flight_transactions.clone();
                    let validator_state = self.validator_state.clone();
                    // Detached for the same reason as above.
                    let result = join_submission_task(spawn_monitored_task!(
                        Self::submit_with_transaction_driver(
                            td,
                            in_flight_transactions,
                            validator_state,
                            request,
                            client_addr,
                            false,
                        )
                    ))
                    .await?;
                    (Some(result), None)
                }
                (Driver::Quorum(qd), _) => {
                    let qd_resp = self
                        .execute_transaction_impl(
                            &qd,
                            &epoch_store,
                            request,
                            transaction.clone(),
                            client_addr,
                        )
                        .await?;
                    (Some(quorum_driver_response_to_v1(qd_resp)), None)
                }
            };

            // `needs_cache_rebuild` is derived from finality, not caller intent:
            // the QD fallback path returns `Certified` and a duplicate
            // submission inheriting the outcome of an in-flight certifying
            // submission returns `QuorumExecuted` — neither needs a rebuild —
            // even when the caller asked for `WaitForLocalExecution`, while only
            // the TD skip-cert engine produces `UncertifiedSingleValidator`. The
            // checkpoint sequence comes from `submit_with_checkpoint_race`, which
            // relies on `executed_transactions_to_checkpoint` being written
            // strictly after every tx's effects — so a `Some(seq)` here implies
            // the cache has authoritative effects.
            let needs_cache_rebuild = matches!(
                response.as_ref().map(|r| &r.effects.finality_info),
                None | Some(EffectsFinalityInfo::UncertifiedSingleValidator(_)),
            );

            let executed_locally = if !wait_for_local_execution {
                false
            } else if needs_cache_rebuild {
                let Some(seq) = seq else {
                    // Timed out waiting for the tx to land in a local checkpoint.
                    // In this branch `response` is either `None` (recovery) or
                    // `UncertifiedSingleValidator` (TD skip-cert) — both must
                    // surface as `TimeoutBeforeFinality` rather than leaking
                    // uncorroborated single-validator effects to the client.
                    return Err(QuorumDriverError::TimeoutBeforeFinality);
                };
                match response.as_mut() {
                    Some(existing) => Self::reconcile_effects_from_cache(
                        &self.validator_state,
                        tx_digest,
                        seq,
                        include_events,
                        include_input_objects,
                        include_output_objects,
                        existing,
                        &self.metrics,
                    )?,
                    None => {
                        response = Some(Self::build_response_from_cache(
                            &self.validator_state,
                            tx_digest,
                            seq,
                            include_events,
                            include_input_objects,
                            include_output_objects,
                        )?);
                    }
                }
                // The checkpoint is final, but a read right after the response
                // sees the transaction only once the indexes include it.
                self.validator_state
                    .is_checkpoint_indexed(seq)
                    .unwrap_or(false)
            } else {
                // The response is already 2f+1 certified — from the QuorumDriver,
                // or inherited by a duplicate submission from an in-flight
                // certifying submission — so just confirm local execution
                // finished. Both waits share one deadline: a fullnode often
                // executes the transaction only with its checkpoint, so a shorter
                // limit on the first wait would give up before the second could
                // succeed.
                let deadline = tokio::time::Instant::now() + WAIT_FOR_FINALITY_TIMEOUT;
                let executed = Self::wait_for_finalized_tx_executed_locally_with_timeout(
                    &self.validator_state,
                    &transaction,
                    &self.metrics,
                    deadline,
                )
                .await
                .is_ok();
                add_server_timing("local_execution");
                // Only the checkpoint indexes the transaction, so wait for it too
                // for an index-backed read after the response to see it.
                executed
                    && self
                        .validator_state
                        .wait_for_checkpoint_inclusion(
                            &[tx_digest],
                            deadline.saturating_duration_since(tokio::time::Instant::now()),
                        )
                        .await
                        .is_ok_and(|inclusion| self.is_indexed(&inclusion, &tx_digest))
            };

            let response = response.expect("response must be populated before return");

            // Safety guard: `UncertifiedSingleValidator` finality carries effects
            // from the single submitting validator only — they MUST NOT reach the
            // client without first being corroborated against the local cache. The
            // reachable paths today all either upgrade finality via
            // `reconcile_effects_from_cache` / `build_response_from_cache`, or
            // branch to `TimeoutBeforeFinality`; this guard is the last-chance
            // fallback for a future refactor that forgets to reconcile. Do not
            // remove as dead code.
            if matches!(
                response.effects.finality_info,
                EffectsFinalityInfo::UncertifiedSingleValidator(_)
            ) {
                debug_fatal!(
                    "Uncertified effects (UncertifiedSingleValidator) about to be returned \
                 to the client for tx {:?}",
                    response.effects.effects.transaction_digest()
                );
                return Err(QuorumDriverError::QuorumDriverInternal(IotaError::Unknown(
                    "internal error: transaction effects not finalized".to_string(),
                )));
            }

            Ok((response, executed_locally))
        };
        if track_request {
            self.record_transaction_driver_request(contains_shared_object, execute)
                .await
        } else {
            execute.await
        }
    }

    /// Replace the response's effects, events, and input/output objects with
    /// the authoritative copies derived from the local cache — the local
    /// checkpoint executor has processed the tx, so the cache has the real
    /// data and the TD-returned (single-validator) copies can be discarded.
    ///
    /// `tx_digest` must be the digest of the caller's original transaction,
    /// not the digest carried in `response.effects.effects` — a byzantine
    /// submitter could set the latter to an unrelated (already-executed) tx
    /// so we'd read unrelated effects from the cache.
    ///
    /// The caller must have obtained `checkpoint_seq` from
    /// `wait_for_checkpoint_inclusion` (not just `get_transaction_checkpoint`),
    /// because that function guarantees both the effects write and the
    /// checkpoint-mapping write have landed — it's the only way to avoid the
    /// race between `notify_read_executed_effects_digests` (fires per-tx) and
    /// `insert_finalized_transactions` (fires per-checkpoint, after the
    /// `CheckpointExecutor` has awaited every tx in that checkpoint).
    ///
    /// Upgrades the finality info to `Checkpointed(epoch, checkpoint_seq)`. A
    /// warning is logged if the TD-returned effects digest diverges from the
    /// cache digest, or the submitter claimed events the cache doesn't have
    /// (byzantine submitter or bug).
    fn reconcile_effects_from_cache(
        validator_state: &Arc<AuthorityState>,
        tx_digest: TransactionDigest,
        checkpoint_seq: CheckpointSequenceNumber,
        include_events: bool,
        include_input_objects: bool,
        include_output_objects: bool,
        response: &mut ExecuteTransactionResponseV1,
        metrics: &TransactionOrchestratorMetrics,
    ) -> Result<(), QuorumDriverError> {
        let rebuilt = Self::build_response_from_cache(
            validator_state,
            tx_digest,
            checkpoint_seq,
            include_events,
            include_input_objects,
            include_output_objects,
        )?;

        let td_digest = response.effects.effects.digest();
        let cache_digest = rebuilt.effects.effects.digest();
        if td_digest != cache_digest {
            warn!(
                ?tx_digest,
                ?td_digest,
                ?cache_digest,
                "reconcile_effects_from_cache: TransactionDriver and local cache disagree \
                 on effects digest — replacing with cache (possible byzantine submitter)"
            );
        }
        if include_events && response.events.is_some() && rebuilt.events.is_none() {
            warn!(
                ?tx_digest,
                "reconcile_effects_from_cache: submitter claimed events but cache has \
                 none — discarding (possible byzantine submitter)"
            );
            metrics.skip_effect_cert_events_cache_miss.inc();
        }
        *response = rebuilt;
        Ok(())
    }

    /// Whether `inclusion`, from `wait_for_checkpoint_inclusion`, puts
    /// `digest` in a checkpoint the RPC indexes include, so that a read sent
    /// right after sees it.
    fn is_indexed(
        &self,
        inclusion: &BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>,
        digest: &TransactionDigest,
    ) -> bool {
        inclusion.get(digest).is_some_and(|&(seq, _)| {
            self.validator_state
                .is_checkpoint_indexed(seq)
                .unwrap_or(false)
        })
    }

    /// Build a skip-effect-certification response entirely from the local
    /// cache. The caller must have already obtained `checkpoint_seq` via
    /// `wait_for_checkpoint_inclusion`, which is supposed to guarantee that
    /// the effects write and the checkpoint-mapping write have both landed. A
    /// missing cache entry here would mean a transient races we observed in
    /// practice; mapped to `TimeoutBeforeFinality` so the client retries
    /// rather than seeing a misleading `QuorumDriverInternal`.
    fn build_response_from_cache(
        validator_state: &Arc<AuthorityState>,
        tx_digest: TransactionDigest,
        checkpoint_seq: CheckpointSequenceNumber,
        include_events: bool,
        include_input_objects: bool,
        include_output_objects: bool,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        #[cfg(any(msim, fail_points))]
        if let Some(error) =
            iota_macros::handle_fail_point_arg("transaction-orchestrator-cache-read-error")
        {
            return Err(error);
        }
        let cached = read_cached_transaction_data(
            validator_state,
            &tx_digest,
            include_events,
            include_input_objects,
            include_output_objects,
        )
        .map_err(|e| {
            QuorumDriverError::QuorumDriverInternal(IotaError::Unknown(format!(
                "failed to read cached tx data for {tx_digest:?}: {e:?}"
            )))
        })?
        .ok_or_else(|| {
            // Checkpoint inclusion is supposed to guarantee the cache has
            // effects, but we've seen transient misses; surface as a retriable
            // timeout rather than an internal error.
            warn!(
                ?tx_digest,
                "effects missing from cache after checkpoint inclusion — surfacing as \
                 TimeoutBeforeFinality"
            );
            QuorumDriverError::TimeoutBeforeFinality
        })?;
        let iota_types::transaction_executor::CachedTransactionData {
            effects,
            events,
            input_objects,
            output_objects,
        } = cached;

        let epoch = effects.epoch();
        Ok(ExecuteTransactionResponseV1 {
            effects: FinalizedEffects {
                effects,
                finality_info: EffectsFinalityInfo::Checkpointed(epoch, checkpoint_seq),
            },
            events,
            input_objects,
            output_objects,
            auxiliary_data: None,
        })
    }

    /// Build a response from the local cache for a transaction that has
    /// already been executed on this node. Returns `Ok(None)` when the
    /// transaction has not been executed locally. Unlike
    /// `build_response_from_cache`, no checkpoint sequence is required: local
    /// effects only exist for finalized transactions, so the response is
    /// tagged `QuorumExecuted`.
    fn build_response_from_local_effects(
        validator_state: &Arc<AuthorityState>,
        tx_digest: &TransactionDigest,
        include_events: bool,
        include_input_objects: bool,
        include_output_objects: bool,
    ) -> Result<Option<ExecuteTransactionResponseV1>, QuorumDriverError> {
        let Some(cached) = read_cached_transaction_data(
            validator_state,
            tx_digest,
            include_events,
            include_input_objects,
            include_output_objects,
        )
        .map_err(QuorumDriverError::QuorumDriverInternal)?
        else {
            return Ok(None);
        };
        let iota_types::transaction_executor::CachedTransactionData {
            effects,
            events,
            input_objects,
            output_objects,
        } = cached;

        let epoch = effects.epoch();
        Ok(Some(ExecuteTransactionResponseV1 {
            effects: FinalizedEffects {
                effects,
                finality_info: EffectsFinalityInfo::QuorumExecuted(epoch),
            },
            events,
            input_objects,
            output_objects,
            auxiliary_data: None,
        }))
    }

    /// Executes a transaction without waiting for local checkpoint inclusion.
    ///
    /// Use `TransactionExecutor::execute_transaction_with_metrics` to retain
    /// metrics through a caller-owned finality wait for uncertified effects.
    #[instrument(name = "tx_orchestrator_execute_transaction_v1", level = "trace", skip_all,
        fields(tx_digest = ?request.transaction.digest()))]
    pub async fn execute_transaction_v1(
        &self,
        request: ExecuteTransactionRequestV1,
        skip_certification: bool,
        client_addr: Option<SocketAddr>,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        let mut deferred_metrics = None;
        self.execute_transaction_v1_impl(
            request,
            skip_certification,
            client_addr,
            &mut deferred_metrics,
        )
        .await
    }

    async fn execute_transaction_v1_impl(
        &self,
        request: ExecuteTransactionRequestV1,
        skip_certification: bool,
        client_addr: Option<SocketAddr>,
        deferred_metrics: &mut Option<TransactionExecutionMetrics>,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        let epoch_store = self.validator_state.load_epoch_store_one_call_per_task();

        let transaction = epoch_store
            .verify_transaction(request.transaction.clone())
            .map_err(QuorumDriverError::InvalidUserSignature)?;
        let tx_digest = *transaction.digest();

        // A resubmission of an already-executed transaction is answered from
        // the local cache instead of being driven through the validators
        // again.
        if let Some(response) = Self::build_response_from_local_effects(
            &self.validator_state,
            &tx_digest,
            request.include_events,
            request.include_input_objects,
            request.include_output_objects,
        )? {
            self.metrics.early_cached_response.inc();
            debug!(
                ?tx_digest,
                "Returning cached results for already-executed transaction"
            );
            return Ok(response);
        }

        // Reject malformed transactions before either driver inspects shared
        // inputs or `MoveAuthenticator`. Runs after the cache lookup so that,
        // as on the upstream flow, a resubmission of an executed transaction
        // gets its cached results even if it no longer passes the current
        // epoch's checks (e.g. its expiration epoch has passed).
        transaction
            .validity_check(&epoch_store.tx_validity_check_context())
            .map_err(QuorumDriverError::InvalidTransaction)?;
        // A dependency this fullnode already knows failed, or knows ran in an
        // earlier epoch, can never let the transaction execute.
        self.validator_state
            .check_transaction_dependency_known_outcome(
                transaction.data().transaction(),
                epoch_store.epoch(),
            )
            .map_err(map_dependency_check_error_to_qd)?;

        match self.select_driver(&epoch_store)? {
            Driver::Transaction(td) => {
                let in_flight_transactions = self.in_flight_transactions.clone();
                let validator_state = self.validator_state.clone();
                // v1 does not do an internal wait; callers (e.g. the gRPC
                // execution service) are responsible for their own
                // `wait_for_checkpoint_inclusion` when they need it, and will
                // reconcile the response from the cache there.
                //
                // Detached so a client disconnect does not cancel a submission
                // that may already be in consensus.
                let complete_metrics =
                    self.start_transaction_driver_request(transaction.contains_shared_object());
                let result = join_submission_task(spawn_monitored_task!(
                    Self::submit_with_transaction_driver(
                        td,
                        in_flight_transactions,
                        validator_state,
                        request,
                        client_addr,
                        skip_certification,
                    )
                ))
                .await;
                if result.as_ref().is_ok_and(|response| {
                    matches!(
                        response.effects.finality_info,
                        EffectsFinalityInfo::UncertifiedSingleValidator(_)
                    )
                }) {
                    *deferred_metrics = Some(complete_metrics);
                } else {
                    complete_metrics(result.as_ref().map(|_| ()).map_err(Clone::clone));
                }
                result
            }
            Driver::Quorum(qd) => {
                let qd_resp = self
                    .execute_transaction_impl(&qd, &epoch_store, request, transaction, client_addr)
                    .await?;
                Ok(quorum_driver_response_to_v1(qd_resp))
            }
        }
    }

    /// Submit on the skip-effect-certification path while concurrently
    /// waiting for local checkpoint inclusion. The race is asymmetric:
    ///
    /// - If the **checkpoint** future resolves first (slow driver, e.g. stuck corroborating a
    ///   Byzantine validator's rejection), the driver future is dropped and the caller rebuilds the
    ///   response from the local cache.
    /// - If the **driver** returns first, its result is taken and the checkpoint future is awaited
    ///   to completion (up to the shared `WAIT_FOR_FINALITY_TIMEOUT`) before returning, so the
    ///   caller has a checkpoint sequence to reconcile against.
    ///
    /// Returns `(response, seq)` where `response` is `Some` when the driver
    /// returned a result (which may carry `UncertifiedSingleValidator`
    /// finality requiring rebuild) and `seq` is the checkpoint sequence if
    /// either future yielded it.
    ///
    /// Run inside a detached task so a client disconnect cannot cancel the
    /// race before the checkpoint-sequence bookkeeping completes.
    #[instrument(name = "tx_orchestrator_submit_with_checkpoint_race", level = "trace", skip_all,
        fields(tx_digest = ?tx_digest))]
    async fn submit_with_checkpoint_race(
        td: Arc<TransactionDriver<A>>,
        in_flight_transactions: InFlightTransactions,
        validator_state: Arc<AuthorityState>,
        metrics: Arc<TransactionOrchestratorMetrics>,
        request: ExecuteTransactionRequestV1,
        client_addr: Option<SocketAddr>,
        tx_digest: TransactionDigest,
    ) -> Result<
        (
            Option<ExecuteTransactionResponseV1>,
            Option<CheckpointSequenceNumber>,
        ),
        QuorumDriverError,
    > {
        metrics.local_execution_in_flight.inc();
        let _local_execution_gauge =
            scopeguard::guard(metrics.local_execution_in_flight.clone(), |in_flight| {
                in_flight.dec();
            });
        let local_execution_timer = if request.transaction.data().contains_shared_object() {
            metrics.local_execution_latency_shared_obj.start_timer()
        } else {
            metrics.local_execution_latency_single_writer.start_timer()
        };
        let digests = [tx_digest];
        let checkpoint_inclusion =
            validator_state.wait_for_checkpoint_inclusion(&digests, WAIT_FOR_FINALITY_TIMEOUT);
        tokio::pin!(checkpoint_inclusion);
        let driver = Self::submit_with_transaction_driver(
            td,
            in_flight_transactions,
            validator_state.clone(),
            request,
            client_addr,
            true,
        );

        let seq_for_tx = |inclusion_map: BTreeMap<_, (CheckpointSequenceNumber, _)>| {
            inclusion_map.get(&tx_digest).map(|&(seq, _)| seq)
        };

        let (response, checkpoint_result) = tokio::select! {
            biased;
            // `SubmittedButFetchFailed` is retriable (`ErrorCategory::Unavailable`)
            // so the driver's outer loop reissues submission internally and
            // only returns here as `Ok`, `TimeoutWithLastRetriableError`, or
            // a non-retriable error like `RejectedByValidators`.
            driver_result = driver => {
                let response = match driver_result {
                    Ok(response) => response,
                    Err(error) => {
                        if is_transaction_driver_timeout(&error) {
                            metrics.local_execution_timeout.inc();
                        } else {
                            metrics.local_execution_failure.inc();
                        }
                        return Err(error);
                    }
                };
                (Some(response), (&mut checkpoint_inclusion).await)
            }
            checkpoint_result = &mut checkpoint_inclusion => {
                metrics.skip_effect_cert_checkpoint_overrode_driver.inc();
                // Dropping the cancelled driver closes the in-flight outcome
                // channel; duplicate submissions fall back to waiting for
                // checkpoint inclusion, which this race winning guarantees
                // resolves immediately.
                (None, checkpoint_result)
            }
        };
        let checkpoint_failed = checkpoint_result.is_err();
        let seq = checkpoint_result.ok().and_then(seq_for_tx);
        if matches!(
            response
                .as_ref()
                .map(|response| &response.effects.finality_info),
            None | Some(EffectsFinalityInfo::UncertifiedSingleValidator(_)),
        ) {
            if seq.is_some() {
                metrics.local_execution_success.inc();
            } else {
                if checkpoint_failed {
                    metrics.local_execution_failure.inc();
                } else {
                    metrics.local_execution_timeout.inc();
                }
                return Err(QuorumDriverError::TimeoutBeforeFinality);
            }
        } else {
            // Certified duplicates use the local-execution wait in the caller.
            local_execution_timer.stop_and_discard();
        }
        add_server_timing("local_execution");
        Ok((response, seq))
    }

    /// Submit a transaction via the TransactionDriver (P-COOL flow).
    ///
    /// With `skip_certification = true` the driver may return
    /// `UncertifiedSingleValidator` effects without a 2f+1 broadcast. The
    /// caller (gRPC `execute_transactions` or `execute_transaction_block`)
    /// is then responsible for `wait_for_checkpoint_inclusion` and the
    /// cache-rebuild gate that replaces those single-validator effects with
    /// authoritative data — uncertified data must never reach the client.
    /// See `corroborate_single_validator_error` for the per-submission
    /// fetch-failure recovery flow inside the driver.
    ///
    /// Run inside a detached task so a client disconnect cannot cancel a
    /// `drive_transaction` call that may already be in consensus.
    #[instrument(name = "tx_orchestrator_submit_with_td", level = "trace", skip_all,
        fields(tx_digest = ?request.transaction.digest()))]
    async fn submit_with_transaction_driver(
        td: Arc<TransactionDriver<A>>,
        in_flight_transactions: InFlightTransactions,
        validator_state: Arc<AuthorityState>,
        request: ExecuteTransactionRequestV1,
        client_addr: Option<SocketAddr>,
        skip_certification: bool,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        let tx_digest = *request.transaction.digest();

        // Deduplicate concurrent submissions of the same digest: only the
        // first caller drives the committee-wide submission and publishes its
        // outcome; the rest await that outcome. The guard removes the digest
        // from the in-flight map on every exit path (success, error, timeout,
        // or cancellation) when it is dropped.
        let guard = match TransactionSubmissionGuard::acquire(in_flight_transactions, tx_digest) {
            TransactionSubmission::Driving(guard) => guard,
            TransactionSubmission::AlreadyInFlight(receiver) => {
                debug!(
                    ?tx_digest,
                    "transaction already in flight; awaiting its outcome instead of driving a \
                     duplicate submission"
                );
                return Self::await_in_flight_transaction(
                    receiver,
                    &td,
                    &validator_state,
                    tx_digest,
                    &request,
                    client_addr,
                    skip_certification,
                )
                .await;
            }
        };

        // This call runs inside a task detached from the caller, so the
        // outcome is logged here rather than left to the caller — a
        // disconnected client's continuation never runs and would
        // otherwise never observe it.
        let td_response = match td
            .drive_transaction(
                Some(request.transaction.clone()),
                SubmitTransactionOptions {
                    forwarded_client_addr: client_addr,
                    cut_off_attestors: validator_state.cut_off_attestors(),
                    ..Default::default()
                },
                Some(WAIT_FOR_FINALITY_TIMEOUT),
                skip_certification,
            )
            .await
        {
            Ok(response) => response,
            Err(e) => {
                warn!(?tx_digest, "TransactionDriver submission failed: {e}");
                let error = map_td_error_to_qd(e);
                guard.publish(Err(error.clone()));
                return Err(error);
            }
        };

        debug!(?tx_digest, "TransactionDriver submission succeeded");

        let td_response = Arc::new(td_response);
        guard.publish(Ok(td_response.clone()));
        // Dropping the guard closes the channel, releasing its copy of the
        // response unless a duplicate submission still holds a receiver — in
        // the common no-duplicate case the response is then moved into the
        // reply instead of cloned.
        drop(guard);
        let td_response = Arc::try_unwrap(td_response).unwrap_or_else(|shared| (*shared).clone());

        Ok(Self::response_from_driver_response(td_response, &request))
    }

    /// Build a caller-specific response from a driver response, honoring the
    /// caller's include flags.
    fn response_from_driver_response(
        td_response: QuorumTransactionResponse,
        request: &ExecuteTransactionRequestV1,
    ) -> ExecuteTransactionResponseV1 {
        let QuorumTransactionResponse {
            effects,
            events,
            input_objects,
            output_objects,
            auxiliary_data,
        } = td_response;
        ExecuteTransactionResponseV1 {
            effects: convert_td_to_qd_effects(effects),
            events: request.include_events.then_some(events).flatten(),
            input_objects: request
                .include_input_objects
                .then_some(input_objects)
                .flatten(),
            output_objects: request
                .include_output_objects
                .then_some(output_objects)
                .flatten(),
            auxiliary_data: request
                .include_auxiliary_data
                .then_some(auxiliary_data)
                .flatten(),
        }
    }

    /// Await the outcome of an already in-flight submission of `tx_digest`
    /// instead of starting a second committee-wide submission for the same
    /// transaction. Resolves to that submission's outcome — running the
    /// effects-certification step first if the outcome does not satisfy this
    /// caller — falls back to waiting for checkpoint inclusion if the
    /// driving submission went away without publishing one (checkpoint-race
    /// cancellation, panic, or shutdown), and returns
    /// `TimeoutBeforeFinality` if nothing is published within
    /// `WAIT_FOR_FINALITY_TIMEOUT` or the follow-up effects certification
    /// does not complete within another `WAIT_FOR_FINALITY_TIMEOUT`.
    async fn await_in_flight_transaction(
        mut receiver: watch::Receiver<Option<InFlightSubmissionResult>>,
        td: &Arc<TransactionDriver<A>>,
        validator_state: &Arc<AuthorityState>,
        tx_digest: TransactionDigest,
        request: &ExecuteTransactionRequestV1,
        client_addr: Option<SocketAddr>,
        skip_certification: bool,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        // The `Ref` returned by `wait_for` is a read guard and must not be
        // held across an await, so the outcome is cloned out before
        // branching. `wait_for` only returns a value matching its predicate,
        // so `Some` is guaranteed on success; a closed channel yields `None`.
        let published = tokio::time::timeout(
            WAIT_FOR_FINALITY_TIMEOUT,
            receiver.wait_for(|outcome| outcome.is_some()),
        )
        .await
        .map_err(|_elapsed| QuorumDriverError::TimeoutBeforeFinality)?
        .ok()
        .and_then(|outcome_ref| outcome_ref.clone());

        let Some(outcome) = published else {
            // Channel closed without an outcome: the driving submission went
            // away without publishing — routinely because its checkpoint
            // race observed the transaction in a local checkpoint and
            // cancelled it, exceptionally on panic or shutdown. Checkpoint
            // inclusion is the remaining signal of the outcome.
            return Self::response_from_checkpoint_inclusion(validator_state, tx_digest, request)
                .await;
        };
        let td_response = outcome?;

        let uncertified = matches!(
            td_response.effects.finality_info,
            TdEffectsFinalityInfo::UncertifiedSingleValidator(_)
        );
        if uncertified && !skip_certification {
            // The in-flight submission already drove the transaction into
            // consensus; only the 2f+1 effects certification is missing for
            // this caller. Certify the effects directly instead of starting
            // a second committee-wide submission or waiting for a checkpoint
            // inclusion the caller never asked for. `certify_transaction` is
            // internally bounded only by committee size times its per-request
            // timeout, so cap it to the same client-facing budget the driving
            // submission gets for its whole `drive_transaction` call.
            let certified = tokio::time::timeout(
                WAIT_FOR_FINALITY_TIMEOUT,
                td.certify_transaction(
                    tx_digest,
                    SubmitTransactionOptions {
                        forwarded_client_addr: client_addr,
                        ..Default::default()
                    },
                ),
            )
            .await
            .map_err(|_elapsed| QuorumDriverError::TimeoutBeforeFinality)?
            .map_err(map_td_error_to_qd)?;
            return Ok(Self::response_from_driver_response(certified, request));
        }

        Ok(Self::response_from_driver_response(
            (*td_response).clone(),
            request,
        ))
    }

    /// Wait for `tx_digest` to reach a local checkpoint and build the
    /// response from the authoritative cache. The fallback outcome signal
    /// for a duplicate whose driving submission went away without
    /// publishing; the result carries `Checkpointed` finality, so it
    /// satisfies every caller. Times out with `TimeoutBeforeFinality` if
    /// the transaction does not get checkpointed in time.
    async fn response_from_checkpoint_inclusion(
        validator_state: &Arc<AuthorityState>,
        tx_digest: TransactionDigest,
        request: &ExecuteTransactionRequestV1,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        let digests = [tx_digest];
        // The caller has typically already waited a full timeout on the
        // outcome channel, but this wait is still required: it is what
        // yields the checkpoint sequence and guarantees the checkpoint
        // mapping write has landed (see `reconcile_effects_from_cache`).
        // When the transaction is already checkpointed — the routine reason
        // the fallback fires — it resolves immediately; only after a
        // driving-task death does it actually wait, as the last remaining
        // signal of the outcome.
        let seq = validator_state
            .wait_for_checkpoint_inclusion(&digests, WAIT_FOR_FINALITY_TIMEOUT)
            .await
            .ok()
            .and_then(|inclusion| inclusion.get(&tx_digest).map(|&(seq, _)| seq))
            .ok_or(QuorumDriverError::TimeoutBeforeFinality)?;
        Self::build_response_from_cache(
            validator_state,
            tx_digest,
            seq,
            request.include_events,
            request.include_input_objects,
            request.include_output_objects,
        )
    }

    /// Submit a transaction via the QuorumDriver. `transaction` must be the
    /// signature-verified form of `request.transaction`, and the caller must
    /// have run `validity_check` on it beforehand.
    #[instrument(level = "trace", skip_all, fields(tx_digest = ?request.transaction.digest()))]
    async fn execute_transaction_impl(
        &self,
        quorum_driver: &Arc<QuorumDriverHandler<A>>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        request: ExecuteTransactionRequestV1,
        transaction: VerifiedTransaction,
        client_addr: Option<SocketAddr>,
    ) -> Result<QuorumDriverResponse, QuorumDriverError> {
        let (_in_flight_metrics_guards, good_response_metrics) =
            self.update_metrics(transaction.contains_shared_object());
        let tx_digest = *transaction.digest();
        debug!(?tx_digest, "TO Received transaction execution request.");

        let (_e2e_latency_timer, _txn_finality_timer) = if transaction.contains_shared_object() {
            (
                self.metrics.request_latency_shared_obj.start_timer(),
                self.metrics
                    .wait_for_finality_latency_shared_obj
                    .start_timer(),
            )
        } else {
            (
                self.metrics.request_latency_single_writer.start_timer(),
                self.metrics
                    .wait_for_finality_latency_single_writer
                    .start_timer(),
            )
        };

        // TODO: refactor all the gauge and timer metrics with `monitored_scope`
        let wait_for_finality_gauge = self.metrics.wait_for_finality_in_flight.clone();
        wait_for_finality_gauge.inc();
        let _wait_for_finality_gauge = scopeguard::guard(wait_for_finality_gauge, |in_flight| {
            in_flight.dec();
        });

        let ticket = self
            .submit(
                quorum_driver,
                epoch_store.clone(),
                transaction.clone(),
                request,
                client_addr,
            )
            .await
            .map_err(|e| {
                warn!(?tx_digest, "QuorumDriverInternalError: {e:?}");
                QuorumDriverError::QuorumDriverInternal(e)
            })?;

        let Ok(result) = timeout(WAIT_FOR_FINALITY_TIMEOUT, ticket).await else {
            debug!(?tx_digest, "Timeout waiting for transaction finality.");
            self.metrics.wait_for_finality_timeout.inc();
            return Err(QuorumDriverError::TimeoutBeforeFinality);
        };
        add_server_timing("wait_for_finality");

        drop(_txn_finality_timer);
        drop(_wait_for_finality_gauge);
        self.metrics.wait_for_finality_finished.inc();

        match result {
            Err(err) => {
                warn!(?tx_digest, "QuorumDriverInternalError: {err:?}");
                Err(QuorumDriverError::QuorumDriverInternal(err))
            }
            Ok(Err(err)) => Err(err),
            Ok(Ok(response)) => {
                good_response_metrics.inc();
                Ok(response)
            }
        }
    }

    /// Submits the transaction to Quorum Driver for execution.
    /// Returns an awaitable Future.
    #[instrument(name = "tx_orchestrator_submit", level = "trace", skip_all)]
    async fn submit(
        &self,
        quorum_driver: &Arc<QuorumDriverHandler<A>>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        transaction: VerifiedTransaction,
        request: ExecuteTransactionRequestV1,
        client_addr: Option<SocketAddr>,
    ) -> IotaResult<impl Future<Output = IotaResult<QuorumDriverResult>> + '_> {
        let tx_digest = *transaction.digest();
        let ticket = self.notifier.register_one(&tx_digest);
        // TODO(william) need to also write client adr to pending tx log below
        // so that we can re-execute with this client addr if we restart
        if self
            .pending_tx_log
            .write_pending_transaction_maybe(&transaction)
            .await?
        {
            debug!(?tx_digest, "no pending request in flight, submitting.");
            quorum_driver
                .submit_transaction_no_ticket(request.clone(), client_addr)
                .await?;
        }
        // It's possible that the transaction effects is already stored in DB at this
        // point. So we also subscribe to that. If we hear from `effects_await`
        // first, it means the ticket misses the previous notification, and we
        // want to ask quorum driver to form a certificate for us again, to
        // serve this request.
        let cache_reader = self.validator_state.get_transaction_cache_reader().clone();
        let qd = quorum_driver.clone();
        Ok(async move {
            let digests = [tx_digest];
            let effects_await =
                epoch_store.within_alive_epoch(cache_reader.try_notify_read_executed_effects(
                    "TransactionOrchestrator::notify_read_submit_with_qd",
                    &digests,
                ));
            // let-and-return necessary to satisfy borrow checker.
            let res = match select(ticket, effects_await.boxed()).await {
                Either::Left((quorum_driver_response, _)) => Ok(quorum_driver_response),
                Either::Right((_, unfinished_quorum_driver_task)) => {
                    debug!(
                        ?tx_digest,
                        "Effects are available in DB, use quorum driver to get a certificate"
                    );
                    qd.submit_transaction_no_ticket(request, client_addr)
                        .await?;
                    Ok(unfinished_quorum_driver_task.await)
                }
            };
            res
        })
    }

    #[instrument(
        name = "tx_orchestrator_wait_for_finalized_tx_executed_locally_with_timeout",
        level = "debug",
        skip_all,
        fields(tx_digest = ?transaction.digest()),
        err
    )]
    async fn wait_for_finalized_tx_executed_locally_with_timeout(
        validator_state: &Arc<AuthorityState>,
        transaction: &VerifiedTransaction,
        metrics: &TransactionOrchestratorMetrics,
        deadline: tokio::time::Instant,
    ) -> IotaResult {
        let tx_digest = *transaction.digest();
        metrics.local_execution_in_flight.inc();
        let _metrics_guard =
            scopeguard::guard(metrics.local_execution_in_flight.clone(), |in_flight| {
                in_flight.dec();
            });

        let _guard = if transaction.contains_shared_object() {
            metrics.local_execution_latency_shared_obj.start_timer()
        } else {
            metrics.local_execution_latency_single_writer.start_timer()
        };
        debug!(
            ?tx_digest,
            "Waiting for finalized tx to be executed locally."
        );
        match tokio::time::timeout_at(
            deadline,
            validator_state
                .get_transaction_cache_reader()
                .try_notify_read_executed_effects_digests(
                    "TransactionOrchestrator::notify_read_wait_for_local_execution",
                    &[tx_digest],
                ),
        )
        .instrument(trace_span!("local_execution"))
        .await
        {
            Err(_elapsed) => {
                debug!(
                    ?tx_digest,
                    "Waiting for finalized tx to be executed locally timed out."
                );
                metrics.local_execution_timeout.inc();
                Err(IotaError::Timeout)
            }
            Ok(Err(err)) => {
                debug!(
                    ?tx_digest,
                    "Waiting for finalized tx to be executed locally failed with error: {:?}", err
                );
                metrics.local_execution_failure.inc();
                Err(IotaError::TransactionOrchestratorLocalExecution {
                    error: err.to_string(),
                })
            }
            Ok(Ok(_)) => {
                metrics.local_execution_success.inc();
                Ok(())
            }
        }
    }

    // TODO: Potentially cleanup this function and pending transaction log.
    async fn loop_pending_transaction_log(
        mut effects_receiver: Receiver<QuorumDriverEffectsQueueResult>,
        pending_transaction_log: Arc<WritePathPendingTransactionLog>,
    ) {
        loop {
            match effects_receiver.recv().await {
                Ok(Ok((transaction, ..))) => {
                    let tx_digest = transaction.digest();
                    if let Err(err) = pending_transaction_log.finish_transaction(tx_digest) {
                        error!(
                            ?tx_digest,
                            "Failed to finish transaction in pending transaction log: {err}"
                        );
                    }
                }
                Ok(Err((tx_digest, _err))) => {
                    if let Err(err) = pending_transaction_log.finish_transaction(&tx_digest) {
                        error!(
                            ?tx_digest,
                            "Failed to finish transaction in pending transaction log: {err}"
                        );
                    }
                }
                Err(RecvError::Closed) => {
                    error!("Sender of effects subscriber queue has been dropped!");
                    return;
                }
                Err(RecvError::Lagged(skipped_count)) => {
                    warn!("Skipped {skipped_count} transasctions in effects subscriber queue.");
                }
            }
        }
    }

    /// Returns the quorum driver, or `None` when the node booted under
    /// P-COOL. Test-only: submissions must go through the per-request
    /// driver selection.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn quorum_driver(&self) -> Option<&Arc<QuorumDriverHandler<A>>> {
        self.quorum_driver.as_ref()
    }

    /// Owned variant of [`Self::quorum_driver`].
    #[cfg(any(test, feature = "test-utils"))]
    pub fn clone_quorum_driver(&self) -> Option<Arc<QuorumDriverHandler<A>>> {
        self.quorum_driver.clone()
    }

    /// Returns the transaction driver's aggregator; it always exists and its
    /// reconfig observer keeps it current.
    pub fn clone_authority_aggregator(&self) -> Arc<AuthorityAggregator<A>> {
        self.transaction_driver.authority_aggregator().load_full()
    }

    /// Returns an effects receiver only while the quorum driver is the
    /// currently selected flow and this node can serve it; the P-COOL flow
    /// has no effects broadcast.
    pub fn subscribe_to_effects_queue(&self) -> Option<Receiver<QuorumDriverEffectsQueueResult>> {
        let epoch_store = self.validator_state.load_epoch_store_one_call_per_task();
        if epoch_store.protocol_config().enable_pcool_flow() {
            return None;
        }
        self.quorum_driver
            .as_ref()
            .map(|quorum_driver| quorum_driver.subscribe_to_effects())
    }

    /// Runs driver selection for `epoch_store` and reports its outcome.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn select_driver_for_testing(
        &self,
        epoch_store: &AuthorityPerEpochStore,
    ) -> Result<(), QuorumDriverError> {
        self.select_driver(epoch_store).map(|_| ())
    }

    async fn record_transaction_driver_request<T>(
        &self,
        contains_shared_object: bool,
        request: impl Future<Output = Result<T, QuorumDriverError>>,
    ) -> Result<T, QuorumDriverError> {
        let complete_metrics = self.start_transaction_driver_request(contains_shared_object);
        let result = request.await;
        complete_metrics(result.as_ref().map(|_| ()).map_err(Clone::clone));
        result
    }

    fn start_transaction_driver_request(
        &self,
        contains_shared_object: bool,
    ) -> TransactionExecutionMetrics {
        let metrics = self.metrics.clone();
        let (request_gauge, good_response) = if contains_shared_object {
            metrics.total_req_received_shared_object.inc();
            (
                metrics.req_in_flight_shared_object.clone(),
                metrics.good_response_shared_object.clone(),
            )
        } else {
            metrics.total_req_received_single_writer.inc();
            (
                metrics.req_in_flight_single_writer.clone(),
                metrics.good_response_single_writer.clone(),
            )
        };
        request_gauge.inc();
        let request_gauge = scopeguard::guard(request_gauge, |in_flight| {
            in_flight.dec();
        });
        let (request_timer, finality_timer) = if contains_shared_object {
            (
                self.metrics.request_latency_shared_obj.start_timer(),
                self.metrics
                    .wait_for_finality_latency_shared_obj
                    .start_timer(),
            )
        } else {
            (
                self.metrics.request_latency_single_writer.start_timer(),
                self.metrics
                    .wait_for_finality_latency_single_writer
                    .start_timer(),
            )
        };
        self.metrics.wait_for_finality_in_flight.inc();
        let finality_gauge = scopeguard::guard(
            self.metrics.wait_for_finality_in_flight.clone(),
            |in_flight| {
                in_flight.dec();
            },
        );

        Box::new(move |result| {
            let _guards = (request_gauge, request_timer, finality_timer, finality_gauge);
            if result.as_ref().is_err_and(is_transaction_driver_timeout) {
                metrics.wait_for_finality_timeout.inc();
            } else {
                metrics.wait_for_finality_finished.inc();
            }
            if result.is_ok() {
                good_response.inc();
            }
            add_server_timing("wait_for_finality");
        })
    }

    fn update_metrics(
        &'_ self,
        contains_shared_object: bool,
    ) -> (impl Drop, &'_ GenericCounter<AtomicU64>) {
        let (in_flight, good_response) = if contains_shared_object {
            self.metrics.total_req_received_shared_object.inc();
            (
                self.metrics.req_in_flight_shared_object.clone(),
                &self.metrics.good_response_shared_object,
            )
        } else {
            self.metrics.total_req_received_single_writer.inc();
            (
                self.metrics.req_in_flight_single_writer.clone(),
                &self.metrics.good_response_single_writer,
            )
        };
        in_flight.inc();
        (
            scopeguard::guard(in_flight, |in_flight| {
                in_flight.dec();
            }),
            good_response,
        )
    }

    fn schedule_txes_in_log(
        pending_tx_log: Arc<WritePathPendingTransactionLog>,
        quorum_driver: Arc<QuorumDriverHandler<A>>,
    ) {
        if std::env::var("SKIP_LOADING_FROM_PENDING_TX_LOG").is_ok() {
            info!("Skipping loading pending transactions from pending_tx_log.");
            return;
        }
        spawn_logged_monitored_task!(async move {
            let pending_txes = pending_tx_log
                .load_all_pending_transactions()
                .expect("failed to load all pending transactions");
            info!(
                "Recovering {} pending transactions from pending_tx_log.",
                pending_txes.len()
            );
            for (i, tx) in pending_txes.into_iter().enumerate() {
                // TODO: ideally pending_tx_log would not contain VerifiedTransaction, but that
                // requires a migration.
                let tx = tx.into_inner();
                let tx_digest = *tx.digest();
                // It's not impossible we fail to enqueue a task but that's not the end of
                // world. TODO(william) correctly extract client_addr from logs
                if let Err(err) = quorum_driver
                    .submit_transaction_no_ticket(
                        ExecuteTransactionRequestV1 {
                            transaction: tx,
                            include_events: true,
                            include_input_objects: false,
                            include_output_objects: false,
                            include_auxiliary_data: false,
                        },
                        None,
                    )
                    .await
                {
                    warn!(
                        ?tx_digest,
                        "Failed to enqueue transaction from pending_tx_log, err: {err:?}"
                    );
                } else {
                    debug!(?tx_digest, "Enqueued transaction from pending_tx_log");
                    if (i + 1) % 1000 == 0 {
                        info!("Enqueued {} transactions from pending_tx_log.", i + 1);
                    }
                }
            }
            // Transactions will be cleaned up in
            // loop_execute_finalized_tx_locally() after they
            // produce effects.
        });
    }

    pub fn load_all_pending_transactions(&self) -> IotaResult<Vec<VerifiedTransaction>> {
        self.pending_tx_log.load_all_pending_transactions()
    }

    /// Reports whether a driver submission of `tx_digest` is in flight, and
    /// if so how many duplicate submissions are awaiting its outcome.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn in_flight_duplicates_for_testing(&self, tx_digest: &TransactionDigest) -> Option<usize> {
        self.in_flight_transactions
            .lock()
            .get(tx_digest)
            .map(|sender| sender.receiver_count())
    }
}

/// Convert a `QuorumDriverResponse` (contains
/// `VerifiedCertifiedTransactionEffects`) to the V1 response format that uses
/// `FinalizedEffects`.
fn quorum_driver_response_to_v1(response: QuorumDriverResponse) -> ExecuteTransactionResponseV1 {
    let QuorumDriverResponse {
        effects_cert,
        events,
        input_objects,
        output_objects,
        auxiliary_data,
    } = response;
    ExecuteTransactionResponseV1 {
        effects: FinalizedEffects::new_from_effects_cert(effects_cert.into()),
        events,
        input_objects,
        output_objects,
        auxiliary_data,
    }
}

/// Convert a `transaction_driver_types::FinalizedEffects` into a
/// `quorum_driver_types::FinalizedEffects`.
fn convert_td_to_qd_effects(td: TdFinalizedEffects) -> FinalizedEffects {
    let finality_info = match td.finality_info {
        TdEffectsFinalityInfo::Certified(sig) => EffectsFinalityInfo::Certified(sig),
        TdEffectsFinalityInfo::Checkpointed(epoch, seq) => {
            EffectsFinalityInfo::Checkpointed(epoch, seq)
        }
        TdEffectsFinalityInfo::QuorumExecuted(epoch) => EffectsFinalityInfo::QuorumExecuted(epoch),
        TdEffectsFinalityInfo::UncertifiedSingleValidator(epoch) => {
            EffectsFinalityInfo::UncertifiedSingleValidator(epoch)
        }
    };
    FinalizedEffects {
        effects: td.effects,
        finality_info,
    }
}

/// Map a `TransactionDriverError` to a `QuorumDriverError` for client
/// reporting. The variant choice signals retriability: clients retry on
/// `QuorumDriverInternal`, `FailedWithTransientErrorAfterMaximumAttempts`,
/// and `TimeoutBeforeFinality`, but treat `InvalidTransaction`,
/// `InvalidUserSignature`, and `RejectedByValidators` as terminal.
/// An overload-dominated timeout maps to the retriable `SystemOverload` or
/// `SystemOverloadRetryAfter` instead of `TimeoutBeforeFinality`. Any other
/// timeout after a failed attempt carries that attempt's error.
/// Submission-time rejections that cannot succeed on resubmission must
/// therefore not be reported as internal.
fn map_td_error_to_qd(e: TransactionDriverError) -> QuorumDriverError {
    use TransactionDriverError::*;
    match e {
        ValidationFailed { error } => {
            QuorumDriverError::InvalidUserSignature(IotaError::InvalidSignature { error })
        }
        TimeoutWithLastRetriableError { last_error, .. } => match last_error {
            Some(last_error) => map_overload_to_qd(&last_error).unwrap_or_else(|| {
                QuorumDriverError::TimeoutBeforeFinalityWithErrors {
                    last_error: last_error.to_string(),
                }
            }),
            None => QuorumDriverError::TimeoutBeforeFinality,
        },
        RejectedByValidators {
            submission_non_retriable_errors,
            ..
        } => {
            // f+1 stake of validators returned non-retriable errors during
            // submission (bad signature, malformed tx, lock conflict, ...),
            // or a quorum rejected it for an input object they do not have.
            // Some verdicts depend on validator-local state, so this does not
            // prove the transaction can never execute; the variant is kept
            // distinct from `InvalidTransaction` so clients can tell the two
            // apart. The driver sorts the messages by stake.
            QuorumDriverError::RejectedByValidators {
                errors: submission_non_retriable_errors
                    .errors
                    .into_iter()
                    .map(|(msg, _, _, _)| msg)
                    .collect(),
            }
        }
        Aborted {
            submission_retriable_errors,
            submission_non_retriable_errors,
            ..
        } => {
            // Driver exhausted the validator list without reaching the f+1
            // non-retriable threshold — most failures were transient
            // (validator down, network, overload). Surface as retriable so
            // the client can resubmit.
            let attempts = count_validator_attempts(&submission_retriable_errors)
                + count_validator_attempts(&submission_non_retriable_errors);
            QuorumDriverError::FailedWithTransientErrorAfterMaximumAttempts {
                total_attempts: attempts,
            }
        }
        other @ ForkedExecution { .. } => {
            // Validators disagree on effects digests — a protocol-level
            // invariant violation, never a client retry case. Log loud so
            // on-call sees it; surface as internal.
            let msg = other.to_string();
            error!("TransactionDriver observed forked execution: {msg}");
            QuorumDriverError::QuorumDriverInternal(IotaError::Unknown(msg))
        }
        other @ ClientInternal { .. } => {
            let msg = other.to_string();
            warn!("TransactionDriver client-internal error: {msg}");
            QuorumDriverError::QuorumDriverInternal(IotaError::Unknown(msg))
        }
        other @ SubmittedButFetchFailed { .. } => {
            let msg = other.to_string();
            warn!("TransactionDriver submitted transaction but failed to fetch effects: {msg}");
            QuorumDriverError::QuorumDriverInternal(IotaError::Unknown(msg))
        }
    }
}

/// Maps an overload-dominated aborted attempt to an overload error, so the
/// validators' retry hints reach the client instead of a generic timeout.
fn map_overload_to_qd(e: &TransactionDriverError) -> Option<QuorumDriverError> {
    use iota_types::{base_types::ConciseableName, error::ErrorCategory};

    if !e.is_overload_dominated() {
        return None;
    }
    let TransactionDriverError::Aborted {
        submission_retriable_errors,
        submission_non_retriable_errors,
        ..
    } = e
    else {
        return None;
    };
    let mut overloaded_stake = 0;
    let mut errors: GroupedErrors = Vec::new();
    for (msg, names, stake, category) in submission_retriable_errors
        .errors
        .iter()
        .chain(submission_non_retriable_errors.errors.iter())
    {
        if *category != ErrorCategory::ValidatorOverloaded {
            continue;
        }
        overloaded_stake += *stake;
        errors.push((
            IotaError::Unknown(msg.clone()),
            *stake,
            names.iter().map(|n| n.concise_owned()).collect(),
        ));
    }
    Some(
        match submission_retriable_errors.median_retry_after_secs() {
            Some(retry_after_secs) => QuorumDriverError::SystemOverloadRetryAfter {
                overload_stake: overloaded_stake,
                errors,
                retry_after_secs,
            },
            None => QuorumDriverError::SystemOverload {
                overloaded_stake,
                errors,
            },
        },
    )
}

/// Maps an error of `check_transaction_dependency_known_outcome`: a known
/// outcome of the dependency makes the transaction invalid, a failed read of
/// its effects does not.
fn map_dependency_check_error_to_qd(error: IotaError) -> QuorumDriverError {
    match error {
        IotaError::UserInput { .. } => QuorumDriverError::InvalidTransaction(error),
        _ => QuorumDriverError::QuorumDriverInternal(error),
    }
}

fn count_validator_attempts(errors: &AggregatedRequestErrors) -> u32 {
    errors
        .errors
        .iter()
        .map(|(_, authorities, _, _)| authorities.len() as u32)
        .sum()
}

/// Await a detached submission task, surfacing a task panic as an internal
/// error.
async fn join_submission_task<T>(
    handle: tokio::task::JoinHandle<Result<T, QuorumDriverError>>,
) -> Result<T, QuorumDriverError> {
    handle.await.unwrap_or_else(|e| {
        Err(QuorumDriverError::QuorumDriverInternal(IotaError::Unknown(
            format!("transaction submission task panicked: {e}"),
        )))
    })
}

fn is_transaction_driver_timeout(error: &QuorumDriverError) -> bool {
    // Overload-dominated TransactionDriver timeouts retain the validators' retry hints.
    matches!(
        error,
        QuorumDriverError::TimeoutBeforeFinality
            | QuorumDriverError::TimeoutBeforeFinalityWithErrors { .. }
            | QuorumDriverError::SystemOverload { .. }
            | QuorumDriverError::SystemOverloadRetryAfter { .. }
    )
}

/// Prometheus metrics which can be displayed in Grafana, queried and alerted on
#[derive(Clone)]
pub struct TransactionOrchestratorMetrics {
    total_req_received_single_writer: GenericCounter<AtomicU64>,
    total_req_received_shared_object: GenericCounter<AtomicU64>,

    good_response_single_writer: GenericCounter<AtomicU64>,
    good_response_shared_object: GenericCounter<AtomicU64>,

    req_in_flight_single_writer: GenericGauge<AtomicI64>,
    req_in_flight_shared_object: GenericGauge<AtomicI64>,

    wait_for_finality_in_flight: GenericGauge<AtomicI64>,
    wait_for_finality_finished: GenericCounter<AtomicU64>,
    wait_for_finality_timeout: GenericCounter<AtomicU64>,

    local_execution_in_flight: GenericGauge<AtomicI64>,
    local_execution_success: GenericCounter<AtomicU64>,
    local_execution_timeout: GenericCounter<AtomicU64>,
    local_execution_failure: GenericCounter<AtomicU64>,

    early_cached_response: GenericCounter<AtomicU64>,

    // Bumped when the skip-effect-certification path reconciles against the
    // local cache but the cache has no events for a tx the single submitter
    // claimed had events. Uncertified events are rejected and the request
    // fails via the safety guard.
    skip_effect_cert_events_cache_miss: GenericCounter<AtomicU64>,

    // Bumped when local checkpoint inclusion completes before the TD
    // skip-effect-certification call returns. Indicates the driver was slow
    // (e.g., corroborating a single-validator rejection) and the checkpoint
    // race cancelled the in-flight driver work in favor of rebuilding from
    // the local cache.
    skip_effect_cert_checkpoint_overrode_driver: GenericCounter<AtomicU64>,

    request_latency_single_writer: Histogram,
    request_latency_shared_obj: Histogram,
    wait_for_finality_latency_single_writer: Histogram,
    wait_for_finality_latency_shared_obj: Histogram,
    local_execution_latency_single_writer: Histogram,
    local_execution_latency_shared_obj: Histogram,
}

// Note that labeled-metrics are stored upfront individually
// to mitigate the perf hit by MetricsVec.
// See https://github.com/tikv/rust-prometheus/tree/master/static-metric
impl TransactionOrchestratorMetrics {
    pub fn new(registry: &Registry) -> Self {
        let total_req_received = register_int_counter_vec_with_registry!(
            "tx_orchestrator_total_req_received",
            "Total number of executions request Transaction Orchestrator receives, group by tx type",
            &["tx_type"],
            registry;
            MetricLevel::Warn,
        )
            .unwrap();

        let total_req_received_single_writer =
            total_req_received.with_label_values(&[TX_TYPE_SINGLE_WRITER_TX]);
        let total_req_received_shared_object =
            total_req_received.with_label_values(&[TX_TYPE_SHARED_OBJ_TX]);

        let good_response = register_int_counter_vec_with_registry!(
            "tx_orchestrator_good_response",
            "Total number of good responses Transaction Orchestrator generates, group by tx type",
            &["tx_type"],
            registry;
            MetricLevel::Warn,
        )
        .unwrap();

        let good_response_single_writer =
            good_response.with_label_values(&[TX_TYPE_SINGLE_WRITER_TX]);
        let good_response_shared_object = good_response.with_label_values(&[TX_TYPE_SHARED_OBJ_TX]);

        let req_in_flight = register_int_gauge_vec_with_registry!(
            "tx_orchestrator_req_in_flight",
            "Number of requests in flights Transaction Orchestrator processes, group by tx type",
            &["tx_type"],
            registry;
            MetricLevel::Warn,
        )
        .unwrap();

        let req_in_flight_single_writer =
            req_in_flight.with_label_values(&[TX_TYPE_SINGLE_WRITER_TX]);
        let req_in_flight_shared_object = req_in_flight.with_label_values(&[TX_TYPE_SHARED_OBJ_TX]);

        let request_latency = register_histogram_vec_with_registry!(
            "tx_orchestrator_request_latency",
            "Time spent in processing one Transaction Orchestrator request",
            &["tx_type"],
            iota_metrics::COARSE_LATENCY_SEC_BUCKETS.to_vec(),
            registry;
            MetricLevel::Warn,
        )
        .unwrap();
        let wait_for_finality_latency = register_histogram_vec_with_registry!(
            "tx_orchestrator_wait_for_finality_latency",
            "Time spent in waiting for one Transaction Orchestrator request gets finalized",
            &["tx_type"],
            iota_metrics::COARSE_LATENCY_SEC_BUCKETS.to_vec(),
            registry;
            MetricLevel::Warn,
        )
        .unwrap();
        let local_execution_latency = register_histogram_vec_with_registry!(
            "tx_orchestrator_local_execution_latency",
            "Time spent in waiting for one Transaction Orchestrator gets locally executed",
            &["tx_type"],
            iota_metrics::COARSE_LATENCY_SEC_BUCKETS.to_vec(),
            registry;
            MetricLevel::Warn,
        )
        .unwrap();

        Self {
            total_req_received_single_writer,
            total_req_received_shared_object,
            good_response_single_writer,
            good_response_shared_object,
            req_in_flight_single_writer,
            req_in_flight_shared_object,
            wait_for_finality_in_flight: register_int_gauge_with_registry!(
                "tx_orchestrator_wait_for_finality_in_flight",
                "Number of in flight txns Transaction Orchestrator are waiting for finality for",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            wait_for_finality_finished: register_int_counter_with_registry!(
                "tx_orchestrator_wait_for_finality_finished",
                "Total number of txns Transaction Orchestrator gets responses for before timeout, either success or failure",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            wait_for_finality_timeout: register_int_counter_with_registry!(
                "tx_orchestrator_wait_for_finality_timeout",
                "Total number of txns timing out in waiting for finality Transaction Orchestrator handles",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            local_execution_in_flight: register_int_gauge_with_registry!(
                "tx_orchestrator_local_execution_in_flight",
                "Number of local execution txns in flights Transaction Orchestrator handles",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            local_execution_success: register_int_counter_with_registry!(
                "tx_orchestrator_local_execution_success",
                "Total number of successful local execution txns Transaction Orchestrator handles",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            local_execution_timeout: register_int_counter_with_registry!(
                "tx_orchestrator_local_execution_timeout",
                "Total number of timed-out local execution txns Transaction Orchestrator handles",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            local_execution_failure: register_int_counter_with_registry!(
                "tx_orchestrator_local_execution_failure",
                "Total number of failed local execution txns Transaction Orchestrator handles",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            early_cached_response: register_int_counter_with_registry!(
                "tx_orchestrator_early_cached_response",
                "Total number of requests returning cached results for already-executed transactions",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            skip_effect_cert_events_cache_miss: register_int_counter_with_registry!(
                "tx_orchestrator_skip_effect_cert_events_cache_miss",
                "Number of skip-effect-certification responses rejected because the \
                 single submitter claimed to have events but the local cache did not \
                 corroborate them",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            skip_effect_cert_checkpoint_overrode_driver: register_int_counter_with_registry!(
                "tx_orchestrator_skip_effect_cert_checkpoint_overrode_driver",
                "Number of skip-effect-certification requests where local checkpoint \
                 inclusion completed before the TransactionDriver call returned; the \
                 driver future was cancelled and the response was rebuilt from cache",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            request_latency_single_writer: request_latency
                .with_label_values(&[TX_TYPE_SINGLE_WRITER_TX]),
            request_latency_shared_obj: request_latency.with_label_values(&[TX_TYPE_SHARED_OBJ_TX]),
            wait_for_finality_latency_single_writer: wait_for_finality_latency
                .with_label_values(&[TX_TYPE_SINGLE_WRITER_TX]),
            wait_for_finality_latency_shared_obj: wait_for_finality_latency
                .with_label_values(&[TX_TYPE_SHARED_OBJ_TX]),
            local_execution_latency_single_writer: local_execution_latency
                .with_label_values(&[TX_TYPE_SINGLE_WRITER_TX]),
            local_execution_latency_shared_obj: local_execution_latency
                .with_label_values(&[TX_TYPE_SHARED_OBJ_TX]),
        }
    }

    pub fn new_for_tests() -> Self {
        let registry = Registry::new();
        Self::new(&registry)
    }
}

#[async_trait::async_trait]
impl<A> iota_types::transaction_executor::TransactionExecutor for TransactionOrchestrator<A>
where
    A: AuthorityAPI + Send + Sync + 'static + Clone,
{
    async fn execute_transaction(
        &self,
        request: ExecuteTransactionRequestV1,
        skip_certification: bool,
        client_addr: Option<std::net::SocketAddr>,
    ) -> Result<ExecuteTransactionResponseV1, QuorumDriverError> {
        self.execute_transaction_v1(request, skip_certification, client_addr)
            .await
    }

    async fn execute_transaction_with_metrics(
        &self,
        request: ExecuteTransactionRequestV1,
        skip_certification: bool,
        client_addr: Option<SocketAddr>,
    ) -> (
        Result<ExecuteTransactionResponseV1, QuorumDriverError>,
        Option<TransactionExecutionMetrics>,
    ) {
        let mut deferred_metrics = None;
        let result = self
            .execute_transaction_v1_impl(
                request,
                skip_certification,
                client_addr,
                &mut deferred_metrics,
            )
            .await;
        (result, deferred_metrics)
    }

    fn simulate_transaction(
        &self,
        transaction: Transaction,
        checks: VmChecks,
    ) -> Result<SimulateTransactionResult, IotaError> {
        self.validator_state
            .simulate_transaction(transaction, checks)
    }

    /// Wait for the given transactions to be included in a checkpoint.
    ///
    /// Returns a mapping from transaction digest to
    /// `(checkpoint_sequence_number, checkpoint_timestamp_ms)`.
    /// On timeout, returns partial results for any transactions that were
    /// already checkpointed.
    async fn wait_for_checkpoint_inclusion(
        &self,
        digests: &[TransactionDigest],
        timeout: Duration,
    ) -> Result<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>, IotaError> {
        #[cfg(any(msim, fail_points))]
        if let Some(result) =
            iota_macros::handle_fail_point_arg("transaction-executor-checkpoint-inclusion-result")
        {
            return result;
        }
        self.validator_state
            .wait_for_checkpoint_inclusion(digests, timeout)
            .await
    }

    fn retain_cached_objects(&self) -> Box<dyn Send + Sync> {
        Box::new(self.validator_state.retain_objects())
    }

    fn read_transaction_from_cache(
        &self,
        digest: &TransactionDigest,
        include_events: bool,
        include_input_objects: bool,
        include_output_objects: bool,
    ) -> Result<Option<iota_types::transaction_executor::CachedTransactionData>, IotaError> {
        read_cached_transaction_data(
            &self.validator_state,
            digest,
            include_events,
            include_input_objects,
            include_output_objects,
        )
    }
}

/// Read a transaction's authoritative data from the local cache. Returns
/// `Ok(None)` if the tx hasn't been executed locally yet. Shared by the
/// orchestrator's skip-cert response builder and the `TransactionExecutor`
/// trait method consumed by the gRPC handler.
fn read_cached_transaction_data(
    validator_state: &Arc<AuthorityState>,
    digest: &TransactionDigest,
    include_events: bool,
    include_input_objects: bool,
    include_output_objects: bool,
) -> Result<Option<iota_types::transaction_executor::CachedTransactionData>, IotaError> {
    let cache = validator_state.get_transaction_cache_reader();
    let Some(effects) = cache.try_get_executed_effects(digest)? else {
        return Ok(None);
    };

    let events = if include_events && effects.events_digest().is_some() {
        Some(validator_state.get_transaction_events(digest)?)
    } else {
        None
    };

    let input_objects = if include_input_objects {
        Some(
            validator_state
                .get_transaction_input_objects(&effects)
                .map_err(|e| IotaError::Unknown(format!("input objects: {e:?}")))?,
        )
    } else {
        None
    };
    let output_objects = if include_output_objects {
        Some(
            validator_state
                .get_transaction_output_objects(&effects)
                .map_err(|e| IotaError::Unknown(format!("output objects: {e:?}")))?,
        )
    } else {
        None
    };

    Ok(Some(
        iota_types::transaction_executor::CachedTransactionData {
            effects,
            events,
            input_objects,
            output_objects,
        },
    ))
}

/// Successful outcome of an in-flight driver submission: the unfiltered
/// driver response, or the local checkpoint the transaction was observed in
/// when the checkpoint race cancelled the driver (the cache is then the
/// authoritative source of the effects).
/// Outcome of an in-flight driver submission, shared with concurrent
/// submissions of the same digest.
type InFlightSubmissionResult = Result<Arc<QuorumTransactionResponse>, QuorumDriverError>;

/// Digests currently being driven to finality by the TransactionDriver,
/// each with a channel through which the driving submission publishes its
/// outcome to concurrent duplicates.
type InFlightTransactions =
    Arc<Mutex<HashMap<TransactionDigest, watch::Sender<Option<InFlightSubmissionResult>>>>>;

/// Result of trying to register a submission of a digest in the in-flight
/// map: either this caller drives the committee-wide submission, or another
/// submission of the same digest is already in flight and this caller should
/// await its published outcome instead.
enum TransactionSubmission {
    Driving(TransactionSubmissionGuard),
    AlreadyInFlight(watch::Receiver<Option<InFlightSubmissionResult>>),
}

/// Tracks a transaction that is being submitted to finality so that
/// concurrent submissions of the same digest deduplicate.
///
/// Held only by the driving submission, which must `publish` its outcome so
/// concurrent duplicates can return it. Dropping the guard removes the
/// digest from the in-flight map on every exit path (success, error,
/// timeout, and cancellation); receivers subscribed before removal still
/// observe a published outcome, and if the entry is removed without any
/// outcome (checkpoint-race cancellation, panic, or shutdown) the closed
/// channel tells duplicates to fall back to checkpoint inclusion.
struct TransactionSubmissionGuard {
    in_flight_transactions: InFlightTransactions,
    tx_digest: TransactionDigest,
}

impl TransactionSubmissionGuard {
    fn acquire(
        in_flight_transactions: InFlightTransactions,
        tx_digest: TransactionDigest,
    ) -> TransactionSubmission {
        {
            let mut in_flight = in_flight_transactions.lock();
            match in_flight.entry(tx_digest) {
                Entry::Occupied(entry) => {
                    return TransactionSubmission::AlreadyInFlight(entry.get().subscribe());
                }
                Entry::Vacant(entry) => {
                    let (sender, _initial_receiver) = watch::channel(None);
                    entry.insert(sender);
                    debug!(?tx_digest, "added transaction to in-flight map");
                }
            }
        }
        TransactionSubmission::Driving(Self {
            in_flight_transactions,
            tx_digest,
        })
    }

    /// Publish the submission outcome to concurrent duplicate submissions.
    /// The outcome is stored in the channel even when nobody is subscribed
    /// yet, so a duplicate that subscribes after this call but before the
    /// entry is removed still reads it instead of a closed channel.
    fn publish(&self, result: InFlightSubmissionResult) {
        if let Some(sender) = self.in_flight_transactions.lock().get(&self.tx_digest) {
            sender.send_replace(Some(result));
        }
    }
}

impl Drop for TransactionSubmissionGuard {
    fn drop(&mut self) {
        self.in_flight_transactions.lock().remove(&self.tx_digest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcool_metrics_are_exposed_with_default_groups() {
        let (filter, errors) = iota_metrics::MetricGroups::default().startup_filter(None);
        assert!(errors.is_empty());
        let registry = Registry::new_custom(None, None, Some(Arc::new(filter))).unwrap();
        let driver = TransactionDriverMetrics::new(&registry);
        let _orchestrator = TransactionOrchestratorMetrics::new(&registry);
        driver
            .drive_transaction_errors
            .with_label_values(&["Unavailable"])
            .inc();
        driver
            .validator_submit_transaction_errors
            .with_label_values(&["validator", "Unavailable"])
            .inc();
        driver
            .validator_submit_transaction_successes
            .with_label_values(&["validator"])
            .inc();
        driver
            .validator_selections
            .with_label_values(&["validator"])
            .inc();
        driver
            .transaction_retries
            .with_label_values(&["success"])
            .observe(0.0);

        let families = registry.gather();
        for (prefix, expected) in [("transaction_driver_", 20), ("tx_orchestrator_", 16)] {
            assert_eq!(
                families
                    .iter()
                    .filter(|family| family.name().starts_with(prefix))
                    .count(),
                expected,
                "missing default metrics for {prefix}"
            );
        }
        registry
            .filter()
            .set_runtime_filter(prometheus_filtered::FilterSource::new("off"))
            .unwrap();
        assert!(registry.gather().is_empty());
    }

    fn acquire_driving(
        in_flight: &InFlightTransactions,
        tx_digest: TransactionDigest,
    ) -> TransactionSubmissionGuard {
        match TransactionSubmissionGuard::acquire(in_flight.clone(), tx_digest) {
            TransactionSubmission::Driving(guard) => guard,
            TransactionSubmission::AlreadyInFlight(_) => {
                panic!("expected to acquire the driving submission")
            }
        }
    }

    fn acquire_duplicate(
        in_flight: &InFlightTransactions,
        tx_digest: TransactionDigest,
    ) -> watch::Receiver<Option<InFlightSubmissionResult>> {
        match TransactionSubmissionGuard::acquire(in_flight.clone(), tx_digest) {
            TransactionSubmission::Driving(_) => {
                panic!("expected the digest to already be in flight")
            }
            TransactionSubmission::AlreadyInFlight(receiver) => receiver,
        }
    }

    #[tokio::test]
    async fn duplicate_submission_receives_published_outcome() {
        let in_flight = InFlightTransactions::default();
        let tx_digest = TransactionDigest::random();

        let guard = acquire_driving(&in_flight, tx_digest);
        let mut receiver = acquire_duplicate(&in_flight, tx_digest);

        guard.publish(Err(QuorumDriverError::TimeoutBeforeFinality));
        drop(guard);

        // The published outcome must survive the guard drop for receivers
        // subscribed before the entry was removed.
        let outcome = receiver
            .wait_for(|outcome| outcome.is_some())
            .await
            .expect("outcome was published before the sender dropped")
            .clone()
            .expect("wait_for only returns once the outcome is Some");
        assert!(matches!(
            outcome,
            Err(QuorumDriverError::TimeoutBeforeFinality)
        ));
        assert!(
            in_flight.lock().is_empty(),
            "guard drop must remove the in-flight entry"
        );
    }

    #[tokio::test]
    async fn duplicate_subscribing_after_publish_receives_outcome() {
        let in_flight = InFlightTransactions::default();
        let tx_digest = TransactionDigest::random();

        let guard = acquire_driving(&in_flight, tx_digest);
        guard.publish(Err(QuorumDriverError::TimeoutBeforeFinality));

        // Subscribing between the publish and the entry removal must still
        // resolve to the outcome; falling back to checkpoint inclusion here
        // would cost the duplicate a full finality timeout.
        let mut receiver = acquire_duplicate(&in_flight, tx_digest);
        drop(guard);

        let outcome = receiver
            .wait_for(|outcome| outcome.is_some())
            .await
            .expect("the outcome is stored in the channel regardless of subscribers")
            .clone()
            .expect("wait_for only returns once the outcome is Some");
        assert!(matches!(
            outcome,
            Err(QuorumDriverError::TimeoutBeforeFinality)
        ));
    }

    #[tokio::test]
    async fn dropped_guard_without_outcome_closes_channel() {
        let in_flight = InFlightTransactions::default();
        let tx_digest = TransactionDigest::random();

        let guard = acquire_driving(&in_flight, tx_digest);
        let mut receiver = acquire_duplicate(&in_flight, tx_digest);
        drop(guard);

        receiver
            .wait_for(|outcome| outcome.is_some())
            .await
            .expect_err("dropping the guard without publishing must close the channel");
        assert!(in_flight.lock().is_empty());

        // The digest can be driven again once the entry is gone.
        let _guard = acquire_driving(&in_flight, tx_digest);
    }

    async fn build_orchestrator_with_pcool(
        enable_pcool: bool,
    ) -> (
        Arc<AuthorityState>,
        TransactionOrchestrator<NetworkAuthorityClient>,
        tempfile::TempDir,
        tokio::sync::broadcast::Sender<IotaSystemState>,
    ) {
        use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};

        use crate::{
            authority::test_authority_builder::TestAuthorityBuilder,
            authority_aggregator::AuthorityAggregatorBuilder,
        };

        telemetry_subscribers::init_for_testing();
        let network_config =
            iota_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir().build();

        let mut protocol_config =
            ProtocolConfig::get_for_version(ProtocolVersion::MAX, Chain::Unknown);
        protocol_config.set_enable_pcool_flow_for_testing(enable_pcool);
        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .with_protocol_config(protocol_config)
            .build()
            .await;

        let (aggregator, _clients) =
            AuthorityAggregatorBuilder::from_genesis(&network_config.genesis)
                .build_network_clients();
        let (reconfig_tx, reconfig_rx) = tokio::sync::broadcast::channel(16);
        let tempdir = tempfile::tempdir().unwrap();
        let orchestrator = TransactionOrchestrator::new_with_auth_aggregator(
            Arc::new(aggregator),
            state.clone(),
            reconfig_rx,
            tempdir.path(),
            &Registry::new(),
            None,
        );
        (state, orchestrator, tempdir, reconfig_tx)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transaction_driver_request_metrics_track_outcomes() {
        let (_state, orchestrator, _tempdir, _reconfig_tx) =
            build_orchestrator_with_pcool(true).await;
        for contains_shared_object in [false, true] {
            orchestrator
                .record_transaction_driver_request(contains_shared_object, async { Ok(()) })
                .await
                .unwrap();
        }
        for error in [
            QuorumDriverError::TimeoutBeforeFinality,
            QuorumDriverError::TimeoutBeforeFinalityWithErrors {
                last_error: "unavailable".to_string(),
            },
            QuorumDriverError::SystemOverload {
                overloaded_stake: 4000,
                errors: vec![],
            },
            QuorumDriverError::SystemOverloadRetryAfter {
                overload_stake: 4000,
                errors: vec![],
                retry_after_secs: 1,
            },
            QuorumDriverError::RejectedByValidators {
                errors: vec!["rejected".to_string()],
            },
            QuorumDriverError::FailedWithTransientErrorAfterMaximumAttempts { total_attempts: 4 },
        ] {
            let result = orchestrator
                .record_transaction_driver_request(false, async { Err::<(), _>(error.clone()) })
                .await;
            assert_eq!(result, Err(error));
        }

        let metrics = &orchestrator.metrics;
        assert_eq!(metrics.total_req_received_single_writer.get(), 7);
        assert_eq!(metrics.total_req_received_shared_object.get(), 1);
        assert_eq!(metrics.good_response_single_writer.get(), 1);
        assert_eq!(metrics.good_response_shared_object.get(), 1);
        assert_eq!(metrics.wait_for_finality_finished.get(), 4);
        assert_eq!(metrics.wait_for_finality_timeout.get(), 4);
        assert_eq!(metrics.req_in_flight_single_writer.get(), 0);
        assert_eq!(metrics.req_in_flight_shared_object.get(), 0);
        assert_eq!(metrics.wait_for_finality_in_flight.get(), 0);
        assert_eq!(metrics.request_latency_single_writer.get_sample_count(), 7);
        assert_eq!(metrics.request_latency_shared_obj.get_sample_count(), 1);
        assert_eq!(
            metrics
                .wait_for_finality_latency_single_writer
                .get_sample_count(),
            7
        );
        assert_eq!(
            metrics
                .wait_for_finality_latency_shared_obj
                .get_sample_count(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transaction_driver_request_metrics_defer_finality_until_completion() {
        let (_state, orchestrator, _tempdir, _reconfig_tx) =
            build_orchestrator_with_pcool(true).await;
        let complete = orchestrator.start_transaction_driver_request(false);
        let metrics = &orchestrator.metrics;
        assert_eq!(metrics.total_req_received_single_writer.get(), 1);
        assert_eq!(metrics.req_in_flight_single_writer.get(), 1);
        assert_eq!(metrics.wait_for_finality_in_flight.get(), 1);
        assert_eq!(metrics.good_response_single_writer.get(), 0);
        assert_eq!(metrics.wait_for_finality_finished.get(), 0);
        assert_eq!(metrics.wait_for_finality_timeout.get(), 0);
        assert_eq!(
            metrics
                .wait_for_finality_latency_single_writer
                .get_sample_count(),
            0
        );

        complete(Err(QuorumDriverError::TimeoutBeforeFinality));

        assert_eq!(metrics.req_in_flight_single_writer.get(), 0);
        assert_eq!(metrics.wait_for_finality_in_flight.get(), 0);
        assert_eq!(metrics.good_response_single_writer.get(), 0);
        assert_eq!(metrics.wait_for_finality_finished.get(), 0);
        assert_eq!(metrics.wait_for_finality_timeout.get(), 1);
        assert_eq!(
            metrics
                .wait_for_finality_latency_single_writer
                .get_sample_count(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transaction_driver_request_metrics_release_gauges_on_cancellation() {
        let (_state, orchestrator, _tempdir, _reconfig_tx) =
            build_orchestrator_with_pcool(true).await;
        let metrics = &orchestrator.metrics;
        {
            let request = orchestrator.record_transaction_driver_request(
                true,
                std::future::pending::<Result<(), QuorumDriverError>>(),
            );
            tokio::pin!(request);
            assert!(futures::poll!(&mut request).is_pending());
            assert_eq!(metrics.req_in_flight_shared_object.get(), 1);
            assert_eq!(metrics.wait_for_finality_in_flight.get(), 1);
        }
        assert_eq!(metrics.req_in_flight_shared_object.get(), 0);
        assert_eq!(metrics.wait_for_finality_in_flight.get(), 0);
        assert_eq!(metrics.good_response_shared_object.get(), 0);
        assert_eq!(metrics.wait_for_finality_finished.get(), 0);
        assert_eq!(metrics.wait_for_finality_timeout.get(), 0);
        assert_eq!(metrics.request_latency_shared_obj.get_sample_count(), 1);
    }

    /// A flag-off boot builds the quorum driver and runs WAL recovery at
    /// construction.
    #[tokio::test(flavor = "multi_thread")]
    async fn qd_recovery_eager_on_flag_off_boot() {
        let (state, orchestrator, _tempdir, _reconfig_tx) =
            build_orchestrator_with_pcool(false).await;
        assert!(orchestrator.quorum_driver().is_some());
        assert!(
            orchestrator
                .select_driver_for_testing(&state.epoch_store_for_testing())
                .is_ok()
        );
    }

    /// A node booted under P-COOL has no quorum driver. After a rollback it
    /// must reject quorum-driver selection until restarted.
    #[tokio::test(flavor = "multi_thread")]
    async fn flag_on_boot_rejects_selection_after_rollback() {
        use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};

        let (state, orchestrator, _tempdir, _reconfig_tx) =
            build_orchestrator_with_pcool(true).await;
        assert!(orchestrator.quorum_driver().is_none());

        // Selection under the flag serves the P-COOL flow.
        assert!(
            orchestrator
                .select_driver_for_testing(&state.epoch_store_for_testing())
                .is_ok()
        );

        // Epoch 1 with P-COOL off: selection and the effects queue must both
        // report the missing quorum driver.
        let mut protocol_config =
            ProtocolConfig::get_for_version(ProtocolVersion::MAX, Chain::Unknown);
        protocol_config.set_enable_pcool_flow_for_testing(false);
        state
            .reconfigure_for_testing_with_protocol_config(protocol_config)
            .await;
        let epoch_store = state.epoch_store_for_testing();
        assert_eq!(epoch_store.epoch(), 1);

        assert!(matches!(
            orchestrator.select_driver_for_testing(&epoch_store),
            Err(QuorumDriverError::QuorumDriverInternal(_))
        ));
        assert!(orchestrator.subscribe_to_effects_queue().is_none());
    }

    /// Validator rejections must map to `RejectedByValidators`, not
    /// `InvalidTransaction`: the verdicts can be validator-local, so clients
    /// must be able to tell them apart from a locally proven invalid
    /// transaction. Every grouped reason reaches the client in the driver's
    /// stake order.
    #[test]
    fn map_validator_rejections_to_distinct_variant() {
        use iota_types::error::ErrorCategory;

        use crate::transaction_driver::AggregatedRequestErrors;

        let td_error = TransactionDriverError::RejectedByValidators {
            submission_non_retriable_errors: AggregatedRequestErrors {
                errors: vec![
                    (
                        "Object lock conflict".to_string(),
                        vec![],
                        2500,
                        ErrorCategory::LockConflict,
                    ),
                    (
                        "Gas budget: 10 is lower than min: 1000000".to_string(),
                        vec![],
                        834,
                        ErrorCategory::InvalidTransaction,
                    ),
                ],
                total_stake: 3334,
                stake_requested_retry_after: Default::default(),
            },
            submission_retriable_errors: AggregatedRequestErrors::default(),
        };

        let qd_error = map_td_error_to_qd(td_error);
        let QuorumDriverError::RejectedByValidators { errors } = &qd_error else {
            panic!("expected RejectedByValidators, got {qd_error:?}");
        };
        assert_eq!(
            errors,
            &[
                "Object lock conflict".to_string(),
                "Gas budget: 10 is lower than min: 1000000".to_string(),
            ]
        );
        assert_eq!(qd_error.reason(), "rejected_by_validators");
    }

    fn timeout_with_last_error(last_error: Option<TransactionDriverError>) -> QuorumDriverError {
        map_td_error_to_qd(TransactionDriverError::TimeoutWithLastRetriableError {
            last_error: last_error.map(Box::new),
            attempts: 3,
            timeout: std::time::Duration::from_secs(60),
        })
    }

    fn aborted_with_retriable(retriable_errors: AggregatedRequestErrors) -> TransactionDriverError {
        TransactionDriverError::Aborted {
            submission_non_retriable_errors: AggregatedRequestErrors::default(),
            submission_retriable_errors: retriable_errors,
            observed_effects_digests: crate::transaction_driver::AggregatedEffectsDigests {
                digests: vec![],
            },
        }
    }

    fn bucket(
        msg: &str,
        stake: u64,
        category: iota_types::error::ErrorCategory,
    ) -> (
        String,
        Vec<iota_types::base_types::AuthorityName>,
        u64,
        iota_types::error::ErrorCategory,
    ) {
        (msg.to_string(), vec![], stake, category)
    }

    /// Overload split across delays still beats a larger single bucket. The
    /// 50/50 hint split resolves to the longer delay.
    #[test]
    fn map_overloaded_timeout_to_retry_after() {
        use std::collections::BTreeMap;

        use iota_types::error::ErrorCategory;

        let qd_error =
            timeout_with_last_error(Some(aborted_with_retriable(AggregatedRequestErrors {
                errors: vec![
                    bucket("validator unavailable", 4000, ErrorCategory::Unavailable),
                    bucket("overloaded 10s", 2500, ErrorCategory::ValidatorOverloaded),
                    bucket("overloaded 30s", 2500, ErrorCategory::ValidatorOverloaded),
                ],
                total_stake: 9000,
                stake_requested_retry_after: BTreeMap::from([(10, 2500), (30, 2500)]),
            })));
        let QuorumDriverError::SystemOverloadRetryAfter {
            overload_stake,
            retry_after_secs,
            ..
        } = qd_error
        else {
            panic!("expected SystemOverloadRetryAfter, got {qd_error:?}");
        };
        assert_eq!(overload_stake, 5000);
        assert_eq!(retry_after_secs, 30);
    }

    /// A low-stake validator must not dictate the retry hint.
    #[test]
    fn map_overloaded_timeout_ignores_low_stake_outlier() {
        use std::collections::BTreeMap;

        use iota_types::error::ErrorCategory;

        let qd_error =
            timeout_with_last_error(Some(aborted_with_retriable(AggregatedRequestErrors {
                errors: vec![
                    bucket("overloaded 10s", 7000, ErrorCategory::ValidatorOverloaded),
                    bucket("overloaded 3600s", 1000, ErrorCategory::ValidatorOverloaded),
                ],
                total_stake: 8000,
                stake_requested_retry_after: BTreeMap::from([(10, 7000), (3600, 1000)]),
            })));
        assert!(
            matches!(
                qd_error,
                QuorumDriverError::SystemOverloadRetryAfter {
                    retry_after_secs: 10,
                    ..
                }
            ),
            "expected the 10s majority hint, got {qd_error:?}"
        );
    }

    /// Overload without hints maps to `SystemOverload`. Non-dominant or
    /// absent overload keeps mapping to `TimeoutBeforeFinality`.
    #[test]
    fn map_overloaded_timeout_without_hint_and_non_overload() {
        use iota_types::error::ErrorCategory;

        let qd_error =
            timeout_with_last_error(Some(aborted_with_retriable(AggregatedRequestErrors {
                errors: vec![bucket(
                    "too many transactions pending",
                    5000,
                    ErrorCategory::ValidatorOverloaded,
                )],
                total_stake: 5000,
                stake_requested_retry_after: Default::default(),
            })));
        assert!(
            matches!(qd_error, QuorumDriverError::SystemOverload { overloaded_stake, .. } if overloaded_stake == 5000),
            "expected SystemOverload, got {qd_error:?}"
        );

        // A hint backed by a minority of the overloaded stake is not exposed.
        let qd_error =
            timeout_with_last_error(Some(aborted_with_retriable(AggregatedRequestErrors {
                errors: vec![
                    bucket(
                        "too many transactions pending",
                        6000,
                        ErrorCategory::ValidatorOverloaded,
                    ),
                    bucket("overloaded 3600s", 100, ErrorCategory::ValidatorOverloaded),
                ],
                total_stake: 6100,
                stake_requested_retry_after: std::collections::BTreeMap::from([(3600, 100)]),
            })));
        assert!(
            matches!(qd_error, QuorumDriverError::SystemOverload { overloaded_stake, .. } if overloaded_stake == 6100),
            "expected SystemOverload without a hint, got {qd_error:?}"
        );

        let qd_error =
            timeout_with_last_error(Some(aborted_with_retriable(AggregatedRequestErrors {
                errors: vec![
                    bucket("overloaded 10s", 3500, ErrorCategory::ValidatorOverloaded),
                    bucket("timed out submitting", 3000, ErrorCategory::Unavailable),
                    bucket(
                        "timed out getting effects",
                        2500,
                        ErrorCategory::Unavailable,
                    ),
                ],
                total_stake: 9000,
                stake_requested_retry_after: Default::default(),
            })));
        assert!(matches!(
            qd_error,
            QuorumDriverError::TimeoutBeforeFinalityWithErrors { .. }
        ));

        let qd_error =
            timeout_with_last_error(Some(aborted_with_retriable(AggregatedRequestErrors {
                errors: vec![bucket(
                    "validator unavailable",
                    5000,
                    ErrorCategory::Unavailable,
                )],
                total_stake: 5000,
                stake_requested_retry_after: Default::default(),
            })));
        assert!(matches!(
            qd_error,
            QuorumDriverError::TimeoutBeforeFinalityWithErrors { .. }
        ));

        let qd_error = timeout_with_last_error(None);
        assert!(matches!(qd_error, QuorumDriverError::TimeoutBeforeFinality));
    }

    /// A timeout after a failed attempt reports that attempt's errors, so
    /// the client learns what kept the transaction from finalizing.
    #[test]
    fn map_timeout_to_last_attempt_errors() {
        use iota_types::error::ErrorCategory;

        let qd_error =
            timeout_with_last_error(Some(aborted_with_retriable(AggregatedRequestErrors {
                errors: vec![
                    bucket(
                        "Could not find the referenced object 0x1 at version 5",
                        5000,
                        ErrorCategory::Aborted,
                    ),
                    bucket("validator unavailable", 5000, ErrorCategory::Unavailable),
                ],
                total_stake: 10000,
                stake_requested_retry_after: Default::default(),
            })));
        let QuorumDriverError::TimeoutBeforeFinalityWithErrors { last_error } = &qd_error else {
            panic!("expected TimeoutBeforeFinalityWithErrors, got {qd_error:?}");
        };
        assert!(
            last_error.contains("Could not find the referenced object 0x1 at version 5"),
            "{last_error}"
        );
        assert_eq!(qd_error.reason(), "timeout_before_finality");
    }

    #[test]
    fn map_dependency_check_errors() {
        use iota_types::error::UserInputError;

        let digest = TransactionDigest::random();
        assert!(matches!(
            map_dependency_check_error_to_qd(
                UserInputError::TransactionDependencyFailed { digest }.into()
            ),
            QuorumDriverError::InvalidTransaction(_)
        ));
        assert!(matches!(
            map_dependency_check_error_to_qd(IotaError::Storage("read failed".to_string())),
            QuorumDriverError::QuorumDriverInternal(_)
        ));
    }
}
