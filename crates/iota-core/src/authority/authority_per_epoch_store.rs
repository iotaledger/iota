// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

use arc_swap::{ArcSwap, ArcSwapOption};
use dashmap::DashMap;
use enum_dispatch::enum_dispatch;
use fastcrypto::{groups::bls12381, traits::ToFromBytes};
use fastcrypto_threshold::{dkg_v1, nodes::PartyId};
use futures::{
    StreamExt,
    future::{Either, join_all},
    stream::FuturesUnordered,
};
use iota_common::{
    debug_fatal, fatal, in_test_configuration,
    sync::{notify_once::NotifyOnce, notify_read::NotifyRead},
};
use iota_config::node::ExpensiveSafetyCheckConfig;
use iota_execution::{self, Executor};
use iota_macros::{fail_point, fail_point_arg};
use iota_metrics::{monitored_mpsc::UnboundedReceiver, monitored_scope};
use iota_protocol_config::{
    Chain, PerObjectCongestionControlMode, ProtocolConfig, ProtocolVersion,
};
use iota_sdk_types::{
    Address, CanceledTransaction, CheckpointContents, CheckpointSummary, CheckpointTimestamp,
    DenyRuleSet, ObjectId, ObjectReference, RandomnessRound, SenderSignedTransaction,
    TransactionDenyRulesUpdate, TransactionDigest, TransactionEffects, TransactionEffectsDigest,
    TransactionKind, UserSignature, Version,
};
use iota_storage::mutex_table::{MutexGuard, MutexTable};
use iota_types::{
    attestation::AttestationTotals,
    base_types::{AuthorityName, CommitRound, ConciseableName, EpochId},
    committee::{Committee, CommitteeTrait, StakeUnit},
    crypto::{AuthoritySignInfo, AuthorityStrongQuorumSignInfo},
    digests::ChainIdentifier,
    error::{IotaError, IotaResult},
    executable_transaction::{
        CertificateProof, ExecutableTransaction, VerifiedExecutableTransaction,
    },
    global_state_hash::GlobalStateHash,
    iota_system_state::epoch_start_iota_system_state::{
        EpochStartSystemState, EpochStartSystemStateTrait,
    },
    message_envelope::TrustedEnvelope,
    messages_checkpoint::{
        CheckpointContentsExt, CheckpointSequenceNumber, CheckpointSignatureMessage,
    },
    messages_consensus::{
        AuthorityCapabilitiesV1, ConsensusTransaction, ConsensusTransactionKey,
        ConsensusTransactionKind, SignedAuthorityCapabilitiesV1, TransactionDenyRuleProposal,
        VerifiedAuthorityCapabilitiesV1, VersionedDkgConfirmation,
    },
    signature::VerifyParams,
    storage::{BackingPackageStore, InputKey, ObjectKey},
    transaction::{
        CertifiedTransaction, InputObjectKind, SenderSignedTransactionAPI, TransactionAPI,
        TransactionEnvelope, TransactionKey, TxValidityCheckContext, VerifiedCertificate,
        VerifiedSignedTransaction, VerifiedTransaction,
    },
};
use itertools::izip;
use move_bytecode_utils::module_cache::SyncModuleCache;
use nonempty::NonEmpty;
use parking_lot::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use prometheus_filtered::IntCounter;
use serde::{Deserialize, Serialize};
use tap::TapOptional;
use tokio::{
    sync::{OnceCell, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, trace, warn};
use typed_store::{
    DBMapUtils, Map,
    rocks::{
        DBBatch, DBMap, DBOptions, MetricConf, ReadWriteOptions, default_db_options,
        read_size_from_env,
    },
    rocksdb::Options,
};

use super::{
    authority_store_tables::ENV_VAR_LOCKS_BLOCK_CACHE_SIZE,
    epoch_start_configuration::EpochStartConfigTrait,
    shared_object_congestion_tracker::{
        ExecutionTime, SequencingResult, SharedObjectCongestionTracker,
    },
    transaction_deferral::{
        CongestionReason, DeferralKey, DeferralReason, transaction_deferral_within_limit,
    },
};
use crate::{
    authority::{
        AuthorityMetrics, AuthorityState, ResolverWrapper,
        authority_per_epoch_store::{
            misbehavior::MisbehaviorReportVersion, misbehavior_monitor::MisbehaviorMonitor,
            report_aggregator::ReportAggregator,
        },
        epoch_start_configuration::EpochStartConfiguration,
        shared_object_congestion_tracker::{
            CongestionPerObjectDebt, CongestionTransactionDebt, CongestionWorkerDebt,
        },
        shared_object_version_manager::{
            AssignedTxAndVersions, AssignedVersions, ConsensusSharedObjVerAssignment, Schedulable,
            SharedObjVerManager,
        },
        suggested_gas_price_calculator::SuggestedGasPriceCalculator,
    },
    authority_server::soft_lock::PreConsensusSoftLocks,
    checkpoints::{
        BuilderCheckpointSummary, CheckpointHeight, CheckpointServiceNotify, EpochStats,
        PendingCheckpoint, PendingCheckpointContentsV1, PendingCheckpointInfo,
    },
    consensus_handler::{
        ConsensusCommitInfo, SequencedConsensusTransaction, SequencedConsensusTransactionKey,
        SequencedConsensusTransactionKind, VerifiedSequencedConsensusTransaction,
    },
    epoch::{
        epoch_metrics::EpochMetrics,
        randomness::{
            AdvanceDkgError, CommitTimestampMs, DkgStatus, RandomnessManager, RandomnessReporter,
            SINGLETON_KEY, VersionedProcessedMessage, VersionedUsedProcessedMessages,
        },
        reconfiguration::ReconfigState,
    },
    execution_cache::{ObjectCacheRead, TransactionCacheRead, cache_types::CacheResult},
    execution_scheduler::transaction_manager::{
        AttestationSource, SchedulableAttestedTransaction, VerifiedExecutableAttestedTransaction,
    },
    fallback_fetch::do_fallback_lookup,
    module_cache_metrics::ResolverMetrics,
    overload_monitor::should_reject_tx,
    post_consensus_input_reader::reader::horizon,
    post_consensus_tx_reorder::PostConsensusTxReorder,
    post_consensus_validation::{self, PostConsensusDecision, SavedPostConsensusDecision},
    signature_verifier::*,
    stake_aggregator::StakeAggregator,
};

/// The key where the latest consensus index is stored in the database.
// TODO: Make a single table (e.g., called `variables`) storing all our lonely
// variables in one place.
const LAST_CONSENSUS_STATS_ADDR: u64 = 0;
const RECONFIG_STATE_INDEX: u64 = 0;
const OVERRIDE_PROTOCOL_UPGRADE_BUFFER_STAKE_INDEX: u64 = 0;
pub const EPOCH_DB_PREFIX: &str = "epoch_";

/// Retry-after hint returned when a transaction is dropped by post-consensus
/// load shedding. Chosen to align with the pre-consensus hint
/// (`SEED_UPDATE_DURATION_SECS`) so clients see a consistent backoff - but it's
/// an independent knob: the post-consensus seed is the consensus round, not a
/// time-based seed, so the seed-rotation rationale doesn't apply here.
const POST_CONSENSUS_LOAD_SHEDDING_RETRY_AFTER_SECS: u64 = 30;

// Types for randomness DKG.
pub(crate) type PkG = bls12381::G2Element;
pub(crate) type EncG = bls12381::G2Element;

#[path = "consensus_quarantine.rs"]
pub(crate) mod consensus_quarantine;

#[path = "handler_object_state.rs"]
pub mod handler_object_state;

#[path = "misbehavior.rs"]
pub(crate) mod misbehavior;
#[path = "misbehavior_monitor.rs"]
pub(crate) mod misbehavior_monitor;
#[path = "report_aggregator.rs"]
pub(crate) mod report_aggregator;
#[path = "scorer.rs"]
pub(crate) mod scorer;

use consensus_quarantine::{
    ConsensusCommitOutput, ConsensusOutputCache, ConsensusOutputQuarantine,
};
use handler_object_state::{
    AssignedCommit, CommitIndex, FlushedCommitRows, HandlerObjectState, HandlerProcessedObject,
    handler_rows_for_commit,
};
use iota_types::crypto::AggregateAuthorityPublicKey;
use scorer::{Scoreboard, scores_by_committee_member_index};

// `TxLockGuard` and `TxGuard` are functionally identical right now, but we
// retain a distinction anyway. If we need to support distributed object
// storage, having this distinction will be useful, as we will most likely have
// to re-implement a retry / write-ahead-log at that point.
//
// The legacy names (in the certificate era) were `CertLockGuard` and
// `CertTxGuard`. These are renamed to `TxLockGuard` and `TxGuard`,
// respectively, because these types now (in the certificate-less era)
// cover more consensus transaction kinds, not just certificates.
// The renaming of these internal types is safe and backward-compatible.
pub struct TxLockGuard(#[expect(unused)] MutexGuard);
pub struct TxGuard(TxLockGuard);

impl TxGuard {
    pub fn release(self) {}
    pub fn commit_tx(self) {}
    pub fn as_lock_guard(&self) -> &TxLockGuard {
        &self.0
    }
}

impl TxLockGuard {
    pub fn guard_for_tests() -> Self {
        let lock = Arc::new(parking_lot::Mutex::new(()));
        Self(lock.try_lock_arc().unwrap())
    }
}

/// Container for congestion control parameters commonly used in
/// `SharedObjectCongestionTracker` and `SuggestedGasPriceCalculator`.
/// It can be initialized from a `ProtocolConfig` instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CongestionControlParameters {
    /// Controls the behavior of per-object congestion control. This
    /// field determines how the estimated execution duration of a
    /// transaction is calculated.
    per_object_congestion_control_mode: PerObjectCongestionControlMode,

    /// This field determines how the start time of a transaction should be
    /// assigned. If `true`, the tracker will assign the start time according
    /// to the minimum free execution slot for a transaction over all its
    /// shared objects. If `false`, the tracker will assign the start time
    /// according to the maximum end time of the occupied execution slots
    /// for a transaction over all its shared objects.
    congestion_control_min_free_execution_slot: bool,

    /// Maximum execution duration per shared object per commit. If `None`,
    /// it means that shared-object congestion control is disabled.
    max_execution_duration_per_commit: Option<ExecutionTime>,

    /// Maximum amount that is allowed to overshoot
    /// `max_execution_duration_per_commit`. If `None`, it means that
    /// congestion limit overshoot is disabled.
    max_congestion_limit_overshoot_per_commit: Option<ExecutionTime>,

    /// Maximum number of transactions from a commit that may execute
    /// concurrently (the execution-worker pool size). `Some(n)` activates
    /// execution-worker congestion control; `None` disables it.
    max_concurrent_execution_workers: Option<u16>,

    /// Maximum gas price that can be set in transactions. This field
    /// is only used in `SuggestedGasPriceCalculator` to prevent
    /// suggesting feedback gas price larger this value.
    max_gas_price: u64,

    /// Whether to use congestion limit overshoot in the gas price feedback
    /// mechanism, i.e., this is only used in `SuggestedGasPriceCalculator`.
    use_congestion_limit_overshoot_in_gas_price_feedback_mechanism: bool,

    /// Whether to use a separate gas price feedback mechanism for transactions
    /// using randomness.
    use_separate_gas_price_feedback_mechanism_for_randomness: bool,
}

impl CongestionControlParameters {
    /// Create a new `CongestionControlParameters` from `ProtocolConfig`.
    fn new(protocol_config: &ProtocolConfig) -> Self {
        Self {
            per_object_congestion_control_mode: protocol_config
                .per_object_congestion_control_mode(),
            congestion_control_min_free_execution_slot: protocol_config
                .congestion_control_min_free_execution_slot(),
            max_execution_duration_per_commit: protocol_config
                .max_accumulated_txn_cost_per_object_in_mysticeti_commit_as_option(),
            max_congestion_limit_overshoot_per_commit: protocol_config
                .max_congestion_limit_overshoot_per_commit_as_option(),
            max_concurrent_execution_workers: protocol_config
                .max_concurrent_execution_workers_as_option(),
            max_gas_price: protocol_config.max_gas_price(),
            use_congestion_limit_overshoot_in_gas_price_feedback_mechanism: protocol_config
                .congestion_limit_overshoot_in_gas_price_feedback_mechanism(),
            use_separate_gas_price_feedback_mechanism_for_randomness: protocol_config
                .separate_gas_price_feedback_mechanism_for_randomness(),
        }
    }

    /// Create a new `CongestionControlParameters` for testing.
    #[cfg(test)]
    pub(crate) fn new_for_test(
        per_object_congestion_control_mode: PerObjectCongestionControlMode,
        congestion_control_min_free_execution_slot: bool,
        max_execution_duration_per_commit: Option<ExecutionTime>,
        max_congestion_limit_overshoot_per_commit: Option<ExecutionTime>,
        max_gas_price: u64,
        use_congestion_limit_overshoot_in_gas_price_feedback_mechanism: bool,
        use_separate_gas_price_feedback_mechanism_for_randomness: bool,
    ) -> Self {
        Self {
            per_object_congestion_control_mode,
            congestion_control_min_free_execution_slot,
            max_execution_duration_per_commit,
            max_congestion_limit_overshoot_per_commit,
            // Defaults to disabled; tests that exercise execution-worker
            // congestion control opt in via
            // `set_max_concurrent_execution_workers_for_test`.
            max_concurrent_execution_workers: None,
            max_gas_price,
            use_congestion_limit_overshoot_in_gas_price_feedback_mechanism,
            use_separate_gas_price_feedback_mechanism_for_randomness,
        }
    }

    /// Enable execution-worker congestion control in tests, with `n` workers.
    #[cfg(test)]
    pub(crate) fn set_max_concurrent_execution_workers_for_test(&mut self, n: u16) {
        self.max_concurrent_execution_workers = Some(n);
    }

    /// Get per-object congestion control mode.
    #[cfg(test)]
    pub(super) fn per_object_congestion_control_mode_for_test(
        &self,
    ) -> PerObjectCongestionControlMode {
        self.per_object_congestion_control_mode
    }

    /// Depending on the `PerObjectCongestionControlMode`, different metrics are
    /// used to approximate the expected execution duration of a transaction.
    /// The expected execution duration is what is used to schedule transactions
    /// and allocate resources based on how many transactions can be executed
    /// from a given consensus commit.
    pub(super) fn get_estimated_execution_duration(
        &self,
        transaction: &VerifiedExecutableAttestedTransaction,
    ) -> ExecutionTime {
        match self.per_object_congestion_control_mode {
            PerObjectCongestionControlMode::None => 0,
            PerObjectCongestionControlMode::TotalGasBudget => transaction.gas_budget(),
            PerObjectCongestionControlMode::TotalTxCount => 1,
            PerObjectCongestionControlMode::TotalComputationUnits => {
                transaction.attested_computation_units().unwrap_or_else(|| {
                    transaction
                        .gas_budget()
                        .checked_div(transaction.transaction().gas_price())
                        .unwrap_or(0)
                })
            }
        }
    }

    /// Check whether to use the minimum free execution slot to schedule
    /// execution of a transaction.
    pub(super) fn congestion_control_min_free_execution_slot(&self) -> bool {
        self.congestion_control_min_free_execution_slot
    }

    /// Check whether congestion control is enabled.
    fn is_congestion_control_enabled(&self) -> bool {
        self.max_execution_duration_per_commit.is_some()
    }

    /// The execution-worker concurrency cap, or `None` when execution-worker
    /// congestion control is not active. Active only when the cap is set and
    /// per-object congestion control is enabled; the protocol config
    /// guarantees the PCOOL flow is enabled whenever the cap is set.
    pub(super) fn max_concurrent_execution_workers(&self) -> Option<u16> {
        if self.is_congestion_control_enabled() {
            self.max_concurrent_execution_workers
        } else {
            None
        }
    }

    /// Get maximum execution duration per shared object per commit.
    pub(super) fn max_execution_duration_per_commit(&self) -> Option<ExecutionTime> {
        self.max_execution_duration_per_commit
    }

    /// Get the maximum gas price that can be set in transactions.
    pub(super) fn max_gas_price(&self) -> u64 {
        self.max_gas_price
    }

    /// Whether to use congestion limit overshoot in the gas price feedback
    /// mechanism.
    pub(super) fn use_congestion_limit_overshoot_in_gas_price_feedback_mechanism(&self) -> bool {
        self.use_congestion_limit_overshoot_in_gas_price_feedback_mechanism
    }

    /// Whether to use a separate gas price feedback mechanism for transactions
    /// using randomness.
    pub(super) fn use_separate_gas_price_feedback_mechanism_for_randomness(&self) -> bool {
        self.use_separate_gas_price_feedback_mechanism_for_randomness
    }

    /// Get effective congestion limit per commit, i.e.,
    /// `max_execution_duration_per_commit` plus
    /// `max_congestion_limit_overshoot_per_commit`.
    /// Returns `None` if `max_execution_duration_per_commit` is not set,
    /// i.e., shared-object congestion control is disabled.
    pub(super) fn get_effective_congestion_limit_per_commit(&self) -> Option<ExecutionTime> {
        self.max_execution_duration_per_commit
            .map(|max_execution_duration_per_commit| {
                max_execution_duration_per_commit.saturating_add(
                    // If `max_congestion_limit_overshoot_per_commit` is not set,
                    // add 0 to `max_execution_duration_per_commit`, that is,
                    // ignore congestion limit overshoot.
                    self.max_congestion_limit_overshoot_per_commit
                        .unwrap_or_default(),
                )
            })
    }
}

/// The round from which the transaction `digest` was first deferred, or
/// `commit_round` when it was not deferred before. Every deferral keeps it, so
/// the deferral limit counts from the first deferral.
pub(crate) fn deferred_from_round(
    previously_deferred_tx_digests: &PreviouslyDeferredTransactions,
    digest: &TransactionDigest,
    commit_round: CommitRound,
) -> CommitRound {
    previously_deferred_tx_digests
        .get(digest)
        .map_or(commit_round, |(deferral_key, _)| {
            deferral_key.deferred_from_round()
        })
}

/// An alias type for a collection used to hold previously deferred
/// transactions, where `Option<u64>` is used to hold suggested gas
/// price for transactions deferred due to shared object congestion
/// (`None` for transactions deferred due to "randomness not available",
/// or only for their transaction dependency).
pub(crate) type PreviouslyDeferredTransactions =
    HashMap<TransactionDigest, (DeferralKey, Option<u64>)>;

/// What `process_consensus_transactions` knows so far about the commit's
/// transactions while it schedules them, so a transaction with a dependency
/// input is scheduled only once its dependency is a root.
pub(crate) struct CommitDependencyState {
    /// Every transaction of the commit with a digest, before sequencing.
    batch: HashSet<TransactionDigest>,
    /// Scheduled or cancelled at this commit so far, the roots, each with
    /// whether it executes in the randomness phase.
    scheduled: HashMap<TransactionDigest, bool>,
}

impl CommitDependencyState {
    /// The state for a commit of `transactions`, or `None` when none of them
    /// has a dependency.
    fn new<'a>(
        transactions: impl IntoIterator<Item = &'a VerifiedSequencedConsensusTransaction> + Clone,
    ) -> Option<Self> {
        transactions
            .clone()
            .into_iter()
            .any(|tx| tx.0.transaction.transaction_dependency().is_some())
            .then(|| Self {
                batch: transactions
                    .into_iter()
                    .filter_map(|tx| tx.0.transaction.executable_transaction_digest())
                    .collect(),
                scheduled: HashMap::new(),
            })
    }
}

/// Holds a verified sequenced consensus transaction that is deferred
/// and optionally a suggested gas price for that transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeferredTransaction {
    /// Deferred verified sequenced consensus transaction.
    transaction: VerifiedSequencedConsensusTransaction,

    /// Suggested gas price is `Some(u64)` for transactions deferred due
    /// to shared object congestion if gas price feedback is enabled, and
    /// it is `None` otherwise and for transactions deferred due to
    /// "randomness not available", or only for their transaction dependency.
    suggested_gas_price: Option<u64>,
}

impl DeferredTransaction {
    /// Construct a new `DeferredTransaction` instance from a deferred
    /// verified sequenced consensus transaction and optionally a suggested
    /// gas price for that transaction.
    pub fn new(
        transaction: VerifiedSequencedConsensusTransaction,
        suggested_gas_price: Option<u64>,
    ) -> Self {
        Self {
            transaction,
            suggested_gas_price,
        }
    }

    pub fn suggested_gas_price(&self) -> Option<u64> {
        self.suggested_gas_price
    }
}

/// Represents a scheduling result: a transaction can be either scheduled
/// for execution, or deferred for some reason. Scheduling result is
/// returned by the `try_schedule` method of `AuthorityPerEpochStore`.
#[derive(Debug)]
pub(crate) enum SchedulingResult {
    /// Scheduling result indicating that a transaction is scheduled to be
    /// executed at start time
    Schedule(/* start_time */ ExecutionTime),

    /// Scheduling result indicating that a transaction is deferred
    Defer(DeferralKey, DeferralReason),
}

/// The reason a consensus transaction was cancelled rather than successfully
/// executed.
///
/// Cancelled transactions still pass through the execution engine to unlock
/// owned objects, but they are not executed as normally. The reason is used by
/// `SharedObjVerManager` when assigning cancellation versions to determine
/// the appropriate cancellation behavior (e.g., whether to include a suggested
/// gas price in the cancellation error).
///
/// The legacy name (in the certificate era) was
/// `CancelConsensusCertificateReason`. It is renamed to
/// `CancelConsensusTransactionReason` because this type now (in the
/// P-COOL flow) covers more consensus transaction kinds, not just
/// certificates. The renaming is safe and backward-compatible since this is a
/// fully internal type.
pub enum CancelConsensusTransactionReason {
    /// Transaction was cancelled due to congestion on shared objects it
    /// touches.
    SharedObjectCongestion {
        /// IDs of the congested objects, never empty.
        congested_objects: Vec<ObjectId>,

        /// Optional suggested gas price from the gas price feedback
        /// mechanism.
        suggested_gas_price: Option<u64>,
    },

    /// Transaction was cancelled due to congestion on the execution-worker
    /// pool. No object is the cause.
    ExecutionWorkerCongestion {
        /// Suggested gas price from the gas price feedback mechanism, which
        /// execution-worker congestion control requires.
        suggested_gas_price: Option<u64>,
    },

    /// Transaction was cancelled because the transaction named by its
    /// transaction dependency input was still pending. No object is the
    /// cause, and no gas price would have changed it.
    PendingTransactionDependency,

    /// Transaction was cancelled due to randomness unavailable.
    DkgFailed,
}

/// The outcome of processing a single consensus transaction.
///
/// This is returned by `process_consensus_transaction()` and
/// `process_consensus_system_transaction()` to tell the consensus commit
/// handler how to handle each transaction: schedule it for execution,
/// defer it to a future commit, cancel it, or ignore it.
///
/// The legacy name (in the certificate era) was `ConsensusCertificateResult`.
/// It is renamed to `ConsensusTransactionResult` because this type now (in
/// the P-COOL flow) covers all consensus transaction kinds, not just
/// certificates. The renaming is safe and backward-compatible since this is a
/// fully internal type.
pub enum ConsensusTransactionResult {
    /// The consensus message was ignored (e.g. because it has already been
    /// processed).
    Ignored,

    /// The transaction is scheduled for execution (can be a user tx or a
    /// system tx) with start_time. The start_time is an ExecutionTime assigned
    /// by the SharedObjectCongestionTracker and it implies its
    /// execution order. Before a batch of scheduled transactions are sent
    /// for execution, they will be ordered by their start_time
    /// (ascendingly). start_times of shared object transactions imply
    /// causal ordering. Owned object transactions will always have
    /// start_time 0, meaning they are not dependent on another transaction
    /// and they will not wait for another transaction.
    Scheduled {
        transaction: VerifiedExecutableAttestedTransaction,
        start_time: ExecutionTime,
    },

    /// The transaction should be re-processed at a future commit, specified by
    /// `deferral_key`. If the gas price feedback is enabled,
    /// `suggested_gas_price` is `Some(...)` and indicates a gas price that
    /// the transaction would need to pay to be scheduled in a consensus
    /// commit. If the feedback mechanism is not enabled and for
    /// transactions deferred due to "randomness not available",
    /// the `suggested_gas_price` price field will be set to `None`.
    Deferred {
        deferral_key: DeferralKey,
        suggested_gas_price: Option<u64>,
    },

    /// A message was processed which updates randomness state.
    RandomnessConsensusMessage,

    /// Everything else, e.g. AuthorityCapabilities, CheckpointSignatures, etc.
    ConsensusMessage,

    /// A system message in consensus was ignored (e.g. because of end of
    /// epoch).
    IgnoredSystem,

    /// A will-be-cancelled transaction. It'll still go through execution engine
    /// (but not be executed), unlock any owned objects, and return
    /// corresponding cancellation error according to
    /// `CancelConsensusTransactionReason`.
    Cancelled(
        (
            VerifiedExecutableAttestedTransaction,
            CancelConsensusTransactionReason,
        ),
    ),
}

/// ConsensusStats is versioned because we may iterate on the struct, and it is
/// stored on disk.
#[enum_dispatch]
pub trait ConsensusStatsAPI {
    fn is_initialized(&self) -> bool;

    fn get_num_messages(&self, authority: usize) -> u64;
    fn inc_num_messages(&mut self, authority: usize, num_of_new_messages: u64) -> u64;

    fn get_num_user_transactions(&self, authority: usize) -> u64;
    fn inc_num_user_transactions(&mut self, authority: usize) -> u64;
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[enum_dispatch(ConsensusStatsAPI)]
pub enum ConsensusStats {
    V1(ConsensusStatsV1),
    V2(ConsensusStatsV2),
}

impl ConsensusStats {
    pub fn new(size: usize) -> Self {
        Self::V1(ConsensusStatsV1 {
            num_messages: vec![0; size],
            num_user_transactions: vec![0; size],
        })
    }
}

impl Default for ConsensusStats {
    fn default() -> Self {
        Self::new(0)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ConsensusStatsV1 {
    pub num_messages: Vec<u64>,
    pub num_user_transactions: Vec<u64>,
}

impl ConsensusStatsAPI for ConsensusStatsV1 {
    fn is_initialized(&self) -> bool {
        !self.num_messages.is_empty()
    }

    fn get_num_messages(&self, authority: usize) -> u64 {
        self.num_messages[authority]
    }

    fn inc_num_messages(&mut self, authority: usize, num_of_new_messages: u64) -> u64 {
        self.num_messages[authority] += num_of_new_messages;
        self.num_messages[authority]
    }

    fn get_num_user_transactions(&self, authority: usize) -> u64 {
        self.num_user_transactions[authority]
    }

    fn inc_num_user_transactions(&mut self, authority: usize) -> u64 {
        self.num_user_transactions[authority] += 1;
        self.num_user_transactions[authority]
    }
}

/// Per-authority consensus stats that also count absences.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ConsensusStatsV2 {
    pub num_messages: Vec<u64>,
    pub num_user_transactions: Vec<u64>,
    /// Gaps of at least this many rounds without a committed header of an
    /// authority count as its absence.
    pub absent_rounds_min_gap: u64,
    /// Per authority, the highest round of its committed headers so far, or 0
    /// before its first one.
    pub last_committed_header_round: Vec<u64>,
    /// Per authority, the distinct rounds with a committed header so far.
    pub num_committed_header_rounds: Vec<u64>,
    /// Per authority, the rounds counted as absences so far.
    pub absent_rounds: Vec<u64>,
}

impl ConsensusStatsV2 {
    /// Empty stats for `size` authorities that count gaps of at least
    /// `absent_rounds_min_gap` rounds as absences.
    pub fn new(size: usize, absent_rounds_min_gap: u64) -> Self {
        Self {
            num_messages: vec![0; size],
            num_user_transactions: vec![0; size],
            absent_rounds_min_gap,
            last_committed_header_round: vec![0; size],
            num_committed_header_rounds: vec![0; size],
            absent_rounds: vec![0; size],
        }
    }

    /// Records a committed header of `authority` at `round`. A round not above
    /// the authority's last recorded one is ignored. Otherwise the rounds
    /// since that one (since round 0 for its first header) count in full as
    /// an absence if there are at least `absent_rounds_min_gap` of them.
    pub fn record_committed_header_round(&mut self, authority: usize, round: u64) {
        let last = self.last_committed_header_round[authority];
        if round <= last {
            return;
        }
        let gap = round - last - 1;
        if gap >= self.absent_rounds_min_gap {
            self.absent_rounds[authority] += gap;
        }
        self.num_committed_header_rounds[authority] += 1;
        self.last_committed_header_round[authority] = round;
    }
}

impl ConsensusStatsAPI for ConsensusStatsV2 {
    fn is_initialized(&self) -> bool {
        !self.num_messages.is_empty()
    }

    fn get_num_messages(&self, authority: usize) -> u64 {
        self.num_messages[authority]
    }

    fn inc_num_messages(&mut self, authority: usize, num_of_new_messages: u64) -> u64 {
        self.num_messages[authority] += num_of_new_messages;
        self.num_messages[authority]
    }

    fn get_num_user_transactions(&self, authority: usize) -> u64 {
        self.num_user_transactions[authority]
    }

    fn inc_num_user_transactions(&mut self, authority: usize) -> u64 {
        self.num_user_transactions[authority] += 1;
        self.num_user_transactions[authority]
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, Copy)]
pub struct ExecutionIndices {
    /// The round number of the last committed leader.
    pub last_committed_round: u64,
    /// The index of the last sub-DAG that was executed (either fully or
    /// partially).
    pub sub_dag_index: u64,
    /// The index of the last transaction was executed (used for
    /// crash-recovery).
    pub transaction_index: u64,
}

impl Ord for ExecutionIndices {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            self.last_committed_round,
            self.sub_dag_index,
            self.transaction_index,
        )
            .cmp(&(
                other.last_committed_round,
                other.sub_dag_index,
                other.transaction_index,
            ))
    }
}

impl PartialOrd for ExecutionIndices {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecutionIndicesWithStats {
    pub index: ExecutionIndices,
    // Hash is always 0 and kept for compatibility only.
    pub hash: u64,
    pub stats: ConsensusStats,
}

type ExecutionModuleCache = SyncModuleCache<ResolverWrapper>;

// Data related to VM and Move execution and type layout
pub struct ExecutionComponents {
    pub(crate) executor: Arc<dyn Executor + Send + Sync>,
    // TODO: use strategies (e.g. LRU?) to constraint memory usage
    pub(crate) module_cache: Arc<ExecutionModuleCache>,
    metrics: Arc<ResolverMetrics>,
}

#[cfg(test)]
#[path = "../unit_tests/authority_per_epoch_store_tests.rs"]
pub mod authority_per_epoch_store_tests;

/// The `AuthorityPerEpochStore` struct manages state and resources specific to
/// each epoch within a validator's lifecycle. It includes the validator's name,
/// the committee for the current epoch, and various in-memory caches and
/// notification mechanisms to track the state of transactions and certificates.
/// The struct also incorporates mechanisms for managing signature verification,
/// epoch transitions, and randomness generation. Additionally, it maintains
/// locks and barriers to ensure that tasks related to reconfiguration and epoch
/// transitions are handled correctly and without interference. This struct is
/// designed to manage tasks and data that are valid only within a single epoch.
pub struct AuthorityPerEpochStore {
    /// The name of this authority.
    pub(crate) name: AuthorityName,

    /// Committee of validators for the current epoch.
    committee: Arc<Committee>,

    /// Holds the underlying per-epoch typed store tables.
    /// This is an ArcSwapOption because it needs to be used concurrently,
    /// and it needs to be cleared at the end of the epoch.
    tables: ArcSwapOption<AuthorityEpochTables>,

    /// Holds the outputs of both consensus handler and checkpoint builder in
    /// memory until they are proven not to have forked by a certified
    /// checkpoint.
    consensus_quarantine: RwLock<ConsensusOutputQuarantine>,
    /// Holds various data from consensus_quarantine in a more easily
    /// accessible form.
    consensus_output_cache: ConsensusOutputCache,
    /// The handler object state for the P-COOL flow: the map from transaction
    /// key to assigned commit, and the rows not yet written to the table.
    /// `None` without the flow.
    handler_object_state: Option<HandlerObjectState>,
    /// See [`Self::pcool_bookkeeping_enabled`].
    pcool_bookkeeping_enabled: bool,
    /// See [`Self::fail_next_watcher_completion_for_testing`].
    #[cfg(test)]
    fail_next_watcher_completion: std::sync::atomic::AtomicBool,

    protocol_config: ProtocolConfig,

    // needed for re-opening epoch db.
    parent_path: PathBuf,
    db_options: Option<Options>,

    /// In-memory cache of the content from the reconfig_state db table.
    reconfig_state_mem: RwLock<ReconfigState>,
    consensus_notify_read: NotifyRead<SequencedConsensusTransactionKey, ()>,

    // Subscribers will get notified when a transaction is executed via checkpoint execution.
    // The value is (checkpoint_sequence_number, checkpoint_timestamp_ms).
    executed_transactions_to_checkpoint_notify_read:
        NotifyRead<TransactionDigest, (CheckpointSequenceNumber, u64)>,

    /// Batch verifier for certificates - also caches certificates and tx sigs
    /// that are known to have valid signatures. Lives in per-epoch store
    /// because the caching/batching is only valid within for certs within
    /// the current epoch.
    pub(crate) signature_verifier: SignatureVerifier,

    pub(crate) checkpoint_state_notify_read: NotifyRead<CheckpointSequenceNumber, GlobalStateHash>,

    running_root_notify_read: NotifyRead<CheckpointSequenceNumber, GlobalStateHash>,

    executed_digests_notify_read: NotifyRead<TransactionKey, TransactionDigest>,

    /// In-memory cache of signed effects digests. Populated from disk at
    /// startup, updated on insert, and pruned on checkpoint finalization.
    /// Consulted when reporting effects over RPC to refuse reporting
    /// effects that differ from previously signed effects. Writes still go
    /// to disk for crash recovery.
    signed_effects_digests_cache: DashMap<TransactionDigest, TransactionEffectsDigest>,

    /// Cancellation token used to signal epoch termination to all in-flight
    /// tasks.
    epoch_alive_token: CancellationToken,

    /// In-memory bounded cache for transactions dropped by white-flag conflict
    /// resolution. Allows `wait_for_effects` to return immediately with a
    /// `Rejected` response instead of waiting for the gRPC deadline.
    dropped_tx_status_cache: super::dropped_tx_status_cache::DroppedTxStatusCache,

    /// The attestors cut off for the rest of the epoch, as of the last
    /// checkpoint this node executed: the squared units of their refuted
    /// attestations reached `attestation_max_refuted_units_squared`, so every
    /// validator drops the transactions they attest. A fullnode reads the set
    /// to submit through other validators. Kept by the checkpoint executor.
    cut_off_attestors: RwLock<BTreeSet<AuthorityName>>,

    /// The active deny rule set: the union of the mirrored on-chain state
    /// and the stake-weighted aggregate of the recorded deny rule proposals.
    /// Recomputed via `store_active_transaction_deny_rules` in
    /// `ConsensusOutputQuarantine::push_consensus_output`; seeded on
    /// construction from the epoch-start object state and the
    /// `deny_rule_proposals` table, so enforcement carries across the epoch
    /// boundary before any announcement of the new epoch lands.
    active_transaction_deny_rules: ArcSwap<DenyRuleSet>,

    /// The state the scheduled deny-rule updates bring the
    /// `TransactionDenyRules` object to, and the base of the injection diff:
    /// seeded from the object at epoch start, advanced when a commit
    /// schedules updates — the only commit-deterministic point; execution
    /// completion is not and must not feed back in. A failed update leaves
    /// the object behind until the epoch boundary re-seeds the mirror.
    mirrored_transaction_deny_rules: ArcSwap<DenyRuleSet>,

    /// Pre-consensus soft locks for owned objects (P-COOL flow).
    ///
    /// Set via `OnceCell` rather than passed through the constructor because
    /// the same `Arc` instance must be shared with the gRPC `ValidatorService`
    /// (which acquires locks pre-consensus). The gRPC server is created once
    /// and persists across epochs, while a new `AuthorityPerEpochStore` is
    /// created on each epoch change — so the wiring happens after construction
    /// in `start_epoch_specific_validator_components`. Left empty in tests.
    soft_locks: OnceCell<Arc<PreConsensusSoftLocks>>,

    /// Effects of executed transactions, read by the quarantine flush to
    /// derive a commit's rows of the handler object state. Wired by `AuthorityState`
    /// once the execution cache exists; the next epoch's store inherits it.
    effects_store: OnceCell<Arc<dyn TransactionCacheRead>>,

    /// Used to notify all epoch specific tasks that user certs are closed.
    user_certs_closed_notify: NotifyOnce,

    /// This lock acts as a barrier for tasks that should not be executed in
    /// parallel with reconfiguration See comments in
    /// AuthorityPerEpochStore::epoch_terminated() on how this is used Crash
    /// recovery note: we write next epoch in the database first, and then use
    /// this lock to wait for in-memory tasks for the epoch to finish. If
    /// node crashes at this stage validator will start with the new
    /// epoch(and will open instance of per-epoch store for a new epoch).
    epoch_alive: tokio::sync::RwLock<bool>,
    end_of_publish: Mutex<StakeAggregator<(), true>>,
    /// Pending certificates that are waiting to be sequenced by the consensus.
    /// This is an in-memory 'index' of a
    /// AuthorityPerEpochTables::pending_consensus_transactions. We need to
    /// keep track of those in order to know when to send EndOfPublish message.
    /// Lock ordering: this is a 'leaf' lock, no other locks should be acquired
    /// in the scope of this lock In particular, this lock is always
    /// acquired after taking read or write lock on reconfig state
    pending_consensus_certificates: RwLock<HashSet<TransactionDigest>>,

    /// MutexTable for transaction locks (prevent concurrent execution of same
    /// transaction)
    mutex_table: MutexTable<TransactionDigest>,
    /// MutexTable for signing, so concurrent requests sign a transaction once
    signing_mutex_table: MutexTable<TransactionDigest>,
    /// Mutex table for shared version assignment
    version_assignment_mutex_table: MutexTable<ObjectId>,

    /// The moment when the current epoch started locally on this validator.
    /// Note that this value could be skewed if the node crashed and
    /// restarted in the middle of the epoch. That's ok because this is used
    /// for metric purposes and we could tolerate some skews occasionally.
    pub(crate) epoch_open_time: Instant,

    /// The moment when epoch is closed. We don't care much about crash recovery
    /// because it's a metric that doesn't have to be available for each
    /// epoch, and it's only used during the last few seconds of an epoch.
    epoch_close_time: RwLock<Option<Instant>>,
    pub(crate) metrics: Arc<EpochMetrics>,
    epoch_start_configuration: Arc<EpochStartConfiguration>,

    /// Execution state that has to restart at each epoch change
    execution_component: ExecutionComponents,

    /// Chain identifier
    /// ChainIdentifier is always the true id (digest of genesis checkpoint).
    /// Chain is the nominal identifier and can be overridden for testing
    /// purposes.
    chain: (ChainIdentifier, Chain),

    /// State machine managing randomness DKG and generation.
    randomness_manager: OnceCell<tokio::sync::Mutex<RandomnessManager>>,
    randomness_reporter: OnceCell<RandomnessReporter>,

    /// Set once this node executes downloaded checkpoints for the rest of the
    /// epoch instead of building them from consensus.
    synced_checkpoint_execution: watch::Sender<bool>,
    /// Held by the consensus handler while it processes a commit.
    consensus_commit_guard: tokio::sync::Mutex<()>,
    /// The last commit the consensus handler finished processing, seeded
    /// from the consensus resume point.
    last_handled_commit: std::sync::atomic::AtomicU64,

    /// Monitors local observations of misbehaviors and sends reports.
    pub(crate) misbehavior_monitor: MisbehaviorMonitor,
    /// Aggregates incoming misbehavior reports from peers.
    pub(crate) report_aggregator: ReportAggregator,
    /// Published per-authority score state for this epoch.
    pub(crate) scoreboard: Scoreboard,
}

/// AuthorityEpochTables contains tables that contain data that is only valid
/// within an epoch.
#[derive(DBMapUtils)]
pub struct AuthorityEpochTables {
    /// This is map between the transaction digest and transactions found in the
    /// `transaction_lock`.
    #[default_options_override_fn = "signed_transactions_table_default_config"]
    signed_transactions:
        DBMap<TransactionDigest, TrustedEnvelope<SenderSignedTransaction, AuthoritySignInfo>>,

    /// Map from ObjectReference to transaction locking that object
    #[default_options_override_fn = "owned_object_locked_transactions_table_default_config"]
    owned_object_locked_transactions: DBMap<ObjectReference, LockDetailsWrapper>,

    /// The rows of the handler object state, for P-COOL deterministic
    /// post-consensus validation (see [`handler_object_state`]): every object
    /// version produced by a commit the handler assigned. Written by each
    /// commit's quarantine flush in the same batch as `last_consensus_stats`,
    /// and by the checkpoint executor in a separate batch just before each
    /// checkpoint's outputs. One write per written object version per
    /// commit. Validation reads the row at an input's version by key, and
    /// seeks the rows of the input's id above or below a version, so the
    /// table is indexed by id as well as by key.
    #[default_options_override_fn = "handler_processed_objects_table_default_config"]
    handler_processed_objects: DBMap<ObjectKey, HandlerProcessedObject>,

    /// The `Refuted` attestation totals of each commit that has any (see
    /// [`handler_object_state`]). Written by the commit's quarantine flush in
    /// the same batch as `last_consensus_stats`; read when the store opens.
    attestation_totals_by_commit: DBMap<CommitIndex, AttestationTotals>,

    /// Signatures over transaction effects that we have signed and returned to
    /// users. We store this to avoid re-signing the same effects twice.
    /// Note that this may contain signatures for effects from previous epochs,
    /// in the case that a user requests a signature for effects from a
    /// previous epoch. However, the signature is still epoch-specific and
    /// so is stored in the epoch store.
    effects_signatures: DBMap<TransactionDigest, AuthoritySignInfo>,

    /// When we sign a TransactionEffects, we must record the digest of the
    /// effects in order to refuse to sign different effects for the same
    /// transaction later, e.g. after a re-execution of an uncommitted
    /// transaction produced divergent results.
    /// Entries are removed from this table after the transaction in question
    /// has been committed to a checkpoint.
    signed_effects_digests: DBMap<TransactionDigest, TransactionEffectsDigest>,

    /// Signatures of transaction certificates that are executed locally.
    transaction_cert_signatures: DBMap<TransactionDigest, AuthorityStrongQuorumSignInfo>,

    /// Next available shared object versions for each shared object.
    next_shared_object_versions: DBMap<ObjectId, Version>,

    /// Track which transactions have been processed in
    /// handle_consensus_transaction. We must be sure to advance
    /// next_shared_object_versions exactly once for each transaction we receive
    /// from consensus. But, we may also be processing transactions from
    /// checkpoints, so we need to track this state separately.
    ///
    /// Entries in this table can be garbage collected whenever we can prove
    /// that we won't receive another handle_consensus_transaction call for
    /// the given digest. This probably means at epoch change.
    consensus_message_processed: DBMap<SequencedConsensusTransactionKey, bool>,

    /// The post-consensus validation decision of every candidate of a
    /// consensus commit, keyed by commit and transaction digest. Written when
    /// the handler first validates the commit and deleted when the commit's
    /// output flushes, so a commit replayed after a restart finds them. The
    /// rows of a commit whose output never flushes, such as one the handler
    /// abandons at the switch to synced checkpoints, stay until the epoch ends.
    pub(crate) post_consensus_decisions:
        DBMap<(CommitIndex, TransactionDigest), SavedPostConsensusDecision>,
    /// The candidates of a consensus commit in consensus order, written in
    /// the same batch as their rows in `post_consensus_decisions`, so its
    /// presence means every candidate of the commit has a decision. A digest
    /// appears once per copy of the transaction validated at the commit.
    pub(crate) post_consensus_decision_candidates: DBMap<CommitIndex, Vec<TransactionDigest>>,

    /// The last commit the consensus handler processed before this node
    /// switched to executing synced checkpoints for the rest of the epoch,
    /// under the key 0. Written when the switch starts, so a restart replays
    /// the commits up to it and processes none after it.
    last_commit_before_synced_checkpoint_execution: DBMap<u64, CommitIndex>,

    /// The commit whose roots include the transaction, for every root of the
    /// epoch with a digest, system transactions included, when the epoch
    /// enables transaction dependencies or accepts claims under the execution
    /// worker limit. Written when the commit's output flushes and never
    /// deleted within the epoch, so
    /// post-consensus validation of a later commit places a transaction
    /// dependency, or the claim holding the lock on an address, at its commit
    /// however far the flush or local execution has got. Held in the
    /// quarantine overlay before the flush.
    pub(crate) root_commits: DBMap<TransactionDigest, CommitIndex>,

    /// Map stores pending transactions that this authority submitted to
    /// consensus
    #[default_options_override_fn = "pending_consensus_transactions_table_default_config"]
    pending_consensus_transactions: DBMap<ConsensusTransactionKey, ConsensusTransaction>,

    /// The following table is used to store a single value (the corresponding
    /// key is a constant). The value represents the index of the latest
    /// consensus message this authority processed, running hash of
    /// transactions, and accumulated stats of consensus output.
    /// This field is written by a single process (consensus handler).
    last_consensus_stats: DBMap<u64, ExecutionIndicesWithStats>,

    /// This table contains current reconfiguration state for validator for
    /// current epoch
    reconfig_state: DBMap<u64, ReconfigState>,

    /// Validators that have sent EndOfPublish message in this epoch
    end_of_publish: DBMap<AuthorityName, ()>,

    /// Checkpoint builder maintains internal list of transactions it included
    /// in checkpoints here
    builder_digest_to_checkpoint: DBMap<TransactionDigest, CheckpointSequenceNumber>,

    /// Maps non-digest TransactionKeys to the corresponding digest after
    /// execution, for use by checkpoint builder.
    transaction_key_to_digest: DBMap<TransactionKey, TransactionDigest>,

    /// Stores pending signatures
    /// The key in this table is checkpoint sequence number and an arbitrary
    /// integer
    pub(crate) pending_checkpoint_signatures:
        DBMap<(CheckpointSequenceNumber, u64), CheckpointSignatureMessage>,

    /// Maps sequence number to checkpoint summary, used by CheckpointBuilder to
    /// build checkpoint within epoch
    builder_checkpoint_summary: DBMap<CheckpointSequenceNumber, BuilderCheckpointSummary>,

    // Maps checkpoint sequence number to an accumulator with accumulated state
    // only for the checkpoint that the key references. Append-only, i.e.,
    // the accumulator is complete wrt the checkpoint
    pub state_hash_by_checkpoint: DBMap<CheckpointSequenceNumber, GlobalStateHash>,

    /// Maps checkpoint sequence number to the running (non-finalized) root
    /// state accumulator up th that checkpoint. This should be equivalent
    /// to the root state hash at end of epoch. Guaranteed to be written to
    /// in checkpoint sequence number order.
    #[rename = "running_root_accumulators"]
    pub running_root_state_hash: DBMap<CheckpointSequenceNumber, GlobalStateHash>,

    /// Record of the capabilities advertised by each authority.
    authority_capabilities_v1: DBMap<AuthorityName, AuthorityCapabilitiesV1>,

    /// Record of the latest load shedding percentage from each authority,
    /// received via OverloadNotificationV1 consensus transactions. Keyed by
    /// AuthorityName, value is the most recently reported percentage
    /// (0-100). Overwrites on each new notification from the same
    /// authority.
    authority_overload_notifications: DBMap<AuthorityName, u8>,

    /// Record of the latest deny rule proposal from each authority, received
    /// via TransactionDenyRuleProposal consensus transactions. A newer
    /// generation overwrites an older one from the same authority.
    deny_rule_proposals: DBMap<AuthorityName, TransactionDenyRuleProposal>,

    /// The mirrored deny-rule state as of the last flushed commit, written
    /// in the flush batch so a restart resumes there and replays the rest.
    /// Present from epoch-store construction whenever the object exists.
    deny_rule_mirror: DBMap<(), DenyRuleSet>,

    /// Contains a single key, which overrides the value of
    /// ProtocolConfig::buffer_stake_for_protocol_upgrade_bps
    override_protocol_upgrade_buffer_stake: DBMap<u64, u64>,

    /// When transaction is executed via checkpoint executor, we store
    /// association here
    pub(crate) executed_transactions_to_checkpoint:
        DBMap<TransactionDigest, CheckpointSequenceNumber>,

    /// Transactions that are being deferred until some future time
    deferred_transactions: DBMap<DeferralKey, Vec<VerifiedSequencedConsensusTransaction>>,

    /// Transactions that are being deferred until some future time.
    /// V2 additionally includes suggested gas price for transactions
    /// deferred due to congestion.
    deferred_transactions_v2: DBMap<DeferralKey, Vec<DeferredTransaction>>,

    // Tables for recording state for RandomnessManager.

    //
    /// Records messages processed from other nodes. Updated when receiving a
    /// new dkg::Message via consensus.
    pub(crate) dkg_processed_messages: DBMap<PartyId, VersionedProcessedMessage>,

    /// Records messages used to generate a DKG confirmation. Updated when
    /// enough DKG messages are received to progress to the next phase.
    pub(crate) dkg_used_messages: DBMap<u64, VersionedUsedProcessedMessages>,

    /// Records confirmations received from other nodes. Updated when receiving
    /// a new dkg::Confirmation via consensus.
    pub(crate) dkg_confirmations: DBMap<PartyId, VersionedDkgConfirmation>,

    /// Legacy DKG output table superseded by `dkg_output_v2`. Kept read-only
    /// for backward compatibility with epoch stores written before the
    /// introduction of `dkg_output_v2`; the current code never writes to it.
    /// Only successful DKG outputs were stored here; terminal-failure verdicts
    /// are stored in `dkg_output_v2`.
    pub(crate) dkg_output: DBMap<u64, dkg_v1::Output<PkG, EncG>>,
    /// Successor of `dkg_output`. Wraps the output in an `Option` so the
    /// terminal-failure verdict is persistable: `Some(out)` = success,
    /// `None` = DKG failed (terminal), table-absent = still pending. `None` is
    /// only written when `allow_dkg_completion_after_timeout` is off; with the
    /// flag on, DKG times out per commit instead and can still complete.
    /// `RandomnessManager::try_new` loads this table first and falls back to
    /// `dkg_output` for backward compatibility with existing epoch stores.
    pub(crate) dkg_output_v2: DBMap<u64, Option<dkg_v1::Output<PkG, EncG>>>,

    /// Holds the value of the next RandomnessRound to be generated.
    pub(crate) randomness_next_round: DBMap<u64, RandomnessRound>,

    /// Holds the value of the highest completed RandomnessRound (as reported to
    /// RandomnessReporter).
    pub(crate) randomness_highest_completed_round: DBMap<u64, RandomnessRound>,

    /// Holds the timestamp of the most recently generated round of randomness.
    pub(crate) randomness_last_round_timestamp: DBMap<u64, CommitTimestampMs>,

    /// Holds the round of the most recent commit that generated randomness.
    /// Written only in an epoch with
    /// `max_deferral_rounds_for_congestion_control_for_randomness`.
    pub(crate) randomness_last_commit_round: DBMap<u64, CommitRound>,

    // Tables for recording per-object debts for congestion control.

    //
    /// Accumulated per-object debts for congestion control.
    congestion_control_object_debts: DBMap<ObjectId, CongestionPerObjectDebt>,

    /// The execution time, past the budget of the commit that scheduled it,
    /// still ahead of a transaction, for its dependents at later commits. A
    /// row stays until the epoch ends, also once its debt has aged to
    /// nothing: `root_commits` holds a row for each of these transactions
    /// for as long.
    congestion_control_transaction_debts: DBMap<TransactionDigest, CongestionTransactionDebt>,

    /// Accumulated per-object debts for randomness congestion control.
    congestion_control_randomness_object_debts: DBMap<ObjectId, CongestionPerObjectDebt>,

    /// Execution-worker debt carried over from the latest commit
    /// (singleton, keyed by `SINGLETON_KEY`); covers all transactions.
    congestion_control_worker_debt: DBMap<u64, CongestionWorkerDebt>,

    /// Per-validator received misbehavior reports state. Keyed by the
    /// reporter's `AuthorityIndex` truncated to `u8` (committees are bounded
    /// at 256 by Starfish). Each entry is the merged-max observation set plus
    /// invalid-report counter, snapshotted from the live aggregator when its
    /// state changes inside a consensus commit. Written atomically with the
    /// rest of `ConsensusCommitOutput::write_to_batch`. Survives restart;
    /// `ReportAggregator::restore_from_tables` loads it during epoch-store
    /// construction.
    pub(crate) received_reports_state:
        DBMap<u8, report_aggregator::DBReceivedReportsStatePerAuthority>,

    /// The scores computed in the commit that completes the EndOfPublish
    /// quorum, by a scorer version that scores there (singleton, keyed by
    /// `SINGLETON_KEY`). Written in that commit's batch; read when the store
    /// opens.
    pub(crate) final_validator_scores: DBMap<u64, Vec<u64>>,
}

fn signed_transactions_table_default_config() -> DBOptions {
    default_db_options()
        .optimize_for_write_throughput()
        .optimize_for_large_values_no_scan(1 << 10)
}

fn owned_object_locked_transactions_table_default_config() -> DBOptions {
    DBOptions {
        options: default_db_options()
            .optimize_for_write_throughput()
            .optimize_for_read(read_size_from_env(ENV_VAR_LOCKS_BLOCK_CACHE_SIZE).unwrap_or(1024))
            .options,
        rw_options: ReadWriteOptions::default(),
    }
}

fn pending_consensus_transactions_table_default_config() -> DBOptions {
    default_db_options()
        .optimize_for_write_throughput()
        .optimize_for_large_values_no_scan(1 << 10)
}

/// The lock table's options plus a prefix extractor over the object id, the
/// leading [`ObjectId::LENGTH`] bytes of the serialized [`ObjectKey`].
fn handler_processed_objects_table_default_config() -> DBOptions {
    owned_object_locked_transactions_table_default_config()
        .with_fixed_prefix_extractor(ObjectId::LENGTH)
}

impl AuthorityEpochTables {
    pub fn open(epoch: EpochId, parent_path: &Path, db_options: Option<Options>) -> Self {
        Self::open_tables_read_write(
            Self::path(epoch, parent_path),
            MetricConf::new("epoch"),
            db_options,
            None,
        )
    }

    pub fn open_readonly(epoch: EpochId, parent_path: &Path) -> AuthorityEpochTablesReadOnly {
        Self::get_read_only_handle(
            Self::path(epoch, parent_path),
            None,
            None,
            MetricConf::new("epoch_readonly"),
        )
    }

    pub fn path(epoch: EpochId, parent_path: &Path) -> PathBuf {
        parent_path.join(format!("{EPOCH_DB_PREFIX}{epoch}"))
    }

    fn load_reconfig_state(&self) -> IotaResult<ReconfigState> {
        let state = self
            .reconfig_state
            .get(&RECONFIG_STATE_INDEX)?
            .unwrap_or_default();
        Ok(state)
    }

    pub fn get_all_pending_consensus_transactions(&self) -> IotaResult<Vec<ConsensusTransaction>> {
        Ok(self
            .pending_consensus_transactions
            .safe_iter()
            .map(|item| item.map(|(_k, v)| v))
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn get_transaction_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> IotaResult<Option<CheckpointSequenceNumber>> {
        Ok(self.executed_transactions_to_checkpoint.get(digest)?)
    }

    /// WARNING: This method is very subtle and can corrupt the database if used
    /// incorrectly. It should only be used in one-off cases or tests after
    /// fully understanding the risk.
    pub fn remove_executed_tx_subtle(&self, digest: &TransactionDigest) -> IotaResult {
        self.executed_transactions_to_checkpoint.remove(digest)?;
        Ok(())
    }

    pub fn get_last_consensus_index(&self) -> IotaResult<Option<ExecutionIndices>> {
        Ok(self
            .last_consensus_stats
            .get(&LAST_CONSENSUS_STATS_ADDR)?
            .map(|s| s.index))
    }

    pub fn get_last_consensus_stats(&self) -> IotaResult<Option<ExecutionIndicesWithStats>> {
        Ok(self.last_consensus_stats.get(&LAST_CONSENSUS_STATS_ADDR)?)
    }

    pub fn get_locked_transaction(
        &self,
        obj_ref: &ObjectReference,
    ) -> IotaResult<Option<LockDetails>> {
        Ok(self
            .owned_object_locked_transactions
            .get(obj_ref)?
            .map(|l| l.migrate().into_inner()))
    }

    pub fn multi_get_locked_transactions(
        &self,
        owned_input_objects: &[ObjectReference],
    ) -> IotaResult<Vec<Option<LockDetails>>> {
        Ok(self
            .owned_object_locked_transactions
            .multi_get(owned_input_objects)?
            .into_iter()
            .map(|l| l.map(|l| l.migrate().into_inner()))
            .collect())
    }

    pub fn write_transaction_locks(
        &self,
        transaction: VerifiedSignedTransaction,
        locks_to_write: impl Iterator<Item = (ObjectReference, LockDetails)>,
    ) -> IotaResult {
        let mut batch = self.owned_object_locked_transactions.batch();
        batch.insert_batch(
            &self.owned_object_locked_transactions,
            locks_to_write.map(|(obj_ref, lock)| (obj_ref, LockDetailsWrapper::from(lock))),
        )?;
        batch.insert_batch(
            &self.signed_transactions,
            std::iter::once((*transaction.digest(), transaction.serializable_ref())),
        )?;
        batch.write()?;
        Ok(())
    }

    fn get_all_deferred_transactions(
        &self,
    ) -> IotaResult<BTreeMap<DeferralKey, Vec<VerifiedSequencedConsensusTransaction>>> {
        Ok(self
            .deferred_transactions
            .safe_iter()
            .collect::<Result<_, _>>()?)
    }

    fn get_all_deferred_transactions_v2(
        &self,
    ) -> IotaResult<BTreeMap<DeferralKey, Vec<DeferredTransaction>>> {
        Ok(self
            .deferred_transactions_v2
            .safe_iter()
            .collect::<Result<_, _>>()?)
    }
}

pub(crate) const MUTEX_TABLE_SIZE: usize = 1024;

impl AuthorityPerEpochStore {
    #[instrument(name = "AuthorityPerEpochStore::new", level = "error", skip_all, fields(epoch = committee.epoch
    ))]
    pub fn new(
        name: AuthorityName,
        committee: Arc<Committee>,
        parent_path: &Path,
        db_options: Option<Options>,
        metrics: Arc<EpochMetrics>,
        epoch_start_configuration: EpochStartConfiguration,
        backing_package_store: Arc<dyn BackingPackageStore + Send + Sync>,
        cache_metrics: Arc<ResolverMetrics>,
        signature_verifier_metrics: Arc<SignatureVerifierMetrics>,
        expensive_safety_check_config: &ExpensiveSafetyCheckConfig,
        chain: (ChainIdentifier, Chain),
        highest_executed_checkpoint: CheckpointSequenceNumber,
    ) -> IotaResult<Arc<Self>> {
        let current_time = Instant::now();
        let epoch_id = committee.epoch;
        metrics.current_epoch.set(epoch_id as i64);
        metrics
            .current_voting_right
            .set(committee.weight(&name) as i64);

        let tables = AuthorityEpochTables::open(epoch_id, parent_path, db_options.clone());
        let end_of_publish =
            StakeAggregator::from_iter(committee.clone(), tables.end_of_publish.safe_iter())?;
        let reconfig_state = tables
            .load_reconfig_state()
            .expect("Load reconfig state at initialization cannot fail");

        // Populate the in-memory cache of signed effects digests from disk. The set is
        // bounded by uncommitted (not-yet-checkpoint-finalized) transactions in the
        // current epoch.
        let signed_effects_digests_cache = DashMap::new();
        for item in tables.signed_effects_digests.safe_iter() {
            let (tx_digest, effects_digest) = item?;
            signed_effects_digests_cache.insert(tx_digest, effects_digest);
        }

        let epoch_alive_token = CancellationToken::new();
        // NOTE: `pending_consensus_certificates` will be built after `protocol_config`
        // is available below.
        let pending_consensus_transactions = tables.get_all_pending_consensus_transactions()?;
        assert_eq!(
            epoch_start_configuration.epoch_start_state().epoch(),
            epoch_id
        );

        let epoch_start_configuration = Arc::new(epoch_start_configuration);
        info!("epoch flags: {:?}", epoch_start_configuration.flags());
        let protocol_version = epoch_start_configuration
            .epoch_start_state()
            .protocol_version();

        let chain_from_id = chain.0.chain();
        if chain_from_id == Chain::Mainnet || chain_from_id == Chain::Testnet {
            assert_eq!(
                chain_from_id, chain.1,
                "cannot override chain on production networks!"
            );
        }
        info!(
            "initializing epoch store from chain id {chain_from_id:?} to chain id {:?}",
            chain.1
        );

        let protocol_config = ProtocolConfig::get_for_version(protocol_version, chain.1);

        let pending_consensus_certificates: HashSet<_> = if protocol_config.enable_pcool_flow() {
            HashSet::new() // no certificates in P-COOL mode
        } else {
            pending_consensus_transactions
                .iter()
                .filter_map(|transaction| {
                    if let ConsensusTransactionKind::CertifiedTransaction(certificate) =
                        &transaction.kind
                    {
                        Some(*certificate.digest())
                    } else {
                        None
                    }
                })
                .collect()
        };

        let execution_component = ExecutionComponents::new(
            &protocol_config,
            backing_package_store,
            cache_metrics,
            expensive_safety_check_config,
        );

        // Get all active validators and filter out committee members to get
        // non-committee validators
        let non_committee_validators: BTreeSet<AuthorityName> = epoch_start_configuration
            .epoch_start_state()
            .get_active_validators()
            .into_iter()
            .filter_map(|pubkey| AuthorityName::from_bytes(pubkey.as_bytes()).ok())
            .filter(|authority_name| !committee.authority_exists(authority_name))
            .collect();

        let signature_verifier = SignatureVerifier::new(
            committee.clone(),
            non_committee_validators,
            signature_verifier_metrics,
            VerifyParams::from_protocol_config(&protocol_config),
        );

        let consensus_output_cache = ConsensusOutputCache::new(&tables, &protocol_config);
        let resume_point = protocol_config.enable_pcool_flow().then(|| {
            tables
                .get_last_consensus_index()
                .expect("AuthorityEpochTables should hold a readable consensus resume point")
                .unwrap_or_default()
                .sub_dag_index
        });
        let handler_object_state = resume_point
            .map(|resume_point| -> IotaResult<_> {
                let attestation_totals = tables
                    .attestation_totals_by_commit
                    .safe_iter()
                    .collect::<Result<BTreeMap<_, _>, _>>()?;
                let state =
                    HandlerObjectState::new(resume_point, attestation_totals, metrics.clone());
                // Seeds the sum, so a restart does not forget who is cut off.
                if let Some(max_refuted_units_squared) =
                    protocol_config.attestation_max_refuted_units_squared_as_option()
                {
                    state.attestors_cut_off_as_of(
                        horizon(&protocol_config, resume_point),
                        max_refuted_units_squared,
                    );
                }
                Ok(state)
            })
            .transpose()?;
        let pcool_bookkeeping_enabled =
            committee.authority_exists(&name) && protocol_config.enable_pcool_flow();

        // Seed the quarantine's in-memory overload-notification cache from the
        // persisted table. This is the only point we iterate the table; all
        // subsequent reads are served from memory.
        let cached_overload_notifications: HashMap<AuthorityName, u8> = tables
            .authority_overload_notifications
            .safe_iter()
            .collect::<Result<HashMap<AuthorityName, u8>, _>>()
            .expect("AuthorityEpochTables should contain valid overload notifications");

        // Seed the quarantine's deny-rule-proposal cache from the persisted
        // table and derive the active rule set. A mid-epoch restart resumes
        // with the rules from all flushed commits; proposals from unflushed
        // commits are re-recorded by consensus replay.
        let cached_deny_rule_proposals: BTreeMap<AuthorityName, TransactionDenyRuleProposal> =
            tables
                .deny_rule_proposals
                .safe_iter()
                .collect::<Result<BTreeMap<_, _>, _>>()
                .expect("AuthorityEpochTables should contain valid deny rule proposals");
        let deny_rule_mirror = Self::initial_deny_rule_mirror(&tables, &epoch_start_configuration)?;
        let active_transaction_deny_rules = ArcSwap::from_pointee(union_deny_rule_sets(
            Self::compute_active_transaction_deny_rules(&cached_deny_rule_proposals, &committee),
            &deny_rule_mirror,
        ));
        let mirrored_transaction_deny_rules = ArcSwap::from_pointee(deny_rule_mirror);

        let committee_size = committee.num_members();
        let report_version = MisbehaviorReportVersion::from_protocol(&protocol_config);
        let misbehavior_monitor = MisbehaviorMonitor::new(name, report_version, committee_size);
        let report_aggregator = ReportAggregator::new(report_version, committee_size);
        report_aggregator
            .restore_from_tables(&tables)
            .expect("AuthorityEpochTables should contain valid ReportAggregator state");
        let voting_power = committee.members().map(|(_, v)| *v).collect::<Vec<u64>>();
        let scoreboard = Scoreboard::new(voting_power, &protocol_config);
        // Prime the published score vector from any restored aggregator state.
        // Without this, a freshly constructed Scoreboard starts at [MAX_SCORE;
        // committee_size], so the next no-report commit (which both restored
        // and never-restarted validators skip) would publish different vectors
        // across the network. `update_scores` is a no-op when the aggregator
        // is empty (no `received_metrics` rows restored), so this is also
        // correct for the fresh-epoch path.
        if protocol_config.calculate_validator_scores() {
            scoreboard.update_scores(&report_aggregator);
            if let Some(scores) = tables
                .final_validator_scores
                .get(&SINGLETON_KEY)
                .expect("AuthorityEpochTables should be readable")
            {
                scoreboard.restore_final_scores(scores);
            }
        }

        let s = Arc::new(Self {
            name,
            committee,
            protocol_config,
            tables: ArcSwapOption::new(Some(Arc::new(tables))),
            consensus_output_cache,
            handler_object_state,
            pcool_bookkeeping_enabled,
            #[cfg(test)]
            fail_next_watcher_completion: Default::default(),
            consensus_quarantine: RwLock::new(ConsensusOutputQuarantine::new(
                highest_executed_checkpoint,
                cached_overload_notifications,
                cached_deny_rule_proposals,
                metrics.clone(),
            )),
            parent_path: parent_path.to_path_buf(),
            db_options,
            reconfig_state_mem: RwLock::new(reconfig_state),
            epoch_alive_token,
            user_certs_closed_notify: NotifyOnce::new(),
            epoch_alive: tokio::sync::RwLock::new(true),
            consensus_notify_read: NotifyRead::new(),
            executed_transactions_to_checkpoint_notify_read: NotifyRead::new(),
            signature_verifier,
            checkpoint_state_notify_read: NotifyRead::new(),
            running_root_notify_read: NotifyRead::new(),
            executed_digests_notify_read: NotifyRead::new(),
            signed_effects_digests_cache,
            dropped_tx_status_cache: super::dropped_tx_status_cache::DroppedTxStatusCache::new(),
            cut_off_attestors: Default::default(),
            active_transaction_deny_rules,
            mirrored_transaction_deny_rules,
            soft_locks: OnceCell::new(),
            effects_store: OnceCell::new(),
            end_of_publish: Mutex::new(end_of_publish),
            pending_consensus_certificates: RwLock::new(pending_consensus_certificates),
            mutex_table: MutexTable::new(MUTEX_TABLE_SIZE),
            signing_mutex_table: MutexTable::new(MUTEX_TABLE_SIZE),
            version_assignment_mutex_table: MutexTable::new(MUTEX_TABLE_SIZE),
            epoch_open_time: current_time,
            epoch_close_time: Default::default(),
            metrics,
            epoch_start_configuration,
            execution_component,
            chain,
            randomness_manager: OnceCell::new(),
            randomness_reporter: OnceCell::new(),
            synced_checkpoint_execution: watch::channel(false).0,
            consensus_commit_guard: tokio::sync::Mutex::new(()),
            last_handled_commit: std::sync::atomic::AtomicU64::new(
                resume_point.unwrap_or_default(),
            ),
            misbehavior_monitor,
            report_aggregator,
            scoreboard,
        });

        s.update_buffer_stake_metric();
        Ok(s)
    }

    pub fn tables(&self) -> IotaResult<Arc<AuthorityEpochTables>> {
        match self.tables.load_full() {
            Some(tables) => Ok(tables),
            None => Err(IotaError::EpochEnded(self.epoch())),
        }
    }

    // Ideally the epoch tables handle should have the same lifetime as the outer
    // AuthorityPerEpochStore, and this function should be unnecessary. But
    // unfortunately, Arc<AuthorityPerEpochStore> outlives the
    // epoch significantly right now, so we need to manually release the tables to
    // release its memory usage.
    pub fn release_db_handles(&self) {
        let epoch = self.epoch();
        // Swap out the tables Arc so no new references can be obtained via tables().
        if let Some(tables) = self.tables.swap(None) {
            // strong_count() == 1 means we hold the only reference and the
            // RocksDB handles will be freed when this Arc is dropped below.
            // A higher count means some code path still holds a reference,
            // which delays freeing the underlying RocksDB memory.
            let strong_count = Arc::strong_count(&tables);
            if strong_count > 1 {
                warn!(
                    epoch,
                    strong_count,
                    "Epoch tables Arc has lingering references after release_db_handles(). \
                     RocksDB memory for epoch {} will not be freed until all {} references \
                     are dropped.",
                    epoch,
                    strong_count
                );
            } else {
                debug!(epoch, "Epoch tables released cleanly for epoch {}", epoch);
            }
            // tables Arc is dropped here, freeing the RocksDB handles if
            // strong_count == 1
        }
    }

    pub fn randomness_reporter(&self) -> Option<RandomnessReporter> {
        self.randomness_reporter.get().cloned()
    }

    /// Whether this node executes downloaded checkpoints for the rest of the
    /// epoch instead of building them from consensus. Once set, the
    /// consensus handler processes no further commits of the epoch and the
    /// checkpoint builder stops.
    pub fn is_executing_synced_checkpoints(&self) -> bool {
        *self.synced_checkpoint_execution.borrow()
    }

    /// Marks that this node executes downloaded checkpoints for the rest of
    /// the epoch. Returns once the consensus handler is between commits, so no
    /// commit is processed against state that executing those checkpoints
    /// writes, and once the last commit the handler processed is saved, so
    /// a restart processes no later commit. Returns at once if this was
    /// already done.
    pub async fn start_executing_synced_checkpoints(&self) {
        if self.synced_checkpoint_execution.send_replace(true) {
            return;
        }
        let _commit_guard = self.consensus_commit_guard.lock().await;
        // The tables are gone only once the epoch has ended, when nothing
        // replays this epoch's commits any more.
        if let Ok(tables) = self.tables() {
            let last_handled_commit = self
                .last_handled_commit
                .load(std::sync::atomic::Ordering::SeqCst);
            if tables
                .last_commit_before_synced_checkpoint_execution
                .get(&0)
                .expect("db error")
                .is_none()
            {
                tables
                    .last_commit_before_synced_checkpoint_execution
                    .insert(&0, &last_handled_commit)
                    .expect("db error");
            }
        }
    }

    /// The last commit the consensus handler processed before this node
    /// switched to executing synced checkpoints in this epoch, if it did.
    /// Saved by [`Self::start_executing_synced_checkpoints`].
    pub fn last_commit_before_synced_checkpoint_execution(
        &self,
    ) -> IotaResult<Option<CommitIndex>> {
        Ok(self
            .tables()?
            .last_commit_before_synced_checkpoint_execution
            .get(&0)?)
    }

    /// Records that the consensus handler finished processing commit
    /// `index`. Call with the commit guard held.
    pub(crate) fn record_handled_commit(&self, index: CommitIndex) {
        self.last_handled_commit
            .fetch_max(index, std::sync::atomic::Ordering::SeqCst);
    }

    /// Marks this node as executing synced checkpoints for the rest of the
    /// epoch again after a restart, from the consensus handler once it reaches
    /// a commit after the one [`Self::last_commit_before_synced_checkpoint_execution`]
    /// returns. The caller holds the commit guard, so no commit is in progress.
    pub(crate) fn resume_executing_synced_checkpoints(&self) {
        self.synced_checkpoint_execution.send_replace(true);
    }

    /// Completes once `start_executing_synced_checkpoints` has been called.
    pub async fn wait_for_synced_checkpoint_execution(&self) {
        let mut started = self.synced_checkpoint_execution.subscribe();
        // The sender lives as long as `self`, so this cannot fail.
        let _ = started.wait_for(|started| *started).await;
    }

    /// Held by the consensus handler while it processes one commit.
    pub(crate) async fn lock_consensus_commit(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.consensus_commit_guard.lock().await
    }

    pub async fn set_randomness_manager(
        &self,
        mut randomness_manager: RandomnessManager,
    ) -> IotaResult<()> {
        let reporter = randomness_manager.reporter();
        let result = randomness_manager.start_dkg().await;
        if self
            .randomness_manager
            .set(tokio::sync::Mutex::new(randomness_manager))
            .is_err()
        {
            debug_fatal!(
                "BUG: `set_randomness_manager` called more than once; this should never happen"
            );
        }
        if self.randomness_reporter.set(reporter).is_err() {
            debug_fatal!(
                "BUG: `set_randomness_manager` called more than once; this should never happen"
            );
        }
        result
    }

    pub fn get_parent_path(&self) -> PathBuf {
        self.parent_path.clone()
    }

    /// Returns `&Arc<EpochStartConfiguration>`
    /// User can treat this `Arc` as `&EpochStartConfiguration`, or clone the
    /// Arc to pass as owned object
    pub fn epoch_start_config(&self) -> &Arc<EpochStartConfiguration> {
        &self.epoch_start_configuration
    }

    pub fn epoch_start_state(&self) -> &EpochStartSystemState {
        self.epoch_start_configuration.epoch_start_state()
    }

    /// Feeds `report` into this epoch's report aggregator as if `reporter`
    /// had sent it through consensus, then recomputes the scores of scorer
    /// versions 1 and 2. Scorer version 3 scores only in the commit that
    /// completes the EndOfPublish quorum, so this call leaves its scores
    /// unchanged. The aggregator row is not persisted, so the report does not
    /// survive a restart of the node.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn process_misbehavior_report_for_testing(
        &self,
        reporter: crate::consensus_types::AuthorityIndex,
        report: &iota_types::messages_consensus::VersionedMisbehaviorReport,
    ) {
        self.report_aggregator
            .validate_report(report)
            .expect("report must match the epoch's scorer version and committee size");
        self.report_aggregator.process_report(reporter, report);
        self.scoreboard.update_scores(&self.report_aggregator);
    }

    /// The latest published scores, one entry per consensus authority index.
    /// Under scorer version 3 they stay at `MAX_SCORE` until the commit that
    /// completes the EndOfPublish quorum.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn current_scores_for_testing(&self) -> Vec<u64> {
        self.scoreboard.current_scores()
    }

    pub fn get_chain_identifier(&self) -> ChainIdentifier {
        self.chain.0
    }

    pub fn get_chain(&self) -> Chain {
        self.chain.1
    }

    pub fn new_at_next_epoch(
        &self,
        name: AuthorityName,
        new_committee: Committee,
        epoch_start_configuration: EpochStartConfiguration,
        backing_package_store: Arc<dyn BackingPackageStore + Send + Sync>,
        expensive_safety_check_config: &ExpensiveSafetyCheckConfig,
        previous_epoch_last_checkpoint: CheckpointSequenceNumber,
    ) -> IotaResult<Arc<Self>> {
        assert_eq!(self.epoch() + 1, new_committee.epoch);
        self.record_reconfig_halt_duration_metric();
        self.record_epoch_total_duration_metric();
        let next_epoch_store = Self::new(
            name,
            Arc::new(new_committee),
            &self.parent_path,
            self.db_options.clone(),
            self.metrics.clone(),
            epoch_start_configuration,
            backing_package_store,
            self.execution_component.metrics(),
            self.signature_verifier.metrics.clone(),
            expensive_safety_check_config,
            self.chain,
            previous_epoch_last_checkpoint,
        )?;
        // The execution cache outlives the epoch, so the next store reads
        // effects through the same handle.
        if let Some(effects_store) = self.effects_store.get() {
            next_epoch_store.set_effects_store(effects_store.clone());
        }
        Ok(next_epoch_store)
    }

    pub fn new_at_next_epoch_for_testing(
        &self,
        backing_package_store: Arc<dyn BackingPackageStore + Send + Sync>,
        expensive_safety_check_config: &ExpensiveSafetyCheckConfig,
        previous_epoch_last_checkpoint: CheckpointSequenceNumber,
    ) -> Arc<Self> {
        let next_epoch = self.epoch() + 1;
        let next_committee = Committee::new(
            next_epoch,
            self.committee.voting_rights.iter().cloned().collect(),
        );
        self.new_at_next_epoch(
            self.name,
            next_committee,
            self.epoch_start_configuration
                .new_at_next_epoch_for_testing(),
            backing_package_store,
            expensive_safety_check_config,
            previous_epoch_last_checkpoint,
        )
        .expect("failed to create new authority per epoch store")
    }

    pub fn committee(&self) -> &Arc<Committee> {
        &self.committee
    }

    /// Returns the hostname of the validator at `authority_index` in this
    /// epoch's committee, or `None` when the committee has no such member.
    pub(crate) fn hostname_by_authority_index(&self, authority_index: u32) -> Option<&str> {
        // `committee_validators()` is not in authority index order, so the
        // validator is found by its name.
        let name = self.committee.authority_by_index(authority_index)?;

        self.epoch_start_state()
            .committee_validators()
            .iter()
            .find(|validator| validator.authority_name() == *name)
            .map(|validator| validator.hostname.as_str())
    }

    /// Returns the scores in committee member index order, which is how
    /// `validator_set::advance_epoch()` reads the scores vector of the
    /// change-epoch transaction: the entry at position `p` is the score of
    /// the validator whose committee member index is `p`.
    /// `scores_by_authority_index` is as `Scoreboard::current_scores()`
    /// returns it; the committee member indices come from this epoch's
    /// [`EpochStartSystemState::authority_indices_to_committee_member_indices()`].
    ///
    /// # Panics
    ///
    /// If `scores_by_authority_index` has more or fewer entries than the
    /// committee has members.
    pub fn scores_for_advance_epoch(&self, scores_by_authority_index: &[u64]) -> Vec<u64> {
        let committee_member_indices_by_authority_index = self
            .epoch_start_state()
            .authority_indices_to_committee_member_indices(&self.committee);

        scores_by_committee_member_index(
            scores_by_authority_index,
            &committee_member_indices_by_authority_index,
        )
    }

    pub fn protocol_config(&self) -> &ProtocolConfig {
        &self.protocol_config
    }

    pub fn epoch(&self) -> EpochId {
        self.committee.epoch
    }

    pub fn tx_validity_check_context(&self) -> TxValidityCheckContext<'_> {
        TxValidityCheckContext {
            config: &self.protocol_config,
            epoch: self.epoch(),
        }
    }

    pub fn get_state_hash_for_checkpoint(
        &self,
        checkpoint: &CheckpointSequenceNumber,
    ) -> IotaResult<Option<GlobalStateHash>> {
        Ok(self
            .tables()?
            .state_hash_by_checkpoint
            .get(checkpoint)
            .expect("db error"))
    }

    pub fn insert_state_hash_for_checkpoint(
        &self,
        checkpoint: &CheckpointSequenceNumber,
        state_hash: &GlobalStateHash,
    ) -> IotaResult {
        self.tables()?
            .state_hash_by_checkpoint
            .insert(checkpoint, state_hash)
            .expect("db error");
        Ok(())
    }

    pub fn get_running_root_state_hash(
        &self,
        checkpoint: CheckpointSequenceNumber,
    ) -> IotaResult<Option<GlobalStateHash>> {
        Ok(self
            .tables()?
            .running_root_state_hash
            .get(&checkpoint)
            .expect("db error"))
    }

    pub fn get_highest_running_root_state_hash(
        &self,
    ) -> IotaResult<Option<(CheckpointSequenceNumber, GlobalStateHash)>> {
        Ok(self
            .tables()?
            .running_root_state_hash
            .safe_range_iter_reversed(..)
            .next()
            .transpose()?)
    }

    pub fn insert_running_root_state_hash(
        &self,
        checkpoint: &CheckpointSequenceNumber,
        hash: &GlobalStateHash,
    ) -> IotaResult {
        self.tables()?
            .running_root_state_hash
            .insert(checkpoint, hash)?;
        self.running_root_notify_read.notify(checkpoint, hash);

        Ok(())
    }

    pub fn reference_gas_price(&self) -> u64 {
        // Determine what to use as reference gas price based on protocol config.
        if self.protocol_config().protocol_defined_base_fee() {
            self.protocol_config().base_gas_price()
        } else {
            self.epoch_start_state().reference_gas_price()
        }
    }

    pub fn protocol_version(&self) -> ProtocolVersion {
        self.epoch_start_state().protocol_version()
    }

    pub fn active_validators(&self) -> Vec<AggregateAuthorityPublicKey> {
        self.epoch_start_state().get_active_validators()
    }

    pub fn module_cache(&self) -> &Arc<ExecutionModuleCache> {
        &self.execution_component.module_cache
    }

    pub fn executor(&self) -> &Arc<dyn Executor + Send + Sync> {
        &self.execution_component.executor
    }

    pub fn acquire_tx_guard(
        &self,
        transaction: &VerifiedExecutableTransaction,
    ) -> IotaResult<TxGuard> {
        let digest = transaction.digest();
        Ok(TxGuard(self.acquire_tx_lock(digest)))
    }

    /// Acquire the lock for a tx without writing to the WAL.
    pub fn acquire_tx_lock(&self, digest: &TransactionDigest) -> TxLockGuard {
        TxLockGuard(self.mutex_table.acquire_lock(*digest))
    }

    /// Acquire the lock for signing a tx, held from the check for an earlier
    /// signature until the signed tx is written.
    pub(crate) fn acquire_signing_lock(&self, digest: &TransactionDigest) -> MutexGuard {
        self.signing_mutex_table.acquire_lock(*digest)
    }

    pub fn store_reconfig_state(&self, new_state: &ReconfigState) -> IotaResult {
        self.tables()?
            .reconfig_state
            .insert(&RECONFIG_STATE_INDEX, new_state)?;
        Ok(())
    }

    pub fn insert_signed_transaction(&self, transaction: VerifiedSignedTransaction) -> IotaResult {
        Ok(self
            .tables()?
            .signed_transactions
            .insert(transaction.digest(), transaction.serializable_ref())?)
    }

    #[cfg(test)]
    pub fn delete_signed_transaction_for_test(&self, transaction: &TransactionDigest) {
        self.tables()
            .expect("test should not cross epoch boundary")
            .signed_transactions
            .remove(transaction)
            .unwrap();
    }

    #[cfg(test)]
    pub fn delete_object_locks_for_test(&self, objects: &[ObjectReference]) {
        for object in objects {
            self.tables()
                .expect("test should not cross epoch boundary")
                .owned_object_locked_transactions
                .remove(object)
                .unwrap();
        }
    }

    pub fn get_signed_transaction(
        &self,
        tx_digest: &TransactionDigest,
    ) -> IotaResult<Option<VerifiedSignedTransaction>> {
        Ok(self
            .tables()?
            .signed_transactions
            .get(tx_digest)?
            .map(|t| t.into()))
    }

    #[instrument(level = "trace", skip_all)]
    pub fn insert_tx_cert_sig(
        &self,
        tx_digest: &TransactionDigest,
        cert_sig: &AuthorityStrongQuorumSignInfo,
    ) -> IotaResult {
        let tables = self.tables()?;
        Ok(tables
            .transaction_cert_signatures
            .insert(tx_digest, cert_sig)?)
    }

    /// Record that a transaction has been executed in the current epoch.
    /// Used by checkpoint builder to cull dependencies from previous epochs.
    #[instrument(level = "trace", skip_all)]
    pub fn insert_executed_in_epoch(&self, tx_digest: &TransactionDigest) {
        self.consensus_output_cache
            .insert_executed_in_epoch(*tx_digest);
    }

    /// Record a mapping from a transaction key (such as
    /// TransactionKey::RandomnessRound) to its digest.
    pub(crate) fn insert_tx_key(
        &self,
        tx_key: TransactionKey,
        tx_digest: TransactionDigest,
    ) -> IotaResult {
        let _metrics_scope = iota_metrics::monitored_scope("AuthorityPerEpochStore::insert_tx_key");

        if matches!(tx_key, TransactionKey::Digest(_)) {
            debug_fatal!("useless to insert a digest key");
            return Ok(());
        }

        let tables = self.tables()?;
        tables
            .transaction_key_to_digest
            .insert(&tx_key, &tx_digest)?;
        self.executed_digests_notify_read
            .notify(&tx_key, &tx_digest);
        Ok(())
    }

    pub fn tx_key_to_digest(&self, key: &TransactionKey) -> IotaResult<Option<TransactionDigest>> {
        let tables = self.tables()?;
        if let TransactionKey::Digest(digest) = key {
            Ok(Some(*digest))
        } else {
            Ok(tables.transaction_key_to_digest.get(key).expect("db error"))
        }
    }

    /// Whether this node keeps the handler object state: the
    /// `enable_pcool_flow` flag is on and this node is in the epoch's
    /// committee. Every write to the handler object state, the execution
    /// watcher and the commit assignment check this rather than the flag alone.
    /// A node outside the committee runs no consensus handler, so no
    /// transaction it executes would have its commit assigned.
    pub fn pcool_bookkeeping_enabled(&self) -> bool {
        self.pcool_bookkeeping_enabled
    }

    /// Makes the execution watcher's next commit completion fail with a
    /// storage error instead of marking the commit fully executed.
    #[cfg(test)]
    pub fn fail_next_watcher_completion_for_testing(&self) {
        self.fail_next_watcher_completion
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The error [`Self::fail_next_watcher_completion_for_testing`] asked
    /// for, once.
    #[cfg(test)]
    pub(crate) fn injected_watcher_completion_error(&self) -> IotaResult {
        if self
            .fail_next_watcher_completion
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(IotaError::Storage(
                "injected failure of the execution watcher's commit completion".to_string(),
            ));
        }
        Ok(())
    }

    /// Assigns commit `index` to its roots and hands the commit to the
    /// execution watcher; see
    /// [`HandlerObjectState::assign_commit_to_transactions`]. Call it once per
    /// commit while the handler processes it, before any of its transactions
    /// can be scheduled: [`Self::record_executed_transaction`] records rows
    /// only for a transaction whose commit is assigned.
    pub fn assign_commit_to_transactions(&self, index: CommitIndex, roots: Vec<TransactionKey>) {
        let Some(handler_object_state) = &self.handler_object_state else {
            return;
        };
        handler_object_state.assign_commit_to_transactions(index, roots);
    }

    /// See [`HandlerObjectState::assign_to_a_new_commit_for_testing`]. Does
    /// nothing on a node that keeps no handler object state.
    pub fn assign_to_a_new_commit_for_testing(&self, keys: &[TransactionKey]) {
        if let Some(handler_object_state) = &self.handler_object_state {
            handler_object_state.assign_to_a_new_commit_for_testing(keys);
        }
    }

    /// The execution watcher's end of the assigned-commit channel; `None` once
    /// a watcher has taken it, or without the P-COOL flow. See
    /// [`HandlerObjectState::take_assigned_commits_receiver`].
    pub fn take_assigned_commits_receiver(&self) -> Option<UnboundedReceiver<AssignedCommit>> {
        let Some(handler_object_state) = &self.handler_object_state else {
            return None;
        };
        handler_object_state.take_assigned_commits_receiver()
    }

    /// Receiver of the highest fully executed commit, or `None` without the
    /// P-COOL flow; see
    /// [`HandlerObjectState::subscribe_highest_fully_executed_commit`].
    pub fn subscribe_highest_fully_executed_commit(&self) -> Option<watch::Receiver<CommitIndex>> {
        let Some(handler_object_state) = &self.handler_object_state else {
            return None;
        };
        Some(handler_object_state.subscribe_highest_fully_executed_commit())
    }

    /// Records that the execution watcher stopped on `error`; see
    /// [`HandlerObjectState::record_execution_watcher_error`].
    pub(crate) fn record_execution_watcher_error(&self, error: &IotaError) {
        let Some(handler_object_state) = &self.handler_object_state else {
            return;
        };
        handler_object_state.record_execution_watcher_error(error)
    }

    /// Waits until commit `index` and everything below it is fully executed;
    /// see [`HandlerObjectState::wait_for_fully_executed_commit`], including
    /// when it panics.
    pub async fn wait_for_fully_executed_commit(&self, index: CommitIndex) {
        let Some(handler_object_state) = &self.handler_object_state else {
            return;
        };
        handler_object_state
            .wait_for_fully_executed_commit(index)
            .await
    }

    /// The highest commit whose post-consensus validation decisions are saved,
    /// if any. A commit's decisions are deleted in the batch that moves the
    /// consensus resume point past it, so this is the last commit the handler
    /// validated, or `None` when it validated none above the resume point.
    pub(crate) fn last_validated_commit(&self) -> IotaResult<Option<CommitIndex>> {
        Ok(self
            .tables()?
            .post_consensus_decision_candidates
            .safe_range_iter_reversed(..)
            .next()
            .transpose()?
            .map(|(index, _)| index))
    }

    /// The saved post-consensus validation decision for `digest` at commit
    /// `index`, if the handler validated that commit and its output has not
    /// flushed yet.
    pub(crate) fn post_consensus_decision(
        &self,
        index: CommitIndex,
        digest: TransactionDigest,
    ) -> IotaResult<Option<SavedPostConsensusDecision>> {
        Ok(self
            .tables()?
            .post_consensus_decisions
            .get(&(index, digest))?)
    }

    /// Whether a post-consensus validation decision for `digest` at commit
    /// `index` is saved; see [`Self::post_consensus_decision`]. For cluster
    /// tests.
    #[cfg(msim)]
    pub fn has_post_consensus_decision_for_testing(
        &self,
        index: CommitIndex,
        digest: TransactionDigest,
    ) -> IotaResult<bool> {
        Ok(self.post_consensus_decision(index, digest)?.is_some())
    }

    /// Saves the decisions of every candidate of commit `index`, in consensus
    /// order, together with the commit's candidate list, in one batch. A
    /// digest with several copies validated appears once per copy, each entry
    /// with the digest's decision.
    pub(crate) fn persist_post_consensus_decisions(
        &self,
        index: CommitIndex,
        decisions: &[(TransactionDigest, SavedPostConsensusDecision)],
    ) -> IotaResult {
        let tables = self.tables()?;
        let mut batch = tables.post_consensus_decisions.batch();
        batch.insert_batch(
            &tables.post_consensus_decisions,
            decisions
                .iter()
                .map(|(digest, decision)| ((index, *digest), decision)),
        )?;
        batch.insert_batch(
            &tables.post_consensus_decision_candidates,
            [(
                index,
                decisions
                    .iter()
                    .map(|(digest, _)| *digest)
                    .collect::<Vec<_>>(),
            )],
        )?;
        batch.write()?;
        Ok(())
    }

    /// Records the rows of one executed transaction in the handler object
    /// state; see
    /// [`HandlerObjectState::record_executed_transaction`]. The caller skips
    /// genesis transactions, the epoch-0 migration transactions among them,
    /// and the change-epoch transaction, which run outside any commit.
    ///
    /// Every other execution belongs to a commit the handler has assigned,
    /// unless this node executes synced checkpoints for the rest of the
    /// epoch; then the handler processes no further commit and nothing is
    /// recorded.
    ///
    /// # Panics
    ///
    /// On any other execution the handler has not assigned. Its outputs would
    /// become readable without rows, and validation would then read state the
    /// rows do not describe. The panic comes before the outputs are written,
    /// so after a restart the handler replays the commit and assigns it before
    /// the transaction executes again.
    pub fn record_executed_transaction(&self, key: &TransactionKey, effects: &TransactionEffects) {
        let Some(handler_object_state) = &self.handler_object_state else {
            return;
        };
        if handler_object_state.record_executed_transaction(key, effects)
            || self.is_executing_synced_checkpoints()
        {
            return;
        }
        fatal!("transaction {key:?} executed without its commit assigned by the consensus handler");
    }

    /// Marks commit `index` fully executed, or does nothing once the quarantine
    /// flush has completed the commit; see
    /// [`HandlerObjectState::record_commit_fully_executed`].
    pub fn record_commit_fully_executed(
        &self,
        index: CommitIndex,
        upserts: &[(ObjectKey, HandlerProcessedObject)],
        attestation_totals: AttestationTotals,
    ) -> IotaResult {
        let Some(handler_object_state) = &self.handler_object_state else {
            return Ok(());
        };
        let tables = self.tables()?;
        // The check needs no lock: a row that exists is never removed, it
        // only moves from memory to the table. A row that appears right after
        // this check is put in memory a second time with the same value, and
        // the commit's flush writes it and removes it from memory.
        let inserts = handler_object_state.rows_not_yet_present(&tables, upserts)?;
        // Held so a flush cannot complete this commit between the guard inside
        // and the upserts: the flush runs under the write lock throughout.
        let _quarantine = self.consensus_quarantine.read();
        handler_object_state.record_commit_fully_executed(
            index,
            upserts,
            &inserts,
            attestation_totals,
        );
        Ok(())
    }

    /// The `Refuted` attestation totals of `roots`, one commit's transactions;
    /// empty when this node does not cut off attestors.
    pub fn commit_attestation_totals(
        &self,
        roots: &[TransactionDigest],
    ) -> IotaResult<AttestationTotals> {
        if self.cutoff_max_refuted_units_squared().is_none() {
            return Ok(AttestationTotals::default());
        }
        let records = self
            .effects_store()
            .try_multi_get_attestation_records_in_epoch(self.epoch(), roots)?;
        Ok(AttestationTotals::default().with_records(&records))
    }

    /// The attestors whose squared refuted units in the commits through
    /// `horizon` reached `attestation_max_refuted_units_squared`; empty when
    /// this node does not cut off attestors.
    pub fn attestors_cut_off_as_of(&self, horizon: CommitIndex) -> BTreeSet<u8> {
        match (
            &self.handler_object_state,
            self.cutoff_max_refuted_units_squared(),
        ) {
            (Some(state), Some(max_refuted_units_squared)) => {
                state.attestors_cut_off_as_of(horizon, max_refuted_units_squared)
            }
            _ => BTreeSet::new(),
        }
    }

    /// This validator's committee index if it is cut off as of the highest
    /// horizon read so far, the resume point's at open or validation's since;
    /// `None` otherwise, or when this node does not cut off attestors.
    pub fn own_index_if_cut_off(&self) -> Option<u8> {
        let max_refuted_units_squared = self.cutoff_max_refuted_units_squared()?;
        let state = self.handler_object_state.as_ref()?;
        let index = u8::try_from(self.committee().authority_index(&self.name)?).ok()?;
        state
            .is_cut_off_as_of_highest_horizon(index, max_refuted_units_squared)
            .then_some(index)
    }

    /// The attestors cut off for the rest of the epoch, as of the last
    /// checkpoint this node executed; empty when the cutoff is off.
    pub fn cut_off_attestors(&self) -> BTreeSet<AuthorityName> {
        self.cut_off_attestors.read().clone()
    }

    /// Replaces the cut-off attestors with `attestors` and logs each one
    /// that was not among them before.
    pub(crate) fn set_cut_off_attestors(&self, attestors: BTreeSet<AuthorityName>) {
        let mut cut_off_attestors = self.cut_off_attestors.write();
        for attestor in attestors.difference(&cut_off_attestors) {
            info!(
                epoch = self.epoch(),
                attestor = ?attestor.concise(),
                "attestor cut off for the rest of the epoch, as of the last executed checkpoint"
            );
        }
        *cut_off_attestors = attestors;
    }

    /// `attestation_max_refuted_units_squared`, when set and this node keeps
    /// the P-COOL bookkeeping.
    fn cutoff_max_refuted_units_squared(&self) -> Option<u64> {
        self.pcool_bookkeeping_enabled
            .then(|| {
                self.protocol_config()
                    .attestation_max_refuted_units_squared_as_option()
            })
            .flatten()
    }

    /// Stages the rows of a commit flushing out of the quarantine into
    /// `batch`. Returns them for the caller to remove from memory once `batch`
    /// is written, or `None` when this node does not keep the handler object
    /// state.
    ///
    /// A commit the execution watcher completed stages only its rows still
    /// held in memory; see [`HandlerObjectState::take_completed_commit_rows`].
    /// Otherwise the flush completes the commit, deriving its rows from the
    /// effects of the transactions it checkpointed. A commit replayed after a
    /// restart has no rows in memory, since its transactions executed before
    /// the crash and are not executed again.
    fn stage_flushed_commit_rows(
        &self,
        index: CommitIndex,
        pending_checkpoints: &[PendingCheckpoint],
        batch: &mut DBBatch,
    ) -> IotaResult<Option<FlushedCommitRows>> {
        let Some(handler_object_state) = &self.handler_object_state else {
            return Ok(None);
        };
        if !self.pcool_bookkeeping_enabled {
            return Ok(None);
        }
        let tables = self.tables()?;
        let rows = match handler_object_state.take_completed_commit_rows(index) {
            Some(rows) => rows,
            None => {
                let roots = self.commit_root_digests(&tables, index, pending_checkpoints)?;
                let rows = self.handler_rows_from_effects(index, &roots)?;
                handler_object_state.complete_commit_at_flush(
                    index,
                    &rows,
                    self.commit_attestation_totals(&roots)?,
                );
                rows
            }
        };
        handler_object_state.write_commit_rows_to_batch(&tables, batch, index, &rows)?;
        Ok(Some(FlushedCommitRows { index, rows }))
    }

    /// The digests of the roots of commit `index`, the transactions its
    /// pending checkpoints hold.
    ///
    /// Every root of a flushing commit is in a checkpoint that has been built
    /// and executed, so a root without a digest is an error.
    fn commit_root_digests(
        &self,
        tables: &AuthorityEpochTables,
        index: CommitIndex,
        pending_checkpoints: &[PendingCheckpoint],
    ) -> IotaResult<Vec<TransactionDigest>> {
        let mut digests = Vec::new();
        for key in pending_checkpoints
            .iter()
            .flat_map(|checkpoint| checkpoint.roots())
        {
            let digest = match key {
                TransactionKey::Digest(digest) => *digest,
                key => tables.transaction_key_to_digest.get(key)?.ok_or_else(|| {
                    IotaError::GenericAuthority {
                        error: format!("no digest for root {key:?} of flushing commit {index}"),
                    }
                })?,
            };
            digests.push(digest);
        }
        Ok(digests)
    }

    /// The rows of commit `index`, derived from the effects of its `roots`. A
    /// root without effects is an error, so the flush batch is never written
    /// without its rows.
    fn handler_rows_from_effects(
        &self,
        index: CommitIndex,
        roots: &[TransactionDigest],
    ) -> IotaResult<Vec<(ObjectKey, HandlerProcessedObject)>> {
        let effects = self
            .effects_store()
            .multi_get_executed_effects(roots)
            .into_iter()
            .zip(roots)
            .map(|(effects, digest)| {
                effects.ok_or(IotaError::TransactionEffectsNotFound { digest: *digest })
            })
            .collect::<IotaResult<Vec<_>>>()?;
        Ok(handler_rows_for_commit(&effects, index))
    }

    /// Removes the rows of the flushed commits from memory, and raises the
    /// highest fully executed commit. Call only after the flush batch has
    /// been written.
    fn evict_flushed_commit_rows(&self, flushed: &[FlushedCommitRows]) {
        let Some(handler_object_state) = &self.handler_object_state else {
            return;
        };
        for commit in flushed {
            handler_object_state.evict_flushed_commit_rows(commit.index, &commit.rows);
        }
    }

    /// Writes to the table the rows that the executions behind `effects`, the
    /// transactions of one checkpoint, put in memory, then removes them from
    /// memory. The checkpoint executor calls this before writing the
    /// checkpoint's outputs and before its commits' quarantine flushes, so an
    /// object is never written without its row. Does nothing when this node
    /// does not keep the handler object state or the epoch has ended.
    ///
    /// Takes no lock: rows never change once written for a key, and no flush
    /// deletes them, so this write commutes with every other row write.
    pub fn persist_checkpoint_bookkeeping<'a>(
        &self,
        effects: impl IntoIterator<Item = &'a TransactionEffects>,
    ) -> IotaResult {
        let Some(handler_object_state) = &self.handler_object_state else {
            return Ok(());
        };
        if !self.pcool_bookkeeping_enabled {
            return Ok(());
        }
        let tables = match self.tables() {
            Ok(tables) => tables,
            Err(IotaError::EpochEnded(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let _scope = monitored_scope("PersistCheckpointBookkeeping");
        let rows = {
            let _scope = monitored_scope("PersistCheckpointBookkeeping::CollectRows");
            handler_object_state.checkpoint_rows(effects)
        };
        if rows.is_empty() {
            return Ok(());
        }
        {
            let _scope = monitored_scope("PersistCheckpointBookkeeping::WriteBatch");
            let mut batch = tables.handler_processed_objects.batch();
            handler_object_state.write_checkpoint_rows_to_batch(&tables, &mut batch, &rows)?;
            batch.write()?;
        }
        // Lets a test crash the node with the checkpoint's rows written and
        // its outputs not.
        fail_point!("crash-after-checkpoint-bookkeeping-write");
        let _scope = monitored_scope("PersistCheckpointBookkeeping::EvictRows");
        handler_object_state.evict_flushed_checkpoint_rows(&rows);
        Ok(())
    }

    /// The row at `key`, the exact version a transaction names; see
    /// [`HandlerObjectState::handler_processed_object`].
    pub fn handler_processed_object(
        &self,
        key: &ObjectKey,
    ) -> IotaResult<Option<HandlerProcessedObject>> {
        let Some(handler_object_state) = &self.handler_object_state else {
            return Ok(None);
        };
        let tables = self.tables()?;
        handler_object_state.handler_processed_object(&tables, key)
    }

    /// The row of `id` at its highest version, with its key.
    pub fn highest_handler_processed_row(
        &self,
        id: &ObjectId,
    ) -> IotaResult<Option<(ObjectKey, HandlerProcessedObject)>> {
        let Some(handler_object_state) = &self.handler_object_state else {
            return Ok(None);
        };
        let tables = self.tables()?;
        handler_object_state.highest_handler_processed_row(&tables, id)
    }

    /// The row of `id` at its lowest version above `version`, with its key.
    pub fn lowest_handler_processed_row_above(
        &self,
        id: &ObjectId,
        version: Version,
    ) -> IotaResult<Option<(ObjectKey, HandlerProcessedObject)>> {
        let Some(handler_object_state) = &self.handler_object_state else {
            return Ok(None);
        };
        let tables = self.tables()?;
        handler_object_state.lowest_handler_processed_row_above(&tables, id, version)
    }

    /// The row of `id` at its highest version below `version`, with its key;
    /// see
    /// [`HandlerObjectState::highest_handler_processed_row_below`].
    pub fn highest_handler_processed_row_below(
        &self,
        id: &ObjectId,
        version: Version,
    ) -> IotaResult<Option<(ObjectKey, HandlerProcessedObject)>> {
        let Some(handler_object_state) = &self.handler_object_state else {
            return Ok(None);
        };
        let tables = self.tables()?;
        handler_object_state.highest_handler_processed_row_below(&tables, id, version)
    }

    #[cfg(test)]
    pub fn handler_object_state_for_testing(&self) -> &HandlerObjectState {
        self.handler_object_state
            .as_ref()
            .expect("tests of the handler object state turn the P-COOL flow on")
    }

    /// Writes `handler_rows` to the table, then removes them from memory, with
    /// the quarantine flush's locking and order of the two steps, but without
    /// deriving the rows or completing the commit. Like the flush's
    /// `last_consensus_stats`, the same batch raises the resume point a
    /// reopened epoch store starts from to `commit_index`, unless it is
    /// already higher. Tests of the flush itself use
    /// [`Self::flush_commit_through_quarantine_for_testing`].
    #[cfg(test)]
    pub fn flush_commit_rows_for_testing(
        &self,
        commit_index: CommitIndex,
        handler_rows: Vec<(ObjectKey, HandlerProcessedObject)>,
    ) -> IotaResult {
        self.flush_commit_rows_interleaved_for_testing(commit_index, handler_rows, || {})
    }

    /// [`Self::flush_commit_rows_for_testing`] with `between` run once the
    /// rows are staged and before the batch is written, still
    /// under the quarantine write lock.
    #[cfg(test)]
    pub fn flush_commit_rows_interleaved_for_testing(
        &self,
        commit_index: CommitIndex,
        handler_rows: Vec<(ObjectKey, HandlerProcessedObject)>,
        between: impl FnOnce(),
    ) -> IotaResult {
        let tables = self.tables()?;
        let _quarantine = self.consensus_quarantine.write();
        let mut batch = tables.handler_processed_objects.batch();
        self.handler_object_state_for_testing()
            .write_commit_rows_to_batch(&tables, &mut batch, commit_index, &handler_rows)?;
        let resume_point = tables
            .get_last_consensus_index()?
            .map_or(0, |index| index.sub_dag_index);
        if commit_index > resume_point {
            batch.insert_batch(
                &tables.last_consensus_stats,
                [(
                    LAST_CONSENSUS_STATS_ADDR,
                    ExecutionIndicesWithStats {
                        index: ExecutionIndices {
                            last_committed_round: commit_index,
                            sub_dag_index: commit_index,
                            transaction_index: 0,
                        },
                        ..Default::default()
                    },
                )],
            )?;
        }
        between();
        batch.write()?;
        self.handler_object_state_for_testing()
            .evict_flushed_commit_rows(commit_index, &handler_rows);
        Ok(())
    }

    /// The row at `key` in the table, skipping the rows held in memory and the
    /// read-through cache.
    #[cfg(test)]
    pub fn durable_handler_processed_object_for_testing(
        &self,
        key: &ObjectKey,
    ) -> IotaResult<Option<HandlerProcessedObject>> {
        Ok(self.tables()?.handler_processed_objects.get(key)?)
    }

    /// Runs `during` while holding the consensus quarantine write lock, as a
    /// commit push or a quarantine flush does.
    #[cfg(test)]
    pub fn hold_consensus_quarantine_for_testing(&self, during: impl FnOnce()) {
        let _quarantine = self.consensus_quarantine.write();
        during();
    }

    /// Flushes commit `index` out of the consensus quarantine through the
    /// same path a running node takes, with one pending checkpoint of `roots`
    /// at height `index` and checkpoint sequence number `index`. Calls must
    /// use increasing indices. Returns the rows the flush wrote.
    #[cfg(test)]
    pub fn flush_commit_through_quarantine_for_testing(
        &self,
        index: CommitIndex,
        roots: Vec<TransactionDigest>,
    ) -> IotaResult<Vec<(ObjectKey, HandlerProcessedObject)>> {
        self.push_commit_with_one_pending_checkpoint_for_testing(index, &roots)?;
        self.flush_pushed_commits_for_testing(index, index, roots)
    }

    /// Flushes the commits already in the consensus quarantine whose pending
    /// checkpoints are at or below `height`, through the same path a running
    /// node takes: builds checkpoint `sequence` of `roots` at `height` and
    /// handles it as executed. `sequence` must be above every checkpoint
    /// built before. Returns the rows the flush wrote.
    #[cfg(test)]
    pub fn flush_pushed_commits_for_testing(
        &self,
        height: CheckpointHeight,
        sequence: CheckpointSequenceNumber,
        roots: Vec<TransactionDigest>,
    ) -> IotaResult<Vec<(ObjectKey, HandlerProcessedObject)>> {
        let summary = self.build_checkpoint_for_testing(height, sequence, &roots);
        Ok(self
            .finalize_checkpoint(&summary, &roots)?
            .into_iter()
            .flat_map(|commit| commit.rows)
            .collect())
    }

    /// [`Self::flush_commit_through_quarantine_for_testing`] with `between`
    /// run once the flush has completed the commit and staged its rows, and
    /// before the batch is written, still under the quarantine write lock.
    /// Runs only the flush part of the finalized checkpoint's handling.
    #[cfg(test)]
    pub fn flush_commit_through_quarantine_interleaved_for_testing(
        &self,
        index: CommitIndex,
        roots: Vec<TransactionDigest>,
        between: impl FnOnce(),
    ) -> IotaResult {
        self.push_commit_with_one_pending_checkpoint_for_testing(index, &roots)?;
        self.build_checkpoint_for_testing(index, index, &roots);
        let tables = self.tables()?;
        let mut batch = tables.signed_effects_digests.batch();
        let mut quarantine = self.consensus_quarantine.write();
        let flushed = quarantine.update_highest_executed_checkpoint(index, self, &mut batch)?;
        between();
        batch.write()?;
        self.evict_flushed_commit_rows(&flushed);
        Ok(())
    }

    /// Pushes commit `index`, in consensus round `index`, into the consensus
    /// quarantine with one pending checkpoint of `roots` at height `index`.
    #[cfg(test)]
    fn push_commit_with_one_pending_checkpoint_for_testing(
        &self,
        index: CommitIndex,
        roots: &[TransactionDigest],
    ) -> IotaResult {
        let checkpoint = PendingCheckpoint::V1(PendingCheckpointContentsV1 {
            roots: roots.iter().copied().map(TransactionKey::Digest).collect(),
            details: PendingCheckpointInfo {
                timestamp_ms: 0,
                last_of_epoch: false,
                checkpoint_height: index,
            },
        });
        let mut output = ConsensusCommitOutput::new(index, index);
        self.write_pending_checkpoint(&mut output, &checkpoint)?;
        // Not the default stats: the stored `sub_dag_index` is the resume
        // point a reopened epoch store starts from.
        output.record_consensus_commit_stats(ExecutionIndicesWithStats {
            index: ExecutionIndices {
                last_committed_round: index,
                sub_dag_index: index,
                transaction_index: 0,
            },
            ..Default::default()
        });
        self.push_consensus_output_for_tests(output);
        Ok(())
    }

    /// Builds checkpoint `sequence` of `roots` at checkpoint height `height`,
    /// as the checkpoint builder does, so that its execution flushes the
    /// commits whose pending checkpoints are at or below `height`.
    #[cfg(test)]
    fn build_checkpoint_for_testing(
        &self,
        height: CheckpointHeight,
        sequence: CheckpointSequenceNumber,
        roots: &[TransactionDigest],
    ) -> CheckpointSummary {
        use iota_sdk_types::GasCostSummary;
        use iota_types::{base_types::ExecutionDigests, messages_checkpoint::CheckpointSummaryExt};

        let contents = CheckpointContents::new_with_digests_only_for_tests(
            roots
                .iter()
                .map(|digest| ExecutionDigests::new(*digest, TransactionEffectsDigest::ZERO)),
        );
        let summary = CheckpointSummary::new_with_protocol_config(
            self.protocol_config(),
            self.epoch(),
            sequence,
            0,
            &contents,
            None,
            GasCostSummary::default(),
            None,
            0,
            Vec::new(),
            Vec::new(),
            iota_types::attestation::AttestationTotals::default(),
        );
        self.process_constructed_checkpoint(height, NonEmpty::new((summary.clone(), contents)));
        summary
    }

    pub fn revert_executed_transaction(&self, tx_digest: &TransactionDigest) -> IotaResult {
        self.consensus_output_cache
            .remove_reverted_transaction(tx_digest);
        let tables = self.tables()?;
        let mut batch = tables.effects_signatures.batch();
        batch.delete_batch(&tables.effects_signatures, [*tx_digest])?;
        batch.write()?;
        Ok(())
    }

    pub fn insert_effects_digest_and_signature(
        &self,
        tx_digest: &TransactionDigest,
        effects_digest: &TransactionEffectsDigest,
        effects_signature: &AuthoritySignInfo,
    ) -> IotaResult {
        // The entry guard serializes concurrent signers of the same transaction, so at
        // most one effects digest can ever be recorded per transaction within an
        // epoch.
        match self.signed_effects_digests_cache.entry(*tx_digest) {
            dashmap::mapref::entry::Entry::Occupied(entry) => {
                if entry.get() != effects_digest {
                    return Err(IotaError::GenericAuthority {
                        error: format!(
                            "Refusing to report effects for transaction {tx_digest}: effects \
                             digest {effects_digest} differs from previously signed effects \
                             digest {}",
                            entry.get()
                        ),
                    });
                }
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(*effects_digest);
            }
        }
        let tables = self.tables()?;
        let mut batch = tables.effects_signatures.batch();
        batch.insert_batch(&tables.effects_signatures, [(tx_digest, effects_signature)])?;
        batch.insert_batch(
            &tables.signed_effects_digests,
            [(tx_digest, effects_digest)],
        )?;
        batch.write()?;
        Ok(())
    }

    pub fn transactions_executed_in_cur_epoch(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<bool>> {
        let tables = self.tables()?;
        Ok(do_fallback_lookup(
            digests,
            |digest| {
                if self
                    .consensus_output_cache
                    .executed_in_current_epoch(digest)
                {
                    CacheResult::Hit(true)
                } else {
                    CacheResult::Miss
                }
            },
            |digests| {
                tables
                    .executed_transactions_to_checkpoint
                    .multi_contains_keys(digests)
                    .expect("db error")
            },
        ))
    }

    pub fn get_effects_signature(
        &self,
        tx_digest: &TransactionDigest,
    ) -> IotaResult<Option<AuthoritySignInfo>> {
        let tables = self.tables()?;
        Ok(tables.effects_signatures.get(tx_digest)?)
    }

    pub fn get_signed_effects_digest(
        &self,
        tx_digest: &TransactionDigest,
    ) -> IotaResult<Option<TransactionEffectsDigest>> {
        let cached = self.signed_effects_digests_cache.get(tx_digest).map(|r| *r);
        if in_test_configuration() {
            let from_db = self.tables()?.signed_effects_digests.get(tx_digest)?;
            if cached != from_db {
                // Cache and DB writes are not atomic, so retry after a brief delay to
                // allow eventual consistency before panicking.
                std::thread::sleep(std::time::Duration::from_secs(1));
                let from_db = self.tables()?.signed_effects_digests.get(tx_digest)?;
                let cached = self.signed_effects_digests_cache.get(tx_digest).map(|r| *r);
                assert_eq!(
                    cached, from_db,
                    "signed_effects_digests cache inconsistency for {tx_digest}"
                );
            }
        }
        Ok(cached)
    }

    pub fn get_transaction_cert_sig(
        &self,
        tx_digest: &TransactionDigest,
    ) -> IotaResult<Option<AuthorityStrongQuorumSignInfo>> {
        Ok(self.tables()?.transaction_cert_signatures.get(tx_digest)?)
    }

    /// Resolves InputObjectKinds into InputKeys. `assigned_versions` is used to
    /// map shared inputs to specific object versions.
    pub(crate) fn get_input_object_keys(
        &self,
        key: &TransactionKey,
        objects: &[InputObjectKind],
        assigned_versions: &AssignedVersions,
    ) -> BTreeSet<InputKey> {
        let assigned_shared_versions: BTreeMap<ObjectId, Version> = assigned_versions
            .iter()
            .map(|assignment| (assignment.object_id, assignment.version))
            .collect();
        objects
            .iter()
            .map(|kind| {
                match kind {
                    InputObjectKind::SharedMoveObject { id, .. } => {
                        // If we found assigned versions, but they are missing the assignment for
                        // this object, it indicates a serious inconsistency!
                        let Some(version) = assigned_shared_versions.get(id) else {
                            panic!(
                                "Shared object version should have been assigned. key: {key:?}, \
                                obj id: {id}, assigned_shared_versions: {assigned_shared_versions:?}",
                            )
                        };
                        InputKey::VersionedObject {
                            id: *id,
                            version: *version,
                        }
                    }
                    InputObjectKind::MovePackage(id) => InputKey::Package { id: *id },
                    InputObjectKind::ImmOrOwnedMoveObject(objref) => InputKey::VersionedObject {
                        id: objref.object_id,
                        version: objref.version,
                    },
                }
            })
            .collect()
    }

    pub fn get_last_consensus_stats(&self) -> IotaResult<ExecutionIndicesWithStats> {
        assert!(
            self.consensus_quarantine.read().is_empty(),
            "get_last_consensus_stats should only be called at startup"
        );
        match self.tables()?.get_last_consensus_stats()? {
            Some(stats) => Ok(stats),
            None => {
                let indices = self
                    .tables()?
                    .get_last_consensus_index()
                    .map(|x| x.unwrap_or_default())?;
                Ok(ExecutionIndicesWithStats {
                    index: indices,
                    hash: 0, // unused
                    stats: ConsensusStats::default(),
                })
            }
        }
    }

    pub fn get_accumulators_in_checkpoint_range(
        &self,
        from_checkpoint: CheckpointSequenceNumber,
        to_checkpoint: CheckpointSequenceNumber,
    ) -> IotaResult<Vec<(CheckpointSequenceNumber, GlobalStateHash)>> {
        self.tables()?
            .state_hash_by_checkpoint
            .safe_range_iter(from_checkpoint..=to_checkpoint)
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Returns future containing the state accumulator for the given epoch
    /// once available.
    pub async fn notify_read_checkpoint_state_hasher(
        &self,
        checkpoints: &[CheckpointSequenceNumber],
    ) -> IotaResult<Vec<GlobalStateHash>> {
        let tables = self.tables()?;
        self.checkpoint_state_notify_read
            .read(
                "notify_read_checkpoint_state_hasher",
                checkpoints,
                |checkpoints| {
                    tables
                        .state_hash_by_checkpoint
                        .multi_get(checkpoints)
                        .map_err(Into::into)
                },
            )
            .await
    }

    /// Wait for a transaction to be dropped by white-flag conflict resolution.
    /// Returns the `IotaError` describing why it was dropped.
    /// Callers should race this against `notify_read_executed_effects_digests`
    /// to determine whether the transaction was executed or dropped.
    pub async fn notify_read_dropped_digests(&self, digest: TransactionDigest) -> IotaError {
        self.dropped_tx_status_cache
            .notify_read_dropped(digest)
            .await
    }

    /// Wait for any drop of a transaction at a commit. Unlike
    /// [`Self::notify_read_dropped_digests`], this also returns on the drop of
    /// this validator's own copy of the transaction for a reason that may come
    /// from that copy's own signatures, which leaves the digest open for
    /// another copy.
    /// Not for answering a client: the error returned is not necessarily
    /// the final status of the transaction.
    pub(crate) async fn notify_read_any_drop(&self, digest: TransactionDigest) -> IotaError {
        self.dropped_tx_status_cache
            .notify_read_any_drop(digest)
            .await
    }

    #[cfg(test)]
    pub(crate) fn pending_dropped_digest_requests_for_testing(&self) -> usize {
        self.dropped_tx_status_cache.num_pending_for_testing()
    }

    /// Sets the pre-consensus soft lock table. Called once during validator
    /// setup. Gating on `enable_pcool_flow` is the caller's
    /// responsibility — when the flow is disabled, releases simply produce no
    /// digests so the `OnceCell` may stay empty harmlessly.
    ///
    /// # Panics
    /// Panics if called more than once on the same instance.
    pub fn set_soft_locks(&self, soft_locks: Arc<PreConsensusSoftLocks>) {
        self.soft_locks
            .set(soft_locks)
            .expect("soft_locks should only be set once");
    }

    /// Wires the effects reader of the quarantine flush and the execution
    /// watcher.
    ///
    /// # Panics
    /// Panics if called more than once on the same instance.
    pub fn set_effects_store(&self, effects_store: Arc<dyn TransactionCacheRead>) {
        assert!(
            self.effects_store.set(effects_store).is_ok(),
            "effects_store should only be set once"
        );
    }

    /// The effects reader of the quarantine flush and the execution watcher,
    /// both of which run only with the P-COOL flow on, by which point
    /// `AuthorityState` has wired it.
    pub(crate) fn effects_store(&self) -> &Arc<dyn TransactionCacheRead> {
        self.effects_store
            .get()
            .expect("effects_store should be wired before the first consensus commit flushes")
    }

    pub async fn notify_read_running_root(
        &self,
        checkpoint: CheckpointSequenceNumber,
    ) -> IotaResult<GlobalStateHash> {
        let registration = self.running_root_notify_read.register_one(&checkpoint);
        let acc = self.tables()?.running_root_state_hash.get(&checkpoint)?;

        let result = match acc {
            Some(ready) => Either::Left(futures::future::ready(ready)),
            None => Either::Right(registration),
        }
        .await;

        Ok(result)
    }

    /// Called when transaction outputs are committed to disk
    #[instrument(level = "trace", skip_all)]
    pub fn handle_finalized_checkpoint(
        &self,
        checkpoint: &CheckpointSummary,
        digests: &[TransactionDigest],
    ) -> IotaResult<()> {
        self.finalize_checkpoint(checkpoint, digests)?;
        Ok(())
    }

    /// [`Self::handle_finalized_checkpoint`], returning the rows of the
    /// commits it flushed out of the quarantine.
    fn finalize_checkpoint(
        &self,
        checkpoint: &CheckpointSummary,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<FlushedCommitRows>> {
        let tables = match self.tables() {
            Ok(tables) => tables,
            // After Epoch ends, it is no longer necessary to remove pending transactions
            // because the table will not be used anymore and be deleted eventually.
            Err(IotaError::EpochEnded(_)) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut batch = tables.signed_effects_digests.batch();

        // Now that the transaction effects are committed, we will never re-execute, so
        // we don't need to worry about equivocating.
        batch.delete_batch(&tables.signed_effects_digests, digests)?;

        let seq = checkpoint.sequence_number();

        let mut quarantine = self.consensus_quarantine.write();
        let flushed = quarantine.update_highest_executed_checkpoint(seq, self, &mut batch)?;
        // No fsync: the write-then-evict order below, and the order against the
        // effects the rows were derived from, hold across a process crash
        // only; see the `handler_object_state` module docs.
        batch.write()?;
        // Evict only after the corresponding entries are flushed to disk.
        self.evict_flushed_commit_rows(&flushed);

        for digest in digests {
            self.signed_effects_digests_cache.remove(digest);
        }

        self.consensus_output_cache
            .remove_executed_in_epoch(digests);

        Ok(flushed)
    }

    pub fn get_all_pending_consensus_transactions(&self) -> Vec<ConsensusTransaction> {
        self.tables()
            .expect("recovery should not cross epoch boundary")
            .get_all_pending_consensus_transactions()
            .expect("failed to get pending consensus transactions")
    }

    #[cfg(test)]
    pub fn get_next_object_version(&self, obj: &ObjectId) -> Option<Version> {
        self.tables()
            .expect("test should not cross epoch boundary")
            .next_shared_object_versions
            .get(obj)
            .unwrap()
    }

    pub fn insert_finalized_transactions(
        &self,
        digests: &[TransactionDigest],
        sequence: CheckpointSequenceNumber,
        timestamp_ms: u64,
    ) -> IotaResult {
        let _metrics_scope =
            iota_metrics::monitored_scope("AuthorityPerEpochStore::insert_finalized_transactions");

        let mut batch = self.tables()?.executed_transactions_to_checkpoint.batch();
        batch.insert_batch(
            &self.tables()?.executed_transactions_to_checkpoint,
            digests.iter().map(|d| (*d, sequence)),
        )?;
        batch.write()?;
        trace!("Transactions {digests:?} finalized at checkpoint {sequence}");

        // Notify all readers that the transactions have been finalized as part of a
        // checkpoint execution.
        for digest in digests {
            self.executed_transactions_to_checkpoint_notify_read
                .notify(digest, &(sequence, timestamp_ms));
        }

        Ok(())
    }

    pub fn is_transaction_executed_in_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> IotaResult<bool> {
        Ok(self
            .tables()?
            .executed_transactions_to_checkpoint
            .contains_key(digest)?)
    }

    pub fn transactions_executed_in_checkpoint(
        &self,
        digests: impl Iterator<Item = TransactionDigest>,
    ) -> IotaResult<Vec<bool>> {
        Ok(self
            .tables()?
            .executed_transactions_to_checkpoint
            .multi_contains_keys(digests)?)
    }

    pub fn get_transaction_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> IotaResult<Option<CheckpointSequenceNumber>> {
        Ok(self
            .tables()?
            .executed_transactions_to_checkpoint
            .get(digest)?)
    }

    pub fn multi_get_transaction_checkpoint(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<CheckpointSequenceNumber>>> {
        Ok(self
            .tables()?
            .executed_transactions_to_checkpoint
            .multi_get(digests)?)
    }

    // For each id in objects_to_init, return the next version for that id as
    // recorded in the next_shared_object_versions table.
    //
    // If any ids are missing, then we need to initialize the table. We first check
    // if a previous version of that object has been written. If so, then the
    // object was written in a previous epoch, and we initialize
    // next_shared_object_versions to that value. If no version of the
    // object has yet been written, we initialize the object to the initial version
    // recorded in the transaction (which is a function of the lamport version
    // computation of the transaction that created the shared object originally
    // - which transaction may not yet have been executed on this node).
    //
    // Because all paths that assign shared versions for a shared object transaction
    // call this function, it is impossible for parent_sync to be updated before
    // this function completes successfully for each affected object id.
    pub(crate) fn get_or_init_next_object_versions(
        &self,
        objects_to_init: &[(ObjectId, Version)],
        cache_reader: &dyn ObjectCacheRead,
    ) -> IotaResult<HashMap<ObjectId, Version>> {
        // get_or_init_next_object_versions can be called
        // from consensus or checkpoint executor,
        // so we need to protect version assignment with a critical section
        let _locks = self
            .version_assignment_mutex_table
            .acquire_locks(objects_to_init.iter().map(|(id, _)| *id));
        let tables = self.tables()?;

        let next_versions = self
            .consensus_quarantine
            .read()
            .get_next_shared_object_versions(&tables, objects_to_init)?;

        let uninitialized_objects: Vec<(ObjectId, Version)> = next_versions
            .iter()
            .zip(objects_to_init)
            .filter_map(|(next_version, id_and_version)| match next_version {
                None => Some(*id_and_version),
                Some(_) => None,
            })
            .collect();

        // The common case is that there are no uninitialized versions - this early
        // return will happen every time except the first time an object is
        // used in an epoch.
        if uninitialized_objects.is_empty() {
            // unwrap ok - we already verified that next_versions is not missing any keys.
            return Ok(izip!(
                objects_to_init.iter().map(|(id, _)| *id),
                next_versions.into_iter().map(|v| v.unwrap())
            )
            .collect());
        }

        let versions_to_write: Vec<_> = uninitialized_objects
            .iter()
            .map(|(id, initial_version)| {
                // Note: we don't actually need to read from the transaction here, as no writer
                // can update object_store until after get_or_init_next_object_versions
                // completes.
                match cache_reader.get_object(id) {
                    Some(obj) => (*id, obj.version()),
                    None => (*id, *initial_version),
                }
            })
            .collect();

        let ret = izip!(objects_to_init.iter().cloned(), next_versions.into_iter(),)
            // take all the previously initialized versions
            .filter_map(|(id, next_version)| next_version.map(|v| (id.0, v)))
            // add all the versions we're going to write
            .chain(versions_to_write.iter().cloned())
            .collect();

        debug!(
            ?versions_to_write,
            "initializing next_shared_object_versions"
        );
        let mut batch = tables.next_shared_object_versions.batch();
        batch.insert_batch(&tables.next_shared_object_versions, versions_to_write)?;
        batch.write()?;

        Ok(ret)
    }

    /// Given list of transactions, assign versions for all shared objects used
    /// in them. We start with the current next_shared_object_versions table
    /// for each object, and build up the versions based on the dependencies
    /// of each transaction. However, in the end we do not update the
    /// next_shared_object_versions table, which keeps this function
    /// idempotent. We should call this function when we are assigning shared
    /// object versions outside of consensus and do not want to taint the
    /// next_shared_object_versions table.
    pub fn assign_shared_object_versions_idempotent<'a>(
        &self,
        cache_reader: &dyn ObjectCacheRead,
        assignables: impl Iterator<Item = &'a Schedulable<&'a VerifiedExecutableTransaction>> + Clone,
    ) -> IotaResult<AssignedTxAndVersions> {
        Ok(SharedObjVerManager::assign_versions_from_consensus(
            self,
            cache_reader,
            assignables,
            &BTreeMap::new(),
        )?
        .assigned_versions)
    }

    fn load_deferred_transactions_for_randomness(
        &self,
        output: &mut ConsensusCommitOutput,
    ) -> IotaResult<Vec<(DeferralKey, Vec<DeferredTransaction>)>> {
        let (min, max) = DeferralKey::full_range_for_randomness();
        self.load_deferred_transactions(output, min, max)
    }

    fn load_and_process_deferred_transactions_for_randomness(
        &self,
        output: &mut ConsensusCommitOutput,
        previously_deferred_tx_digests: &mut PreviouslyDeferredTransactions,
        sequenced_randomness_transactions: &mut Vec<VerifiedSequencedConsensusTransaction>,
    ) -> IotaResult {
        let deferred_randomness_txs = self.load_deferred_transactions_for_randomness(output)?;
        trace!(
            "loading deferred randomness transactions: {:?}",
            deferred_randomness_txs
        );
        previously_deferred_tx_digests.extend(deferred_randomness_txs.iter().flat_map(
            |(deferral_key, txs)| {
                txs.iter()
                    .map(|tx| match tx.transaction.0.transaction.key() {
                        SequencedConsensusTransactionKey::External(
                            ConsensusTransactionKey::Certificate(digest),
                        ) => (digest, (*deferral_key, tx.suggested_gas_price)),
                        SequencedConsensusTransactionKey::External(
                            ConsensusTransactionKey::UserTransaction(digest),
                        ) => (digest, (*deferral_key, tx.suggested_gas_price)),
                        _ => {
                            panic!(
                                "deferred randomness transaction was not a user transaction: {tx:?}"
                            )
                        }
                    })
            },
        ));
        sequenced_randomness_transactions.extend(
            deferred_randomness_txs
                .into_iter()
                .flat_map(|(_, txs)| txs.into_iter().map(|tx| tx.transaction).collect::<Vec<_>>()),
        );
        Ok(())
    }

    fn load_deferred_transactions_for_up_to_consensus_round(
        &self,
        output: &mut ConsensusCommitOutput,
        consensus_round: u64,
    ) -> IotaResult<Vec<(DeferralKey, Vec<DeferredTransaction>)>> {
        let (min, max) = DeferralKey::range_for_up_to_consensus_round(consensus_round);
        self.load_deferred_transactions(output, min, max)
    }

    // factoring of the above
    #[instrument(level = "trace", skip_all)]
    fn load_deferred_transactions(
        &self,
        output: &mut ConsensusCommitOutput,
        min: DeferralKey,
        max: DeferralKey,
    ) -> IotaResult<Vec<(DeferralKey, Vec<DeferredTransaction>)>> {
        debug!("Query epoch store to load deferred txn {:?} {:?}", min, max);

        let (keys, txns) = if self
            .protocol_config
            .congestion_control_gas_price_feedback_mechanism()
        {
            self.load_deferred_transactions_v2(min, max)
        } else {
            self.load_deferred_transactions_v1(min, max)
        };

        // verify that there are no duplicates - should be impossible due to
        // is_consensus_message_processed
        #[cfg(debug_assertions)]
        {
            let mut seen = HashSet::new();
            for deferred_txn_batch in &txns {
                for txn in &deferred_txn_batch.1 {
                    assert!(seen.insert(txn.transaction.0.key()));
                }
            }
        }

        output.delete_loaded_deferred_transactions(&keys);

        Ok(txns)
    }

    fn load_deferred_transactions_v2(
        &self,
        min: DeferralKey,
        max: DeferralKey,
    ) -> (
        Vec<DeferralKey>,
        Vec<(DeferralKey, Vec<DeferredTransaction>)>,
    ) {
        let (keys, txns) = {
            let mut keys = Vec::new();
            let mut txns = Vec::new();

            let deferred_transactions = self.consensus_output_cache.deferred_transactions_v2.lock();

            for (key, transactions) in deferred_transactions.range(min..max) {
                debug!(
                    "Loaded {:?} deferred txn with deferral key {:?}",
                    transactions.len(),
                    key
                );
                keys.push(*key);
                txns.push((*key, transactions.clone()));
            }

            (keys, txns)
        };

        (keys, txns)
    }

    fn load_deferred_transactions_v1(
        &self,
        min: DeferralKey,
        max: DeferralKey,
    ) -> (
        Vec<DeferralKey>,
        Vec<(DeferralKey, Vec<DeferredTransaction>)>,
    ) {
        let (keys, txns) = {
            let mut keys = Vec::new();
            let mut txns = Vec::new();

            let deferred_transactions = self.consensus_output_cache.deferred_transactions.lock();

            for (key, transactions) in deferred_transactions.range(min..max) {
                debug!(
                    "Loaded {:?} deferred txn with deferral key {:?}",
                    transactions.len(),
                    key
                );
                keys.push(*key);
                txns.push((
                    *key,
                    transactions
                        .iter()
                        .map(|tx| DeferredTransaction::new(tx.clone(), None))
                        .collect(),
                ));
            }

            (keys, txns)
        };

        (keys, txns)
    }

    pub fn get_all_deferred_transactions_for_test(
        &self,
    ) -> Vec<(DeferralKey, Vec<DeferredTransaction>)> {
        if self
            .protocol_config
            .congestion_control_gas_price_feedback_mechanism()
        {
            self.consensus_output_cache
                .deferred_transactions_v2
                .lock()
                .iter()
                .map(|(key, txs)| (*key, txs.clone()))
                .collect()
        } else {
            self.consensus_output_cache
                .deferred_transactions
                .lock()
                .iter()
                .map(|(key, txs)| {
                    let converted_txs: Vec<DeferredTransaction> = txs
                        .iter()
                        .map(|tx| DeferredTransaction::new(tx.clone(), None))
                        .collect();
                    (*key, converted_txs)
                })
                .collect()
        }
    }

    #[instrument("transactions_sequencing", level = "trace", skip_all, fields(tx_digest = ?transaction.digest(), scheduling_result = tracing::field::Empty))]
    fn try_schedule(
        &self,
        transaction: &VerifiedExecutableAttestedTransaction,
        commit_round: CommitRound,
        dkg_failed: bool,
        generating_randomness: bool,
        previously_deferred_tx_digests: &PreviouslyDeferredTransactions,
        shared_object_congestion_tracker: &mut SharedObjectCongestionTracker,
        dependency_state: Option<&CommitDependencyState>,
        authority_metrics: &AuthorityMetrics,
    ) -> SchedulingResult {
        // Defer transaction if it uses randomness but we aren't generating any this
        // round. Don't defer if DKG has failed or timed out for this commit; in
        // that case we need to ignore.
        if !dkg_failed && !generating_randomness && transaction.uses_randomness() {
            let result = SchedulingResult::Defer(
                DeferralKey::new_for_randomness(deferred_from_round(
                    previously_deferred_tx_digests,
                    transaction.digest(),
                    commit_round,
                )),
                DeferralReason::RandomnessNotReady,
            );

            // Record the result of scheduling for tracing.
            tracing::Span::current().record("scheduling_result", tracing::field::debug(&result));
            return result;
        }

        // A dependent is scheduled only once the transaction it depends on is
        // a root of this or an earlier commit. Otherwise it would wait in the
        // execution scheduler for a transaction that is scheduled only at a
        // later commit, holding its assigned shared-object versions meanwhile
        // and, under P-COOL, keeping this commit from being fully executed.
        // A root of this commit's randomness phase counts only for a dependent
        // in that phase: the regular phase is assigned versions first, so a
        // dependent outside it would hold the lower version of a common object
        // while waiting for the higher one. There is no `dependency_state`
        // only when no transaction of the commit has a dependency. The wait
        // is a deferral for congestion, with the same limit.
        if let Some((dependency, dependency_state)) = transaction
            .data()
            .transaction()
            .transaction_dependency()
            .zip(dependency_state)
        {
            let dependency_is_root =
                dependency_state
                    .scheduled
                    .get(&dependency)
                    .is_some_and(|&in_randomness_phase| {
                        !in_randomness_phase || transaction.uses_randomness()
                    });
            let dependency_pending = dependency_state.batch.contains(&dependency)
                || self.is_deferred_transaction(&dependency);
            if !dependency_is_root && dependency_pending {
                let deferred_from_round = deferred_from_round(
                    previously_deferred_tx_digests,
                    transaction.digest(),
                    commit_round,
                );
                debug!(
                    ?dependency,
                    "deferring the transaction until its dependency is scheduled"
                );
                let deferral_key =
                    DeferralKey::new_for_consensus_round(commit_round + 1, deferred_from_round);
                self.count_dependency_deferral(transaction, &deferral_key, authority_metrics);
                let result = SchedulingResult::Defer(
                    deferral_key,
                    DeferralReason::Congestion(CongestionReason::PendingTransactionDependency),
                );
                tracing::Span::current()
                    .record("scheduling_result", tracing::field::debug(&result));
                return result;
            }
        }

        let result = if shared_object_congestion_tracker
            .congestion_control_parameters()
            .is_congestion_control_enabled()
        {
            // Initialise the free execution slots for the objects that are not in the
            // tracker.
            let shared_input_objects = transaction.shared_input_objects();
            shared_object_congestion_tracker
                .initialize_object_execution_slots(&shared_input_objects);
            // Defer transaction if it uses shared objects that are congested.
            match shared_object_congestion_tracker.try_schedule(
                transaction,
                previously_deferred_tx_digests,
                commit_round,
            ) {
                SequencingResult::Defer(deferral_key, congested_objects) => {
                    // The tracker names no object when the transaction fits
                    // its shared objects and only the execution workers are
                    // full.
                    let reason = if congested_objects.is_empty() {
                        CongestionReason::ExecutionWorkerCongestion
                    } else {
                        CongestionReason::SharedObjectCongestion { congested_objects }
                    };
                    SchedulingResult::Defer(deferral_key, DeferralReason::Congestion(reason))
                }
                SequencingResult::DeferForDependency(deferral_key, dependency) => {
                    debug!(
                        ?dependency,
                        "deferring the transaction until its dependency ends within a commit's \
                         budget"
                    );
                    self.count_dependency_deferral(transaction, &deferral_key, authority_metrics);
                    SchedulingResult::Defer(
                        deferral_key,
                        DeferralReason::Congestion(CongestionReason::PendingTransactionDependency),
                    )
                }
                SequencingResult::Schedule(start_time) => SchedulingResult::Schedule(start_time),
            }
        } else {
            // This means shared-object congestion control is disabled.
            SchedulingResult::Schedule(0)
        };

        // Record the result of scheduling for tracing.
        tracing::Span::current().record("scheduling_result", tracing::field::debug(&result));
        result
    }

    /// The deferral limit of `transaction`: the number of rounds it may stay
    /// deferred, counted from its first deferral, before it is cancelled.
    /// For a transaction that uses randomness and has its own limit, it is
    /// the number of commits that generate randomness at which it may be
    /// deferred. Only `transaction` itself decides the limit: one that does
    /// not use randomness keeps `max_deferral_rounds_for_congestion_control`
    /// also while it waits for a transaction dependency that uses randomness,
    /// and can be cancelled before that dependency is scheduled.
    fn max_deferral_rounds(&self, transaction: &VerifiedExecutableAttestedTransaction) -> u64 {
        let protocol_config = self.protocol_config();
        protocol_config
            .max_deferral_rounds_for_congestion_control_for_randomness_as_option()
            .filter(|_| transaction.uses_randomness())
            .unwrap_or_else(|| protocol_config.max_deferral_rounds_for_congestion_control())
    }

    /// Counts a deferral of `transaction` for its transaction dependency,
    /// unless `deferral_key` is past the deferral limit and
    /// `handle_scheduling_result` cancels the transaction instead.
    fn count_dependency_deferral(
        &self,
        transaction: &VerifiedExecutableAttestedTransaction,
        deferral_key: &DeferralKey,
        authority_metrics: &AuthorityMetrics,
    ) {
        if transaction_deferral_within_limit(deferral_key, self.max_deferral_rounds(transaction)) {
            authority_metrics
                .consensus_handler_dependency_deferred_transactions
                .inc();
        }
    }

    /// Assign a sequence number for the shared objects of the input transaction
    /// based on the effects of that transaction.
    /// Used by full nodes who don't listen to consensus, and validators who
    /// catch up by state sync.
    // TODO: We should be able to pass in a vector of transactions/effects and
    // acquire them all at once.
    #[instrument(level = "trace", skip_all)]
    pub fn acquire_shared_version_assignments_from_effects(
        &self,
        transaction: &VerifiedExecutableTransaction,
        effects: &TransactionEffects,
        cache_reader: &dyn ObjectCacheRead,
    ) -> IotaResult<AssignedVersions> {
        let assigned_versions = SharedObjVerManager::assign_versions_from_effects(
            &[(transaction, effects)],
            self,
            cache_reader,
        )?;
        let (_, assigned_versions) = assigned_versions.0.into_iter().next().unwrap();
        Ok(assigned_versions)
    }

    /// Insert transactions that will be submitted to consensus into
    /// the persistent `pending_consensus_transactions` table.
    ///
    /// Additionally, in the certificate mode, insert certified transactions
    /// into the in-memory `pending_consensus_certificates` set. When
    /// submitting a certificate caller **must** provide a `ReconfigState`
    /// lock guard and verify that it allows new user certificates.
    pub fn insert_pending_consensus_transactions(
        &self,
        transactions: &[ConsensusTransaction],
        lock: Option<&RwLockReadGuard<ReconfigState>>,
    ) -> IotaResult {
        let key_value_pairs = transactions.iter().map(|tx| (tx.key(), tx));
        self.tables()?
            .pending_consensus_transactions
            .multi_insert(key_value_pairs)?;

        // NOTE: If the P-COOL flow is enabled, we do not insert user
        // transactions (`UserTransactionV1`) into the pending set because
        // there is no pre-consensus "promise" (a certificate) that they will
        // be executed before the end of epoch. Thus, the below insertion is
        // only for certificates, i.e., when the P-COOL flow is disabled.
        if !self.protocol_config.enable_pcool_flow() {
            // TODO: lock once for all insert() calls.
            for transaction in transactions {
                if let ConsensusTransactionKind::CertifiedTransaction(cert) = &transaction.kind {
                    let state =
                        lock.expect("Must pass reconfiguration lock when storing certificate");
                    // Caller is responsible for performing graceful check
                    assert!(
                        state.should_accept_user_certs(),
                        "Reconfiguration state should allow accepting user transactions"
                    );
                    self.pending_consensus_certificates
                        .write()
                        .insert(*cert.digest());
                }
            }
        }

        Ok(())
    }

    /// Remove processed by consensus transactions from the persistent
    /// `pending_consensus_transactions` table.
    ///
    /// Additionally, in the certificate mode, remove certified transactions
    /// that were processed by consensus from the in-memory
    /// `pending_consensus_certificates` set.
    pub fn remove_pending_consensus_transactions(
        &self,
        keys: &[ConsensusTransactionKey],
    ) -> IotaResult {
        self.tables()?
            .pending_consensus_transactions
            .multi_remove(keys)?;

        // NOTE: If the P-COOL flow is enabled, there are no certificates,
        // so there is nothing to remove from `pending_consensus_certificates`.
        // Thus, the below removal is only for certificates, i.e., when the
        // P-COOL flow is disabled.
        if !self.protocol_config.enable_pcool_flow() {
            // TODO: lock once for all remove() calls.
            for key in keys {
                if let ConsensusTransactionKey::Certificate(cert) = key {
                    self.pending_consensus_certificates.write().remove(cert);
                }
            }
        }

        Ok(())
    }

    pub fn pending_consensus_certificates_count(&self) -> usize {
        self.pending_consensus_certificates.read().len()
    }

    pub fn pending_consensus_certificates_empty(&self) -> bool {
        self.pending_consensus_certificates.read().is_empty()
    }

    pub fn pending_consensus_certificates(&self) -> HashSet<TransactionDigest> {
        self.pending_consensus_certificates.read().clone()
    }

    pub fn is_pending_consensus_certificate(&self, tx_digest: &TransactionDigest) -> bool {
        self.pending_consensus_certificates
            .read()
            .contains(tx_digest)
    }

    /// Whether this validator submitted the user transaction `tx_digest` to
    /// consensus and has not seen it sequenced yet.
    pub fn is_pending_consensus_user_transaction(
        &self,
        tx_digest: &TransactionDigest,
    ) -> IotaResult<bool> {
        Ok(self
            .tables()?
            .pending_consensus_transactions
            .contains_key(&ConsensusTransactionKey::UserTransaction(*tx_digest))?)
    }

    /// The commit whose roots include `digest`, if the handler scheduled or
    /// cancelled it from a commit of this epoch: from the quarantine overlay
    /// for a commit whose output has not flushed yet, else from the epoch
    /// table. Both hold the same value, so the answer does not depend on when
    /// the flush ran.
    pub(crate) fn root_commit_of(
        &self,
        digest: &TransactionDigest,
    ) -> IotaResult<Option<CommitIndex>> {
        if let Some(index) = self.consensus_quarantine.read().get_root_commit(digest) {
            return Ok(Some(index));
        }
        Ok(self.tables()?.root_commits.get(digest)?)
    }

    /// Whether `digest` is deferred: sequenced and kept at an earlier commit,
    /// not scheduled yet. Consensus state, the same on every validator at the
    /// same commit.
    pub(crate) fn is_deferred_transaction(&self, digest: &TransactionDigest) -> bool {
        self.consensus_output_cache.is_deferred_transaction(digest)
    }

    /// The final drop this validator recorded for `digest` at a commit, if
    /// any. Validator-local: admission uses it to refuse a copy of the
    /// transaction and to reject a dependent early.
    pub(crate) fn recorded_dropped_transaction(
        &self,
        digest: &TransactionDigest,
    ) -> Option<IotaError> {
        self.dropped_tx_status_cache.recorded_drop(digest)
    }

    pub fn deferred_transactions_empty(&self) -> bool {
        if self
            .protocol_config
            .congestion_control_gas_price_feedback_mechanism()
        {
            self.consensus_output_cache
                .deferred_transactions_v2
                .lock()
                .is_empty()
        } else {
            self.consensus_output_cache
                .deferred_transactions
                .lock()
                .is_empty()
        }
    }

    /// Check whether any certificates were processed by consensus.
    /// This handles multiple certificates at once.
    pub fn is_any_tx_certs_consensus_message_processed<'a>(
        &self,
        certificates: impl Iterator<Item = &'a CertifiedTransaction>,
    ) -> IotaResult<bool> {
        let keys = certificates.map(|cert| {
            SequencedConsensusTransactionKey::External(ConsensusTransactionKey::Certificate(
                *cert.digest(),
            ))
        });
        Ok(self
            .check_consensus_messages_processed(keys)?
            .into_iter()
            .any(|processed| processed))
    }

    /// Check whether any certificates were processed by consensus.
    /// This handles multiple certificates at once.
    pub fn is_all_tx_certs_consensus_message_processed<'a>(
        &self,
        certificates: impl Iterator<Item = &'a VerifiedCertificate>,
    ) -> IotaResult<bool> {
        let keys = certificates.map(|cert| {
            SequencedConsensusTransactionKey::External(ConsensusTransactionKey::Certificate(
                *cert.digest(),
            ))
        });
        Ok(self
            .check_consensus_messages_processed(keys)?
            .into_iter()
            .all(|processed| processed))
    }

    pub fn is_consensus_message_processed(
        &self,
        key: &SequencedConsensusTransactionKey,
    ) -> IotaResult<bool> {
        Ok(self
            .consensus_quarantine
            .read()
            .is_consensus_message_processed(key)
            || self
                .tables()?
                .consensus_message_processed
                .contains_key(key)?)
    }

    pub fn check_consensus_messages_processed(
        &self,
        keys: impl Iterator<Item = SequencedConsensusTransactionKey>,
    ) -> IotaResult<Vec<bool>> {
        let keys = keys.collect::<Vec<_>>();

        let consensus_quarantine = self.consensus_quarantine.read();
        let tables = self.tables()?;

        Ok(do_fallback_lookup(
            &keys,
            |key| {
                if consensus_quarantine.is_consensus_message_processed(key) {
                    CacheResult::Hit(true)
                } else {
                    CacheResult::Miss
                }
            },
            |keys| {
                tables
                    .consensus_message_processed
                    .multi_contains_keys(keys)
                    .expect("db error")
            },
        ))
    }

    /// Notifies the epoch store that the specified consensus messages have been
    /// processed.
    pub async fn consensus_messages_processed_notify(
        &self,
        keys: Vec<SequencedConsensusTransactionKey>,
    ) -> Result<(), IotaError> {
        let registrations = self.consensus_notify_read.register_all(&keys);

        let unprocessed_keys_registrations = registrations
            .into_iter()
            .zip(self.check_consensus_messages_processed(keys.into_iter())?)
            .filter(|(_, processed)| !processed)
            .map(|(registration, _)| registration);

        join_all(unprocessed_keys_registrations).await;
        Ok(())
    }

    /// Get notified when transactions get executed as part of a checkpoint
    /// execution.
    pub async fn transactions_executed_in_checkpoint_notify(
        &self,
        digests: Vec<TransactionDigest>,
    ) -> Result<(), IotaError> {
        let registrations = self
            .executed_transactions_to_checkpoint_notify_read
            .register_all(&digests);

        let unprocessed_keys_registrations = registrations
            .into_iter()
            .zip(self.transactions_executed_in_checkpoint(digests.into_iter())?)
            .filter(|(_, processed)| !*processed)
            .map(|(registration, _)| registration);

        join_all(unprocessed_keys_registrations).await;
        Ok(())
    }

    /// Wait for the given transactions to be included in a checkpoint, with a
    /// timeout.
    ///
    /// Returns a vec parallel to `digests` with `Some((seq, timestamp_ms))` for
    /// each transaction that was checkpointed within the timeout, and `None`
    /// for any that were not.
    ///
    /// For transactions not yet checkpointed, the `(seq, timestamp_ms)` comes
    /// directly from the notification. For transactions already in the DB,
    /// the seq comes from the DB table and `get_timestamp` is called to
    /// resolve the timestamp for each unique checkpoint.
    pub async fn wait_for_transactions_in_checkpoint_with_timeout(
        &self,
        digests: &[TransactionDigest],
        timeout: std::time::Duration,
        mut get_timestamp: impl FnMut(CheckpointSequenceNumber) -> u64,
    ) -> IotaResult<Vec<Option<(CheckpointSequenceNumber, u64)>>> {
        // First register for notifications and read the DB in afterwards, to avoid a
        // race where a transaction gets checkpointed after we read the DB but
        // before we register for notifications.
        let registrations = self
            .executed_transactions_to_checkpoint_notify_read
            .register_all(digests);

        // Now read the DB to see if any of the transactions were already checkpointed
        // before we registered. For any that were, we can resolve the timestamp
        // immediately via the callback. For any that weren't, we will wait for the
        // notification to fire, which guarantees that the timestamp is included.
        let already_checkpointed: Vec<Option<CheckpointSequenceNumber>> = self
            .tables()?
            .executed_transactions_to_checkpoint
            .multi_get(digests)?;

        let mut results: Vec<Option<(CheckpointSequenceNumber, u64)>> = vec![None; digests.len()];
        let mut pending = Vec::new();

        for (i, (registration, existing)) in registrations
            .into_iter()
            .zip(already_checkpointed)
            .enumerate()
        {
            if let Some(seq) = existing {
                // Transaction was already checkpointed before we started waiting.
                // The notification has already fired so the registration won't
                // resolve. Resolve the timestamp via the callback.
                results[i] = Some((seq, get_timestamp(seq)));
            } else {
                pending.push((i, registration));
            }
        }

        // Await pending notifications concurrently. Collect results as they
        // arrive until the deadline.
        if !pending.is_empty() {
            let deadline = tokio::time::sleep(timeout);
            tokio::pin!(deadline);

            let mut in_flight: FuturesUnordered<_> = pending
                .into_iter()
                .map(|(i, reg)| async move { (i, reg.await) })
                .collect();

            // Drain notifications until either every pending registration has
            // resolved or the deadline expires.
            //
            // `biased;` polls branches in source order, so a notification that
            // is already ready always wins over a deadline that fires in the
            // same poll — we'd rather report inclusion than time out at the
            // boundary.
            //
            // We match `Some`/`None` explicitly instead of using `else => break`
            // because `else` only fires when *all* named branches are disabled.
            // With `Some(...) = in_flight.next()` and a still-pending `deadline`,
            // a `Ready(None)` from an empty `in_flight` disables only that one
            // branch — the loop would then park on `deadline` and wait the full
            // timeout even though every notification had already resolved.
            loop {
                tokio::select! {
                    biased;
                    next_result = in_flight.next() => {
                        match next_result {
                            Some((i, seq_and_ts)) => results[i] = Some(seq_and_ts),
                            // All pending registrations resolved before the deadline.
                            None => break,
                        }
                    }
                    () = &mut deadline => break,
                }
            }
        }

        Ok(results)
    }

    pub fn has_sent_end_of_publish(&self, authority: &AuthorityName) -> IotaResult<bool> {
        Ok(self
            .end_of_publish
            .try_lock()
            .expect("No contention on end_of_publish lock")
            .contains_key(authority))
    }

    // Converts transaction keys to digests, waiting for digests to become available
    // for any non-digest keys.
    pub async fn notify_read_tx_key_to_digest(
        &self,
        keys: &[TransactionKey],
    ) -> IotaResult<Vec<TransactionDigest>> {
        let non_digest_keys: Vec<_> = keys
            .iter()
            .filter_map(|key| {
                if matches!(key, TransactionKey::Digest(_)) {
                    None
                } else {
                    Some(*key)
                }
            })
            .collect();

        let registrations = self
            .executed_digests_notify_read
            .register_all(&non_digest_keys);
        let executed_digests = self
            .tables()?
            .transaction_key_to_digest
            .multi_get(&non_digest_keys)?;
        let futures = executed_digests
            .into_iter()
            .zip(registrations)
            .map(|(d, r)| match d {
                // Note that Some() clause also drops registration that is already fulfilled
                Some(ready) => Either::Left(futures::future::ready(ready)),
                None => Either::Right(r),
            });
        let mut results = VecDeque::from(join_all(futures).await);

        Ok(keys
            .iter()
            .map(|key| {
                if let TransactionKey::Digest(digest) = key {
                    *digest
                } else {
                    results
                        .pop_front()
                        .expect("number of returned results should match number of non-digest keys")
                }
            })
            .collect())
    }

    /// Note: caller usually need to call consensus_message_processed_notify
    /// before this call
    ///
    /// Does not remove the signatures; `process_constructed_checkpoint` drops
    /// them once the checkpoints that contain the transactions are built.
    pub fn user_signatures_for_checkpoint(
        &self,
        transactions: &[VerifiedTransaction],
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Vec<UserSignature>>> {
        assert_eq!(transactions.len(), digests.len());

        let signatures: Vec<_> = {
            let user_sigs = self
                .consensus_output_cache
                .user_signatures_for_checkpoints
                .lock();
            digests.iter().map(|d| user_sigs.get(d).cloned()).collect()
        };

        let mut result = Vec::with_capacity(digests.len());
        for (signatures, transaction) in signatures.into_iter().zip(transactions.iter()) {
            let signatures = if let Some(signatures) = signatures {
                signatures.to_vec()
            } else if matches!(
                transaction.inner().transaction().kind(),
                TransactionKind::RandomnessStateUpdate(_)
            ) {
                // RandomnessStateUpdate transactions don't go through consensus, but
                // have system-generated signatures that are guaranteed to be the same,
                // so we can just pull it from the transaction.
                transaction.signatures().to_vec()
            } else {
                return Err(IotaError::from(
                    format!(
                        "Can not find user signature for checkpoint for transaction {:?}",
                        transaction.key()
                    )
                    .as_str(),
                ));
            };
            result.push(signatures);
        }
        Ok(result)
    }

    /// Drops all user signatures kept for the checkpoint builder. Call once
    /// the checkpoint builder of this epoch has stopped.
    pub(crate) fn clear_user_signatures_for_checkpoints(&self) {
        let removed = std::mem::take(
            &mut *self
                .consensus_output_cache
                .user_signatures_for_checkpoints
                .lock(),
        );
        drop(removed);
    }

    pub fn clear_override_protocol_upgrade_buffer_stake(&self) -> IotaResult {
        warn!(
            epoch = ?self.epoch(),
            "clearing buffer_stake_for_protocol_upgrade_bps override"
        );
        self.tables()?
            .override_protocol_upgrade_buffer_stake
            .remove(&OVERRIDE_PROTOCOL_UPGRADE_BUFFER_STAKE_INDEX)?;
        self.update_buffer_stake_metric();
        Ok(())
    }

    pub fn set_override_protocol_upgrade_buffer_stake(&self, new_stake_bps: u64) -> IotaResult {
        warn!(
            ?new_stake_bps,
            epoch = ?self.epoch(),
            "storing buffer_stake_for_protocol_upgrade_bps override"
        );
        self.tables()?
            .override_protocol_upgrade_buffer_stake
            .insert(
                &OVERRIDE_PROTOCOL_UPGRADE_BUFFER_STAKE_INDEX,
                &new_stake_bps,
            )?;
        self.update_buffer_stake_metric();
        Ok(())
    }

    fn update_buffer_stake_metric(&self) {
        self.metrics
            .effective_buffer_stake
            .set(self.get_effective_buffer_stake_bps() as i64);
    }

    pub fn get_effective_buffer_stake_bps(&self) -> u64 {
        self.tables()
            .expect("epoch initialization should have finished")
            .override_protocol_upgrade_buffer_stake
            .get(&OVERRIDE_PROTOCOL_UPGRADE_BUFFER_STAKE_INDEX)
            .expect("force_protocol_upgrade read cannot fail")
            .tap_some(|b| warn!("using overridden buffer stake value of {}", b))
            .unwrap_or_else(|| {
                self.protocol_config()
                    .buffer_stake_for_protocol_upgrade_bps()
            })
    }

    /// Record most recently advertised capabilities of all authorities
    pub fn record_capabilities_v1(&self, capabilities: &AuthorityCapabilitiesV1) -> IotaResult {
        info!("received capabilities v1 {capabilities:?}");
        let authority = &capabilities.authority;
        let tables = self.tables()?;

        // Read-compare-write pattern assumes we are only called from the consensus
        // handler task.
        if let Some(cap) = tables.authority_capabilities_v1.get(authority)? {
            if cap.generation >= capabilities.generation {
                debug!(
                    "ignoring new capabilities {:?} in favor of previous capabilities {:?}",
                    capabilities, cap
                );
                return Ok(());
            }
        }
        tables
            .authority_capabilities_v1
            .insert(authority, capabilities)?;
        Ok(())
    }

    pub fn get_capabilities_v1(&self) -> IotaResult<Vec<AuthorityCapabilitiesV1>> {
        Ok(self
            .tables()?
            .authority_capabilities_v1
            .safe_iter()
            .map(|item| item.map(|(_, v)| v))
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// Loads the current overload notifications keyed by authority. Served from
    /// the consensus quarantine's in-memory cache of the persisted
    /// `authority_overload_notifications` table, with every queued
    /// (processed-but-not-yet-flushed) `ConsensusCommitOutput`'s notifications
    /// overlaid on top.
    pub(crate) fn load_overload_notifications(&self) -> IotaResult<HashMap<AuthorityName, u8>> {
        Ok(self
            .consensus_quarantine
            .read()
            .current_overload_notifications())
    }

    /// Returns the load shedding percentage `authority` last broadcasted or 0
    /// if it has not sent a notification this epoch.
    pub fn load_overload_notification(&self, authority: &AuthorityName) -> IotaResult<u8> {
        Ok(self
            .load_overload_notifications()?
            .get(authority)
            .copied()
            .unwrap_or(0))
    }

    /// Computes the stake-weighted 2f+1 percentile of load shedding percentages
    /// received via OverloadNotificationV1 consensus transactions. Authorities
    /// that have not sent a notification are assumed to have a percentage of 0.
    pub fn get_quorum_load_shedding_percentage(&self) -> IotaResult<u8> {
        let notifications = self.load_overload_notifications()?;
        Ok(self.compute_quorum_load_shedding_percentage(&notifications))
    }

    /// Computes the stake-weighted 2f+1 percentile from an in-memory
    /// notifications map. Used both by `get_quorum_load_shedding_percentage`
    /// and by the consensus commit pre-pass that overlays in-batch
    /// `OverloadNotificationV1` entries on top of the persisted state.
    pub(crate) fn compute_quorum_load_shedding_percentage(
        &self,
        notifications: &HashMap<AuthorityName, u8>,
    ) -> u8 {
        let committee = self.committee();

        // Build a vec of (percentage, stake) for every committee member.
        // Default to 0% for authorities that haven't reported.
        let mut weighted_values: Vec<(u8, StakeUnit)> = committee
            .members()
            .map(|(authority, stake)| {
                let percentage = notifications.get(authority).copied().unwrap_or(0);
                (percentage, *stake)
            })
            .collect();

        // Sort ascending by percentage.
        weighted_values.sort_by_key(|(percentage, _)| *percentage);

        // Walk from lowest to highest, accumulating stake. The value where
        // cumulative stake first reaches the quorum threshold (2f+1) is the result.
        let quorum_threshold = committee.quorum_threshold();
        let mut accumulated_stake: StakeUnit = 0;

        for (percentage, stake) in weighted_values {
            accumulated_stake += stake;
            if accumulated_stake >= quorum_threshold {
                return percentage;
            }
        }

        // Unreachable with a valid committee (total stake >= quorum threshold),
        // but return 0 as a safe fallback.
        0
    }

    /// Loads the current deny rule proposals keyed by authority: the
    /// quarantine's in-memory cache of the persisted `deny_rule_proposals`
    /// table with every queued (processed-but-not-yet-flushed) commit's
    /// proposals overlaid on top.
    #[cfg(test)]
    pub(crate) fn load_deny_rule_proposals(
        &self,
    ) -> IotaResult<BTreeMap<AuthorityName, TransactionDenyRuleProposal>> {
        Ok(self
            .consensus_quarantine
            .read()
            .current_deny_rule_proposals())
    }

    /// The proposal recorded from `authority` this epoch, if any.
    pub fn recorded_deny_rule_proposal(
        &self,
        authority: &AuthorityName,
    ) -> Option<TransactionDenyRuleProposal> {
        self.consensus_quarantine
            .read()
            .current_deny_rule_proposals()
            .remove(authority)
    }

    /// The total stake of committee members with a recorded deny rule
    /// proposal this epoch, empty proposals included. Every committee member
    /// announces its configuration each epoch, so this converges towards the
    /// full committee stake as announcements arrive.
    pub fn announced_deny_rule_stake(&self) -> StakeUnit {
        Self::announced_stake(
            &self
                .consensus_quarantine
                .read()
                .current_deny_rule_proposals(),
            self.committee(),
        )
    }

    /// The total committee stake behind the given proposals.
    fn announced_stake(
        proposals: &BTreeMap<AuthorityName, TransactionDenyRuleProposal>,
        committee: &Committee,
    ) -> StakeUnit {
        proposals
            .keys()
            .map(|authority| committee.weight(authority))
            .sum()
    }

    /// Whether `proposal` is newer than the recorded proposal (if any) from
    /// the same authority and should therefore be recorded.
    pub fn should_record_deny_rule_proposal(&self, proposal: &TransactionDenyRuleProposal) -> bool {
        !self
            .consensus_quarantine
            .read()
            .deny_rule_proposal_generation(&proposal.authority)
            .is_some_and(|generation| generation >= proposal.generation)
    }

    /// Returns the active deny rule set: the union of the mirrored on-chain
    /// state and the aggregate of the recorded proposals.
    pub fn get_active_transaction_deny_rules(&self) -> Arc<DenyRuleSet> {
        self.active_transaction_deny_rules.load_full()
    }

    /// Returns the state the scheduled deny-rule updates bring the
    /// `TransactionDenyRules` object to.
    pub fn get_mirrored_transaction_deny_rules(&self) -> Arc<DenyRuleSet> {
        self.mirrored_transaction_deny_rules.load_full()
    }

    /// Metrics shared by the epoch stores of all epochs.
    pub fn epoch_metrics(&self) -> &Arc<EpochMetrics> {
        &self.metrics
    }

    /// The mirrored deny-rule state to start from when the epoch store
    /// opens: a persisted row (mid-epoch restart) wins over the epoch-start
    /// seed. A fresh epoch persists the seed immediately when the object
    /// exists, so a row absent although commits have flushed is a lost row,
    /// and the node fails rather than derive updates its peers do not.
    fn initial_deny_rule_mirror(
        tables: &AuthorityEpochTables,
        epoch_start_configuration: &EpochStartConfiguration,
    ) -> IotaResult<DenyRuleSet> {
        if let Some(row) = tables.deny_rule_mirror.get(&())? {
            return Ok(row);
        }
        let Some(seed) = epoch_start_configuration.transaction_deny_rules_state() else {
            return Ok(DenyRuleSet::default());
        };
        if tables
            .last_consensus_stats
            .get(&LAST_CONSENSUS_STATS_ADDR)?
            .is_some()
        {
            fatal!(
                "deny_rule_mirror row is missing although commits have flushed — the epoch \
                 database is corrupted; restore or state-sync before rejoining"
            );
        }
        tables.deny_rule_mirror.insert(&(), seed)?;
        Ok(seed.clone())
    }

    /// Recomputes the active deny rule set from the current proposals and
    /// swaps it in. Returns true when the active set changed. Production
    /// recomputes through `ConsensusOutputQuarantine::push_consensus_output`;
    /// this is a test shortcut.
    #[cfg(test)]
    pub fn update_active_transaction_deny_rules(&self) -> IotaResult<bool> {
        let proposals = self.load_deny_rule_proposals()?;
        Ok(self.store_active_transaction_deny_rules(&proposals))
    }

    /// Derives the active set from `proposals` and swaps it in when changed.
    /// Called from `ConsensusOutputQuarantine::push_consensus_output` for
    /// every commit that records proposals.
    fn store_active_transaction_deny_rules(
        &self,
        proposals: &BTreeMap<AuthorityName, TransactionDenyRuleProposal>,
    ) -> bool {
        let rules = union_deny_rule_sets(
            Self::compute_active_transaction_deny_rules(proposals, self.committee()),
            &self.mirrored_transaction_deny_rules.load(),
        );
        if **self.active_transaction_deny_rules.load() == rules {
            return false;
        }
        info!(
            denied_addresses = rules.denied_addresses.len(),
            denied_objects = rules.denied_objects.len(),
            denied_packages = rules.denied_packages.len(),
            package_publish_disabled = rules.package_publish_disabled,
            package_upgrade_disabled = rules.package_upgrade_disabled,
            shared_object_disabled = rules.shared_object_disabled,
            user_transaction_disabled = rules.user_transaction_disabled,
            receiving_objects_disabled = rules.receiving_objects_disabled,
            move_authenticator_disabled = rules.move_authenticator_disabled,
            "active transaction deny rules changed"
        );
        self.active_transaction_deny_rules.store(Arc::new(rules));
        true
    }

    /// Computes the stake-weighted aggregate of the given deny rule proposals:
    /// a deny list entry is active with f+1 supporting stake, a kill switch
    /// with 2f+1. Pure function of the proposals and committee, so every
    /// validator derives the same set from the same consensus state.
    pub(crate) fn compute_active_transaction_deny_rules(
        proposals: &BTreeMap<AuthorityName, TransactionDenyRuleProposal>,
        committee: &Committee,
    ) -> DenyRuleSet {
        let mut address_stakes: BTreeMap<Address, StakeUnit> = BTreeMap::new();
        let mut object_stakes: BTreeMap<ObjectId, StakeUnit> = BTreeMap::new();
        let mut package_stakes: BTreeMap<ObjectId, StakeUnit> = BTreeMap::new();

        for (authority, proposal) in proposals {
            // Non-members weigh 0, so stale proposals cannot contribute.
            let stake = committee.weight(authority);
            let rules = &proposal.proposed_rules;
            for address in &rules.denied_addresses {
                *address_stakes.entry(*address).or_default() += stake;
            }
            for object in &rules.denied_objects {
                *object_stakes.entry(*object).or_default() += stake;
            }
            for package in &rules.denied_packages {
                *package_stakes.entry(*package).or_default() += stake;
            }
        }

        fn activated<T: Ord>(stakes: BTreeMap<T, StakeUnit>, threshold: StakeUnit) -> BTreeSet<T> {
            stakes
                .into_iter()
                .filter(|(_, stake)| *stake >= threshold)
                .map(|(entry, _)| entry)
                .collect()
        }

        let validity_threshold = committee.validity_threshold();
        let quorum_threshold = committee.quorum_threshold();
        let switch_active = |enabled: fn(&DenyRuleSet) -> bool| {
            proposals
                .iter()
                .filter(|(_, proposal)| enabled(&proposal.proposed_rules))
                .map(|(authority, _)| committee.weight(authority))
                .sum::<StakeUnit>()
                >= quorum_threshold
        };
        DenyRuleSet {
            denied_addresses: activated(address_stakes, validity_threshold),
            denied_objects: activated(object_stakes, validity_threshold),
            denied_packages: activated(package_stakes, validity_threshold),
            package_publish_disabled: switch_active(|rules| rules.package_publish_disabled),
            package_upgrade_disabled: switch_active(|rules| rules.package_upgrade_disabled),
            shared_object_disabled: switch_active(|rules| rules.shared_object_disabled),
            user_transaction_disabled: switch_active(|rules| rules.user_transaction_disabled),
            receiving_objects_disabled: switch_active(|rules| rules.receiving_objects_disabled),
            move_authenticator_disabled: switch_active(|rules| rules.move_authenticator_disabled),
        }
    }

    /// Computes the part of `mirror` that may leave the object: a deny list
    /// entry once 2f+1 stake has announced a proposal without it, a kill
    /// switch once f+1 stake has. Past that much explicit non-support the
    /// entry or switch cannot reach its activation threshold whatever the
    /// validators still to announce propose, so none of them can reactivate
    /// it. Stake that has not announced counts neither way. Pure, like
    /// `compute_active_transaction_deny_rules`.
    pub(crate) fn compute_removable_transaction_deny_rules(
        proposals: &BTreeMap<AuthorityName, TransactionDenyRuleProposal>,
        committee: &Committee,
        mirror: &DenyRuleSet,
    ) -> DenyRuleSet {
        let announced = Self::announced_stake(proposals, committee);
        let mut address_stakes: BTreeMap<Address, StakeUnit> = BTreeMap::new();
        let mut object_stakes: BTreeMap<ObjectId, StakeUnit> = BTreeMap::new();
        let mut package_stakes: BTreeMap<ObjectId, StakeUnit> = BTreeMap::new();

        for (authority, proposal) in proposals {
            let stake = committee.weight(authority);
            let rules = &proposal.proposed_rules;
            for address in rules
                .denied_addresses
                .intersection(&mirror.denied_addresses)
            {
                *address_stakes.entry(*address).or_default() += stake;
            }
            for object in rules.denied_objects.intersection(&mirror.denied_objects) {
                *object_stakes.entry(*object).or_default() += stake;
            }
            for package in rules.denied_packages.intersection(&mirror.denied_packages) {
                *package_stakes.entry(*package).or_default() += stake;
            }
        }

        fn removable<T: Ord + Copy>(
            entries: &BTreeSet<T>,
            stakes: BTreeMap<T, StakeUnit>,
            announced: StakeUnit,
            threshold: StakeUnit,
        ) -> BTreeSet<T> {
            entries
                .iter()
                .filter(|entry| announced - stakes.get(entry).copied().unwrap_or(0) >= threshold)
                .copied()
                .collect()
        }

        let validity_threshold = committee.validity_threshold();
        let quorum_threshold = committee.quorum_threshold();
        let switch_removable = |mirror_switch: bool, enabled: fn(&DenyRuleSet) -> bool| {
            let supporting = proposals
                .iter()
                .filter(|(_, proposal)| enabled(&proposal.proposed_rules))
                .map(|(authority, _)| committee.weight(authority))
                .sum::<StakeUnit>();
            mirror_switch && announced - supporting >= validity_threshold
        };
        DenyRuleSet {
            denied_addresses: removable(
                &mirror.denied_addresses,
                address_stakes,
                announced,
                quorum_threshold,
            ),
            denied_objects: removable(
                &mirror.denied_objects,
                object_stakes,
                announced,
                quorum_threshold,
            ),
            denied_packages: removable(
                &mirror.denied_packages,
                package_stakes,
                announced,
                quorum_threshold,
            ),
            package_publish_disabled: switch_removable(mirror.package_publish_disabled, |rules| {
                rules.package_publish_disabled
            }),
            package_upgrade_disabled: switch_removable(mirror.package_upgrade_disabled, |rules| {
                rules.package_upgrade_disabled
            }),
            shared_object_disabled: switch_removable(mirror.shared_object_disabled, |rules| {
                rules.shared_object_disabled
            }),
            user_transaction_disabled: switch_removable(
                mirror.user_transaction_disabled,
                |rules| rules.user_transaction_disabled,
            ),
            receiving_objects_disabled: switch_removable(
                mirror.receiving_objects_disabled,
                |rules| rules.receiving_objects_disabled,
            ),
            move_authenticator_disabled: switch_removable(
                mirror.move_authenticator_disabled,
                |rules| rules.move_authenticator_disabled,
            ),
        }
    }

    pub fn get_quarantined_owned_object_lock(
        &self,
        obj_ref: &ObjectReference,
    ) -> Option<LockDetails> {
        self.consensus_quarantine
            .read()
            .get_owned_object_lock(obj_ref)
    }

    pub(crate) fn get_randomness_last_round_timestamp(
        &self,
    ) -> IotaResult<Option<CheckpointTimestamp>> {
        if let Some(ts) = self
            .consensus_quarantine
            .read()
            .get_randomness_last_round_timestamp()
        {
            Ok(Some(ts))
        } else {
            Ok(self
                .tables()?
                .randomness_last_round_timestamp
                .get(&SINGLETON_KEY)?)
        }
    }

    /// The round of the most recent commit that generated randomness in this
    /// epoch, among the commits processed before the current one. `None` in
    /// an epoch without
    /// `max_deferral_rounds_for_congestion_control_for_randomness`, where the
    /// round is not kept.
    pub(crate) fn get_randomness_last_commit_round(&self) -> IotaResult<Option<CommitRound>> {
        if self
            .protocol_config()
            .max_deferral_rounds_for_congestion_control_for_randomness_as_option()
            .is_none()
        {
            return Ok(None);
        }
        if let Some(round) = self
            .consensus_quarantine
            .read()
            .get_randomness_last_commit_round()
        {
            Ok(Some(round))
        } else {
            Ok(self
                .tables()?
                .randomness_last_commit_round
                .get(&SINGLETON_KEY)?)
        }
    }

    #[cfg(test)]
    pub fn test_insert_user_signature(
        &self,
        digest: TransactionDigest,
        signatures: Vec<UserSignature>,
    ) {
        self.consensus_output_cache
            .user_signatures_for_checkpoints
            .lock()
            .insert(digest, signatures.into());
        // Match the key the checkpoint builder waits on: in the P-COOL flow
        // user transactions are submitted as UserTransaction, not as
        // Certificate.
        let key = if self.protocol_config().enable_pcool_flow() {
            ConsensusTransactionKey::UserTransaction(digest)
        } else {
            ConsensusTransactionKey::Certificate(digest)
        };
        let key = SequencedConsensusTransactionKey::External(key);

        let mut output = ConsensusCommitOutput::default();
        output.record_consensus_message_processed(key.clone());
        output.set_default_commit_stats_for_testing();
        self.consensus_quarantine
            .write()
            .push_consensus_output(output, self)
            .expect("push_consensus_output should not fail");
        self.consensus_notify_read.notify(&key, &());
    }

    /// The final validator scores of each commit still in the consensus
    /// quarantine, oldest first.
    #[cfg(test)]
    pub(crate) fn queued_final_validator_scores_for_tests(&self) -> Vec<Option<Vec<u64>>> {
        self.consensus_quarantine
            .read()
            .queued_final_validator_scores_for_test()
    }

    #[cfg(test)]
    pub(crate) fn push_consensus_output_for_tests(&self, output: ConsensusCommitOutput) {
        self.consensus_quarantine
            .write()
            .push_consensus_output(output, self)
            .expect("push_consensus_output should not fail");
    }

    /// Advances the quarantine's in-memory overload-notification cache, as the
    /// commit flush loop does for a real commit. Tests that write the
    /// `authority_overload_notifications` table directly (bypassing the flush
    /// loop) must call this to keep the cache consistent with the table.
    #[cfg(test)]
    pub(crate) fn apply_overload_notification_to_cache_for_test(
        &self,
        authority: AuthorityName,
        percentage: u8,
    ) {
        self.consensus_quarantine
            .write()
            .apply_cached_overload_notification_for_test(authority, percentage);
    }

    /// Advances the quarantine's in-memory deny-rule-proposal cache, as the
    /// commit flush loop does for a real commit. See
    /// `apply_overload_notification_to_cache_for_test`.
    #[cfg(test)]
    pub(crate) fn apply_deny_rule_proposal_to_cache_for_test(
        &self,
        proposal: TransactionDenyRuleProposal,
    ) {
        self.consensus_quarantine
            .write()
            .apply_cached_deny_rule_proposal_for_test(proposal);
    }

    fn process_user_signatures<'a>(
        &self,
        transactions: impl Iterator<Item = &'a SchedulableAttestedTransaction>,
    ) {
        let sigs: Vec<_> = transactions
            .filter_map(|schedulable| match schedulable {
                Schedulable::Transaction(transaction) => {
                    Some((*transaction.digest(), Arc::from(transaction.signatures())))
                }
                Schedulable::RandomnessStateUpdate(_, _) => None,
            })
            .collect();

        let mut user_sigs = self
            .consensus_output_cache
            .user_signatures_for_checkpoints
            .lock();

        user_sigs.reserve(sigs.len());
        for (digest, sigs) in sigs {
            // User signatures are written in the same batch as consensus transaction
            // processed flag, which means we won't attempt to insert this twice
            // for the same tx digest
            assert!(
                user_sigs.insert(digest, sigs).is_none(),
                "duplicate user signatures for transaction digest: {digest}"
            );
        }
    }

    pub fn get_reconfig_state_read_lock_guard(&self) -> RwLockReadGuard<'_, ReconfigState> {
        self.reconfig_state_mem.read()
    }

    pub fn get_reconfig_state_write_lock_guard(&self) -> RwLockWriteGuard<'_, ReconfigState> {
        self.reconfig_state_mem.write()
    }

    pub fn close_user_certs(&self, mut lock_guard: RwLockWriteGuard<'_, ReconfigState>) {
        lock_guard.close_user_certs();
        self.store_reconfig_state(&lock_guard)
            .expect("Updating reconfig state cannot fail");

        // Set epoch_close_time for metric purpose.
        let mut epoch_close_time = self.epoch_close_time.write();
        if epoch_close_time.is_none() {
            // Only update it the first time epoch is closed.
            *epoch_close_time = Some(Instant::now());

            self.user_certs_closed_notify
                .notify()
                .expect("user_certs_closed_notify called twice on same epoch store");
        }
    }

    pub async fn user_certs_closed_notify(&self) {
        self.user_certs_closed_notify.wait().await
    }

    /// Notify epoch is terminated, can only be called once on epoch store
    pub async fn epoch_terminated(&self) {
        // Signal all in-flight tasks that epoch has ended.
        self.epoch_alive_token.cancel();
        // This `write` acts as a barrier - it waits for futures executing in
        // `within_alive_epoch` to terminate before we can continue here
        debug!("Epoch terminated - waiting for pending tasks to complete");
        *self.epoch_alive.write().await = false;
        debug!("All pending epoch tasks completed");
    }

    /// Whether [`Self::epoch_terminated`] has been called.
    pub fn is_epoch_terminated(&self) -> bool {
        self.epoch_alive_token.is_cancelled()
    }

    /// Waits for the notification about epoch termination
    pub async fn wait_epoch_terminated(&self) {
        self.epoch_alive_token.cancelled().await
    }

    /// This function executes given future until epoch_terminated is called
    /// If future finishes before epoch_terminated is called, future result is
    /// returned If epoch_terminated is called before future is resolved,
    /// `IotaError::EpochEnded` is returned
    ///
    /// In addition to the early termination guarantee, this function also
    /// prevents epoch_terminated() if future is being executed.
    pub async fn within_alive_epoch<F: Future + Send>(&self, f: F) -> IotaResult<F::Output> {
        // This guard is kept in the future until it resolves, preventing
        // `epoch_terminated` to acquire a write lock
        let guard = self.epoch_alive.read().await;
        if !*guard {
            return Err(IotaError::EpochEnded(self.epoch()));
        }
        // The hot path here -- epoch is alive, future resolves first -- is now a
        // single atomic load inside CancellationToken's `cancelled()` future,
        // instead of mutex + Arc clone + two `.boxed()` heap allocations per call.
        tokio::select! {
            _ = self.epoch_alive_token.cancelled() => Err(IotaError::EpochEnded(self.epoch())),
            result = f => Ok(result),
        }
    }

    #[instrument(level = "trace", skip_all)]
    pub fn verify_transaction(&self, tx: TransactionEnvelope) -> IotaResult<VerifiedTransaction> {
        self.signature_verifier
            .verify_tx(tx.data())
            .map(|_| VerifiedTransaction::new_from_verified(tx))
    }

    #[instrument(level = "trace", skip_all)]
    pub fn verify_authority_capabilities(
        &self,
        authority_capabilities: SignedAuthorityCapabilitiesV1,
    ) -> IotaResult<VerifiedAuthorityCapabilitiesV1> {
        self.signature_verifier
            .verify_authority_capabilities(&authority_capabilities)
            .map(|_| VerifiedAuthorityCapabilitiesV1::new_from_verified(authority_capabilities))
    }

    /// Checks a sequenced consensus transaction before its commit is processed.
    /// Returns `None` if the transaction must be skipped, so it is not passed
    /// to `process_consensus_transactions_and_commit_boundary`, and logs the
    /// reason.
    ///
    /// Must be called for the transactions of a commit in consensus order,
    /// after all earlier commits were processed. The result may depend on the
    /// state left by earlier commits, but not on other transactions of the
    /// same commit. Within a commit, a transaction is skipped as a duplicate
    /// of an earlier one with the same key that passed this check.
    pub(crate) fn verify_consensus_transaction(
        &self,
        transaction: SequencedConsensusTransaction,
        skipped_consensus_txns: &IntCounter,
    ) -> Option<VerifiedSequencedConsensusTransaction> {
        let _scope = monitored_scope("VerifyConsensusTransaction");
        if self
            .is_consensus_message_processed(&transaction.transaction.key())
            .expect("Storage error")
        {
            trace!(
                consensus_index=?transaction.consensus_index.transaction_index,
                tracking_id=?transaction.transaction.get_tracking_id(),
                "handle_consensus_transaction UserTransaction [skip]",
            );
            skipped_consensus_txns.inc();
            return None;
        }
        // A user transaction from an authority that has sent EndOfPublish must not be processed.
        // Drop it here, before its key enters the duplicate checks of this commit, so that it
        // cannot make a later transaction with the same key be skipped.
        if let Some(digest) = transaction.transaction.user_transaction_digest() {
            if self
                .protocol_config()
                .consensus_dedup_only_recorded_messages()
                && self
                    .has_sent_end_of_publish(&transaction.certificate_author)
                    .expect("the end-of-publish set is readable")
            {
                warn!(
                    "[Byzantine authority] Authority {:?} sent user transaction {:?} after it \
                     sent EndOfPublish message to consensus",
                    transaction.certificate_author.concise(),
                    digest,
                );
                // The copy is not recorded as processed, so the consensus
                // adapter that submitted it would hold its submit permit until
                // the epoch ends. Only this validator's adapter is told: another
                // author's copy can still be kept. Without the P-COOL flow the
                // adapter waits until the epoch ends, as for the other copies
                // ignored at the end of the epoch.
                if self.protocol_config().enable_pcool_flow()
                    && transaction.certificate_author == self.name
                {
                    self.dropped_tx_status_cache
                        .notify_dropped_copies(&[(digest, IotaError::ValidatorHaltedAtEpochEnd)]);
                }
                return None;
            }
        }
        // Signatures are verified as part of the consensus payload verification in
        // IotaTxValidator
        match &transaction.transaction {
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::CertifiedTransaction(_certificate),
                ..
            }) => {}
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::UserTransactionV1(user_transaction),
                ..
            }) => {
                if !self.protocol_config().enable_pcool_flow() {
                    debug!(
                        "Ignoring UserTransactionV1 {:?}: the P-COOL flow is disabled",
                        user_transaction.digest()
                    );
                    return None;
                }
                // Once the epoch no longer accepts consensus transactions, such
                // a transaction is ignored when scheduled, so it never
                // executes. Under the P-COOL flow it is skipped here instead:
                // kept at validation, it would hold its owned-object locks
                // until the epoch ends, and it would hide a later copy of the
                // same transaction in this commit. A transaction from an author
                // that sent EndOfPublish was already dropped above. A deferred
                // transaction is reloaded without passing through here, so it
                // stays eligible.
                if self.protocol_config().enable_pcool_flow()
                    && !self
                        .get_reconfig_state_read_lock_guard()
                        .should_accept_consensus_certs()
                {
                    debug!(
                        "Ignoring UserTransactionV1 {:?}: the epoch no longer accepts consensus \
                         transactions",
                        user_transaction.digest()
                    );
                    // An ignored copy is not recorded as processed, so the
                    // consensus adapter that submitted it would hold its submit
                    // permit until the epoch ends. Only the adapter is told:
                    // another copy may still be kept.
                    self.dropped_tx_status_cache.notify_dropped_copies(&[(
                        *user_transaction.digest(),
                        IotaError::ValidatorHaltedAtEpochEnd,
                    )]);
                    return None;
                }
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::CheckpointSignature(data),
                ..
            }) => {
                if transaction.sender_authority() != data.summary.auth_sig().authority {
                    warn!(
                        "CheckpointSignature authority {} does not match its author from consensus {}",
                        data.summary.auth_sig().authority,
                        transaction.certificate_author_index
                    );
                    return None;
                }
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::EndOfPublish(authority),
                ..
            }) => {
                if &transaction.sender_authority() != authority {
                    warn!(
                        "EndOfPublish authority {} does not match its author from consensus {}",
                        authority, transaction.certificate_author_index
                    );
                    return None;
                }
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::MisbehaviorReport(report),
                ..
            }) => {
                if transaction.sender_authority() != report.authority {
                    warn!(
                        "MisbehaviorReport authority {} does not match its author from consensus {}",
                        report.authority, transaction.certificate_author_index
                    );
                    self.report_aggregator
                        .increment_invalid_reports_count(transaction.certificate_author_index);
                    return None;
                }
                if !self.protocol_config().calculate_validator_scores() {
                    warn!(
                        "Received misbehavior report from {:?} but validator scores are disabled, so the report is ignored",
                        report.authority.concise()
                    );
                    return None;
                }
                // Check validity of the report.
                if let Err(reason) = self.report_aggregator.validate_report(report) {
                    warn!(
                        "Received invalid misbehavior report from {:?}: {reason}",
                        report.authority.concise()
                    );
                    self.report_aggregator
                        .increment_invalid_reports_count(transaction.certificate_author_index);
                    return None;
                }
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind:
                    ConsensusTransactionKind::CapabilityNotificationV1(AuthorityCapabilitiesV1 {
                        authority,
                        ..
                    }),
                ..
            }) => {
                if transaction.sender_authority() != *authority {
                    warn!(
                        "CapabilityNotificationV1 authority {} does not match its author from consensus {}",
                        authority, transaction.certificate_author_index
                    );
                    return None;
                }
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::SignedCapabilityNotificationV1(_),
                ..
            }) => {
                // Signatures are verified as part of the consensus payload
                // verification in IotaTxValidator. We don't need to check the
                // sender_authority as it's correct that it's different from the
                // authority in the notification.
            }
            #[allow(deprecated)]
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::NewJWKFetchedDeprecated,
                ..
            }) => {
                // Deprecated: Authenticator state (JWK) is deprecated and
                // was never enabled. These consensus transaction kinds are retained
                // only for BCS enum variant compatibility.
                return None;
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::RandomnessDkgMessage(authority, _bytes),
                ..
            }) => {
                if transaction.sender_authority() != *authority {
                    warn!(
                        "RandomnessDkgMessage authority {} does not match its author from consensus {}",
                        authority, transaction.certificate_author_index
                    );
                    return None;
                }
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::RandomnessDkgConfirmation(authority, _bytes),
                ..
            }) => {
                if transaction.sender_authority() != *authority {
                    warn!(
                        "RandomnessDkgConfirmation authority {} does not match its author from consensus {}",
                        authority, transaction.certificate_author_index
                    );
                    return None;
                }
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::OverloadNotificationV1(authority, _, percentage),
                ..
            }) => {
                if !self.protocol_config().enable_pcool_flow() {
                    debug!(
                        "Ignoring OverloadNotificationV1 from {:?}: the P-COOL flow is disabled",
                        authority.concise()
                    );
                    return None;
                }
                if &transaction.sender_authority() != authority {
                    warn!(
                        "OverloadNotificationV1 authority {} does not match its author from consensus {}",
                        authority, transaction.certificate_author_index
                    );
                    return None;
                }
                if *percentage > 100 {
                    warn!(
                        "OverloadNotificationV1 from {:?} has invalid percentage {}",
                        authority.concise(),
                        percentage
                    );
                    return None;
                }
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::TransactionDenyRuleProposal(proposal),
                ..
            }) => {
                if !self.protocol_config().enable_pcool_flow() {
                    debug!(
                        "Ignoring TransactionDenyRuleProposal from {:?}: deny rule governance is disabled",
                        proposal.authority.concise()
                    );
                    return None;
                }
                if transaction.sender_authority() != proposal.authority {
                    warn!(
                        "TransactionDenyRuleProposal authority {} does not match its author from consensus {}",
                        proposal.authority, transaction.certificate_author_index
                    );
                    return None;
                }
            }
            SequencedConsensusTransactionKind::System(_) => {}
        }
        Some(VerifiedSequencedConsensusTransaction(transaction))
    }

    fn db_batch(&self) -> IotaResult<DBBatch> {
        Ok(self.tables()?.last_consensus_stats.batch())
    }

    #[cfg(test)]
    pub fn db_batch_for_test(&self) -> DBBatch {
        self.db_batch()
            .expect("test should not be write past end of epoch")
    }

    /// Processes one consensus commit. Returns the transactions to schedule,
    /// their assigned versions, and the keys of the consensus messages the
    /// commit recorded as processed, without the keys of system transactions
    /// it created. The keys are returned only with
    /// `consensus_dedup_only_recorded_messages` on; otherwise the list
    /// is empty.
    ///
    /// Returns `Err(AdvanceDkgError::RuntimeShutdown)` if runtime shutdown
    /// cancelled DKG message processing. The commit's output is then not
    /// persisted, and it is replayed after restart.
    #[instrument(level = "trace", skip_all)]
    pub(crate) async fn process_consensus_transactions_and_commit_boundary<
        C: CheckpointServiceNotify,
    >(
        self: &Arc<Self>,
        verified_transactions: Vec<VerifiedSequencedConsensusTransaction>,
        consensus_stats: &ExecutionIndicesWithStats,
        checkpoint_service: &Arc<C>,
        cache_reader: &dyn ObjectCacheRead,
        consensus_commit_info: &ConsensusCommitInfo,
        authority_metrics: &Arc<AuthorityMetrics>,
        authority_state: &AuthorityState,
    ) -> Result<
        (
            Vec<SchedulableAttestedTransaction>,
            AssignedTxAndVersions,
            Vec<SequencedConsensusTransactionKey>,
        ),
        AdvanceDkgError,
    > {
        let enable_pcool = self.protocol_config.enable_pcool_flow();
        // Only `process_consensus_transactions` below moves the reconfig state
        // to `RejectAllTx`, so this value holds until it runs. Only the P-COOL
        // flow reads it.
        let accepts_tx =
            enable_pcool && self.get_reconfig_state_read_lock_guard().should_accept_tx();

        // Validation reads rows produced at or below the horizon, so every
        // commit up to it must be fully executed before any input is read.
        // Only a node that keeps the handler object state advances the highest
        // fully executed commit. Commits after the final round make no
        // checkpoint and are never assigned, so the highest fully executed
        // commit cannot reach them. They admit no user transaction either, so
        // they do not wait.
        //
        // A commit that reserves a randomness round is fully executed only once
        // that round's randomness state update executes, which needs the
        // validators to exchange the round's partial signatures. So this wait
        // can last that long even on a validator whose execution keeps up.
        if self.pcool_bookkeeping_enabled && accepts_tx {
            let _scope = monitored_scope("ProcessConsensusCommit::WaitForHorizon");
            self.within_alive_epoch(self.wait_for_fully_executed_commit(horizon(
                &self.protocol_config,
                consensus_commit_info.index,
            )))
            .await?;
        }
        let mut phase_scope = monitored_scope("ProcessConsensusCommit::Prepare");

        // Split transactions into different types for processing.
        let mut system_transactions = Vec::with_capacity(verified_transactions.len());
        let mut current_commit_sequenced_consensus_transactions =
            Vec::with_capacity(verified_transactions.len());
        let mut current_commit_sequenced_randomness_transactions =
            Vec::with_capacity(verified_transactions.len());
        let mut end_of_publish_transactions = Vec::with_capacity(verified_transactions.len());

        // Post-consensus load shedding: compute the drop percentage once before
        // the loop so user transactions can be dropped inline during categorization.
        // `OverloadNotificationV1` transactions from this commit are layered on
        // top of the persisted notifications now to ensure immediate response to new
        // notifications which are not yet registered in persistent storage rather than
        // the previous round's values. The recorder call inside
        // `process_consensus_transactions` is gated by
        // `should_accept_consensus_certs`; this overlay mirrors that gate so
        // the overlaid set matches the set that will be flushed.
        let drop_percentage = if enable_pcool {
            let mut notifications = self.load_overload_notifications()?;
            if self
                .get_reconfig_state_read_lock_guard()
                .should_accept_consensus_certs()
            {
                for tx in &verified_transactions {
                    if let SequencedConsensusTransactionKind::External(ConsensusTransaction {
                        kind:
                            ConsensusTransactionKind::OverloadNotificationV1(authority, _, percentage),
                        ..
                    }) = &tx.0.transaction
                    {
                        notifications.insert(*authority, *percentage);
                    }
                }
            }
            self.compute_quorum_load_shedding_percentage(&notifications) as u32
        } else {
            0
        };
        authority_metrics
            .consensus_handler_load_shedding_percentage
            .set(drop_percentage as i64);
        let drop_seed = consensus_commit_info.round;

        // Transactions dropped by post-consensus load shedding in this commit.
        // Waiters are notified after the loop so the submitter's
        // `await_consensus_or_checkpoint` wait is woken and its
        // consensus-submission semaphore slot is released. The drops are not
        // recorded so a retry goes through consensus again; a status request
        // that arrives after this commit waits for the retry or its timeout.
        let mut load_shedding_dropped: Vec<(TransactionDigest, IotaError)> = Vec::new();
        for tx in verified_transactions {
            if tx.0.is_end_of_publish() {
                end_of_publish_transactions.push(tx);
            } else if tx.0.is_system() {
                system_transactions.push(tx);
            // In the P-COOL flow, randomness transactions are separated
            // later in the flow to preserve ordering in conflict resolution,
            // so they should be included with the regular transactions in the
            // else branch. The branch below is therefore reachable only
            // when `!enable_pcool`, in which case `drop_percentage == 0`
            // (load shedding is off) - hence no shedding check here, unlike
            // the else branch.
            } else if !enable_pcool && tx.0.is_user_tx_with_randomness() {
                current_commit_sequenced_randomness_transactions.push(tx);
            } else {
                // Only user-originated transactions are eligible for load shedding
                if drop_percentage > 0 {
                    if let Some(digest) = tx.0.transaction.user_transaction_digest() {
                        if should_reject_tx(drop_percentage, digest, drop_seed) {
                            authority_metrics
                                .consensus_handler_load_shedding_dropped_transactions
                                .inc();
                            load_shedding_dropped.push((
                                digest,
                                IotaError::ValidatorOverloadedRetryAfter {
                                    retry_after_secs: POST_CONSENSUS_LOAD_SHEDDING_RETRY_AFTER_SECS,
                                },
                            ));
                            continue;
                        }
                    }
                }
                current_commit_sequenced_consensus_transactions.push(tx);
            }
        }
        if !load_shedding_dropped.is_empty() {
            if self
                .protocol_config
                .consensus_dedup_only_recorded_messages()
            {
                self.dropped_tx_status_cache
                    .notify_without_recording(&load_shedding_dropped);
            } else {
                // Recorded so a retry is not submitted: the handler's cache
                // would skip it without notifying its submitter.
                self.dropped_tx_status_cache
                    .insert_and_notify(&load_shedding_dropped);
            }
        }

        let mut output =
            ConsensusCommitOutput::new(consensus_commit_info.round, consensus_commit_info.index);

        // Load transactions deferred from previous commits.
        let deferred_txs: Vec<(DeferralKey, Vec<DeferredTransaction>)> = self
            .load_deferred_transactions_for_up_to_consensus_round(
                &mut output,
                consensus_commit_info.round,
            )?
            .into_iter()
            .collect();
        let mut previously_deferred_tx_digests: PreviouslyDeferredTransactions = deferred_txs
            .iter()
            .flat_map(|(deferral_key, txs)| {
                txs.iter()
                    .map(|tx| match tx.transaction.0.transaction.key() {
                        SequencedConsensusTransactionKey::External(
                            ConsensusTransactionKey::Certificate(digest),
                        ) => (digest, (*deferral_key, tx.suggested_gas_price)),
                        SequencedConsensusTransactionKey::External(
                            ConsensusTransactionKey::UserTransaction(digest),
                        ) => (digest, (*deferral_key, tx.suggested_gas_price)),
                        _ => panic!("deferred transaction was not a user transaction or a certificate: {tx:?}"),
                    })
            })
            .collect();

        // sequenced_transactions and sequenced_randomness_transactions store all
        // transactions that will be sent to process_consensus_transactions. We
        // put deferred transactions at the beginning of the list before
        // PostConsensusTxReorder::reorder, so that for transactions with the same gas
        // price, deferred transactions will be placed earlier in the execution
        // queue.
        //
        // P-COOL flow: when enabled, the categorization loop above puts ALL
        // user transactions (including randomness) into
        // current_commit_sequenced_consensus_transactions to preserve consensus
        // DAG ordering during conflict resolution. The deferred-loading paths
        // below do the same. After validate_and_resolve_conflicts runs on the
        // combined list, we partition back into regular/randomness — unless the
        // combined congestion tracker schedules all transactions, in which
        // case the list stays combined and only the outputs are split.
        let total_user_tx_count = current_commit_sequenced_consensus_transactions.len()
            + current_commit_sequenced_randomness_transactions.len()
            + previously_deferred_tx_digests.len();
        let mut sequenced_transactions: Vec<VerifiedSequencedConsensusTransaction> =
            Vec::with_capacity(total_user_tx_count);
        let mut sequenced_randomness_transactions: Vec<VerifiedSequencedConsensusTransaction> =
            Vec::with_capacity(
                current_commit_sequenced_randomness_transactions.len()
                    + previously_deferred_tx_digests.len(),
            );

        let mut randomness_manager = self.randomness_manager.get().map(|rm| {
            rm.try_lock()
                .expect("should only ever be called from the commit handler thread")
        });
        let mut dkg_failed = false;
        let randomness_round = {
            let randomness_manager = randomness_manager
                .as_mut()
                .expect("randomness manager should exist if randomness is enabled");
            match randomness_manager.dkg_status_for_commit_round(consensus_commit_info.round)? {
                DkgStatus::Pending => None,
                DkgStatus::TimedOut => {
                    dkg_failed = true;
                    None
                }
                DkgStatus::Successful => {
                    // Generate randomness for this commit if DKG is successful and we are still
                    // accepting certs.
                    if self
                        // It is ok to just release lock here as functions called by this one are
                        // the only place that transition into
                        // RejectAllCerts state, and this function itself is
                        // always executed from consensus task.
                        .get_reconfig_state_read_lock_guard()
                        .should_accept_tx()
                    {
                        randomness_manager
                            .reserve_next_randomness(consensus_commit_info.timestamp, &mut output)?
                    } else {
                        None
                    }
                }
            }
        };

        // We should load any previously-deferred randomness-using tx:
        // - if DKG is failed, so we can ignore them
        // - if randomness is being generated, so we can process them
        if dkg_failed || randomness_round.is_some() {
            self.load_and_process_deferred_transactions_for_randomness(
                &mut output,
                &mut previously_deferred_tx_digests,
                if enable_pcool {
                    &mut sequenced_transactions
                } else {
                    &mut sequenced_randomness_transactions
                },
            )?;
        }

        // Add ConsensusRound deferred tx back into the sequence.
        for tx in deferred_txs
            .into_iter()
            .flat_map(|(_, txs)| txs.into_iter())
        {
            if !enable_pcool && tx.transaction.0.is_user_tx_with_randomness() {
                sequenced_randomness_transactions.push(tx.transaction);
            } else {
                sequenced_transactions.push(tx.transaction);
            }
        }
        sequenced_transactions.extend(current_commit_sequenced_consensus_transactions);
        sequenced_randomness_transactions.extend(current_commit_sequenced_randomness_transactions);

        // Every list ordered for dependencies or searched for their debts
        // below holds only transactions from these two, so checking them here
        // covers the whole commit. Ordering is needed only when a transaction
        // depends on another transaction of the commit.
        let dependencies: HashSet<TransactionDigest> =
            if self.protocol_config.enable_transaction_dependencies() {
                sequenced_transactions
                    .iter()
                    .chain(&sequenced_randomness_transactions)
                    .filter_map(|transaction| transaction.0.transaction.transaction_dependency())
                    .collect()
            } else {
                HashSet::new()
            };
        let has_transaction_dependencies = !dependencies.is_empty();
        let has_dependency_in_commit = has_transaction_dependencies
            && sequenced_transactions
                .iter()
                .chain(&sequenced_randomness_transactions)
                .filter_map(|transaction| transaction.0.transaction.executable_transaction_digest())
                .any(|digest| dependencies.contains(&digest));

        // Post-consensus validation and owned-object conflict resolution in a
        // single pass: validates UserTransactionV1 transactions and resolves
        // lock conflicts before reordering. Deferred txs from previous commits
        // still hold the locks they took there, giving them natural precedence;
        // they are kept without being validated again. Also collects all
        // UserTransactionV1 digests for soft lock release after the consensus
        // output is quarantined.
        let congestion_control_parameters = CongestionControlParameters::new(&self.protocol_config);

        // When execution-worker congestion control is active, one combined
        // tracker schedules ALL transactions (regular and randomness-using)
        // from a combined list in one gas-price order.
        let use_combined_congestion_tracker = congestion_control_parameters
            .max_concurrent_execution_workers()
            .is_some();

        // Transactions dropped by load shedding never reach conflict
        // resolution, so they are added here and released with the others
        // after the consensus output is quarantined.
        let mut soft_lock_release_tx_digests: Vec<TransactionDigest> = load_shedding_dropped
            .iter()
            .map(|(digest, _)| *digest)
            .collect();
        if enable_pcool {
            // Invariant: P-COOL flow categorization funnels all user transactions
            // (regular + randomness) into `sequenced_transactions`, leaving
            // `sequenced_randomness_transactions` empty until the partition after
            // conflict resolution. If it is non-empty here, the partition below
            // overwrites it and those transactions are silently ignored and never
            // conflict-resolved, which is a logic bug.
            if !sequenced_randomness_transactions.is_empty() {
                debug_fatal!(
                    "P-COOL flow categorization must keep all user transactions (regular + \
                        randomness) in sequenced_transactions until validate_and_resolve_conflicts \
                        and the subsequent partition; got {} transactions in \
                        sequenced_randomness_transactions at round {}",
                    sequenced_randomness_transactions.len(),
                    consensus_commit_info.round,
                );
            }

            // With the P-COOL flow, a commit's rows are written before the
            // highest fully executed commit advances past it, so after the wait
            // above every row produced at or below the horizon is readable
            // before validation of `C` starts, and does not change during it.
            // Rows produced above the horizon can still appear, but they answer
            // missing. Validating before that wait would make the result depend
            // on how far this validator's execution has got.
            //
            // After the final round no user transaction executes or reaches a
            // checkpoint, so they are all ignored here. Validating them
            // without the wait would save decisions that no checkpoint retires
            // and that a replay after a restart could contradict.
            if !accepts_tx {
                sequenced_transactions.retain(|tx| {
                    let user_transaction = match &tx.0.transaction {
                        SequencedConsensusTransactionKind::External(ext) => {
                            ext.kind.as_user_transaction()
                        }
                        SequencedConsensusTransactionKind::System(_) => None,
                    };
                    match user_transaction {
                        Some(transaction) => {
                            soft_lock_release_tx_digests.push(*transaction.digest());
                            false
                        }
                        None => true,
                    }
                });
            }
            // A transaction is validated after the transaction it depends on
            // when both are in the commit, so the dependency's decision is
            // known first.
            if has_dependency_in_commit {
                PostConsensusTxReorder::order_dependents_after_dependencies(
                    &mut sequenced_transactions,
                );
            }
            drop(phase_scope.take());
            // The digests this validator has a copy of in the commit.
            let own_copies: HashSet<TransactionDigest> = sequenced_transactions
                .iter()
                .filter(|tx| tx.0.certificate_author == self.name)
                .filter_map(|tx| tx.0.transaction.user_transaction_digest())
                .collect();
            let (dropped, owned_object_locks, soft_lock_digests) =
                post_consensus_validation::validate_and_resolve_conflicts(
                    authority_state,
                    self,
                    consensus_commit_info.index,
                    &previously_deferred_tx_digests,
                    &mut sequenced_transactions,
                )
                .await?;
            phase_scope = monitored_scope("ProcessConsensusCommit::AfterValidation");
            output.set_owned_object_locks(owned_object_locks);
            soft_lock_release_tx_digests.extend(soft_lock_digests);
            let kept: Vec<_> = sequenced_transactions
                .iter()
                .filter_map(|tx| tx.0.transaction.user_transaction_digest())
                .collect();
            self.dropped_tx_status_cache.remove_kept(&kept);
            // TODO: possibly record dropped digests in ConsensusCommitPrologue for
            //  consistent view
            if !dropped.is_empty() {
                authority_metrics
                    .consensus_handler_validation_dropped_transactions
                    .inc_by(dropped.len() as u64);
                // A drop for an input not visible at the horizon yet is not
                // final for the digest, so it is not recorded as its status.
                // A drop that may come from the signatures of the copy
                // validated is not even reported to the current waiters:
                // another copy can be kept, so they wait for its outcome, or
                // until their own timeout or the end of the epoch. Only the
                // consensus adapter of a validator whose own copy was dropped
                // is told; another validator's adapter waits for its own copy.
                let mut final_drops = Vec::new();
                let mut not_final = Vec::new();
                let mut dropped_copies = Vec::new();
                for (digest, error, decision) in dropped {
                    match decision {
                        PostConsensusDecision::DroppedCopy => {
                            if own_copies.contains(&digest) {
                                dropped_copies.push((digest, error))
                            }
                        }
                        PostConsensusDecision::DroppedInputNotVisibleYet => {
                            not_final.push((digest, error))
                        }
                        // The client is told too: the copy can be kept when
                        // sequenced again.
                        PostConsensusDecision::DroppedCopyInputNotVisibleYet => {
                            if own_copies.contains(&digest) {
                                not_final.push((digest, error))
                            }
                        }
                        _ => final_drops.push((digest, error)),
                    }
                }
                self.dropped_tx_status_cache.insert_and_notify(&final_drops);
                self.dropped_tx_status_cache
                    .notify_without_recording(&not_final);
                self.dropped_tx_status_cache
                    .notify_dropped_copies(&dropped_copies);
            }

            // Split back for downstream processing (separate reordering and
            // congestion tracking) — unless the combined tracker schedules
            // all transactions, in which case the combined, conflict-resolved
            // list continues through scheduling as-is.
            if !use_combined_congestion_tracker {
                let (regular, randomness): (Vec<_>, Vec<_>) = sequenced_transactions
                    .into_iter()
                    .partition(|tx| !tx.0.is_user_tx_with_randomness());
                sequenced_transactions = regular;
                sequenced_randomness_transactions = randomness;
            }
        }
        // The combined tracker implies the P-COOL flow (enforced by the
        // protocol config), under which all user transactions are in
        // `sequenced_transactions` and the partition-back is skipped.
        debug_assert!(
            !use_combined_congestion_tracker || sequenced_randomness_transactions.is_empty(),
            "with the combined congestion tracker all transactions are scheduled from one list"
        );

        // Save roots for checkpoint generation. One set for most tx, one for
        // randomness tx. Classified per transaction because with the combined
        // tracker, randomness transactions are scheduled from the combined
        // list but still belong in the randomness checkpoint.
        let mut roots: BTreeSet<_> = system_transactions
            .iter()
            .chain(
                sequenced_transactions
                    .iter()
                    .filter(|transaction| !transaction.0.is_user_tx_with_randomness()),
            )
            // no need to include end_of_publish_transactions here because they would be
            // filtered out below by `executable_transaction_digest` anyway
            .filter_map(|transaction| {
                transaction
                    .0
                    .transaction
                    .executable_transaction_digest()
                    .map(TransactionKey::Digest)
            })
            .collect();
        let mut randomness_roots: BTreeSet<_> = sequenced_transactions
            .iter()
            .filter(|transaction| transaction.0.is_user_tx_with_randomness())
            .chain(sequenced_randomness_transactions.iter())
            .filter_map(|transaction| {
                transaction
                    .0
                    .transaction
                    .executable_transaction_digest()
                    .map(TransactionKey::Digest)
            })
            .collect();

        drop(phase_scope.take());
        let assign_versions_scope = monitored_scope("ProcessConsensusCommit::AssignVersions");
        // Order transactions by gas price. With the combined congestion
        // tracker this is one order across regular and randomness-using
        // transactions. A transaction then follows the transaction it depends
        // on, so the congestion tracker sees the dependency first.
        PostConsensusTxReorder::reorder(
            &mut sequenced_transactions,
            self.protocol_config.consensus_transaction_ordering(),
        );
        PostConsensusTxReorder::reorder(
            &mut sequenced_randomness_transactions,
            self.protocol_config.consensus_transaction_ordering(),
        );
        if has_dependency_in_commit {
            PostConsensusTxReorder::order_dependents_after_dependencies(
                &mut sequenced_transactions,
            );
            PostConsensusTxReorder::order_dependents_after_dependencies(
                &mut sequenced_randomness_transactions,
            );
        }
        // Worker debt exists only when execution-worker congestion control
        // is active; without it, the tracker ignores the debt, so skip the
        // quarantine scan and DB read entirely.
        let initial_worker_debt = if use_combined_congestion_tracker {
            self.consensus_quarantine
                .read()
                .load_initial_worker_debt(self, consensus_commit_info.round)?
        } else {
            Vec::new()
        };
        // The end times of the transactions this commit's transactions depend
        // on, whichever tracker scheduled them: both trackers get all of them.
        let initial_transaction_debts = if has_transaction_dependencies {
            self.consensus_quarantine
                .read()
                .load_initial_transaction_debts(self, consensus_commit_info.round, &dependencies)?
        } else {
            Vec::new()
        };
        let shared_object_congestion_tracker = SharedObjectCongestionTracker::new(
            self.consensus_quarantine.read().load_initial_object_debts(
                self,
                consensus_commit_info.round,
                false,
                &sequenced_transactions,
            )?,
            initial_worker_debt,
            initial_transaction_debts.iter().copied(),
            congestion_control_parameters.clone(),
        );
        let shared_object_using_randomness_congestion_tracker = if use_combined_congestion_tracker {
            None
        } else {
            Some(SharedObjectCongestionTracker::new(
                self.consensus_quarantine.read().load_initial_object_debts(
                    self,
                    consensus_commit_info.round,
                    true,
                    &sequenced_randomness_transactions,
                )?,
                // No worker debt: worker congestion control implies a single
                // tracker, so the randomness tracker never carries one.
                Vec::new(),
                initial_transaction_debts.iter().copied(),
                congestion_control_parameters,
            ))
        };

        system_transactions.extend(sequenced_transactions);
        let transactions = system_transactions;

        // Only `process_consensus_transactions` below stops accepting consensus
        // certificates, in the commit where EndOfPublish reaches a quorum.
        let accepted_consensus_certs = self
            .get_reconfig_state_read_lock_guard()
            .should_accept_consensus_certs();
        let (
            verified_non_randomness_transactions,
            verified_randomness_transactions,
            notifications,
            lock,
            final_round,
            consensus_commit_prologue_root,
            assigned_versions,
        ) = self
            .process_consensus_transactions(
                &mut output,
                &transactions,
                &sequenced_randomness_transactions,
                &end_of_publish_transactions,
                checkpoint_service,
                cache_reader,
                consensus_commit_info,
                &mut roots,
                &mut randomness_roots,
                previously_deferred_tx_digests,
                randomness_manager.as_deref_mut(),
                dkg_failed,
                randomness_round,
                authority_metrics,
                shared_object_congestion_tracker,
                shared_object_using_randomness_congestion_tracker,
            )
            .await?;
        drop(assign_versions_scope);
        let write_output_scope = monitored_scope("ProcessConsensusCommit::WriteOutput");
        // Update scores on the consensus handler thread, right after processing
        // reports and snapshotting. This avoids cross-thread reads of the
        // aggregator — the checkpoint service only reads the published score
        // snapshot (`ArcSwap<Vec<u64>>`).
        //
        // Skip the recompute entirely when no `process_report` ran this commit:
        // the aggregator state didn't change, so the score vector can't either.
        // All validators see the same `report_state_snapshots` emptiness, so
        // they all skip / run in lock-step — `current_scores` stays consistent
        // across the network.
        if self.protocol_config().calculate_validator_scores() {
            if output.has_report_state_changes() {
                self.scoreboard.update_scores(&self.report_aggregator);
            }
            let completes_end_of_publish_quorum = accepted_consensus_certs
                && lock
                    .as_ref()
                    .is_some_and(|lock| !lock.should_accept_consensus_certs());
            if completes_end_of_publish_quorum {
                if let Some(scores) = self.scoreboard.finalize_scores(
                    &self.report_aggregator,
                    self.committee.quorum_threshold(),
                    &consensus_stats.stats,
                    consensus_commit_info.round,
                ) {
                    info!(
                        epoch = self.epoch(),
                        commit_index = consensus_commit_info.index,
                        round = consensus_commit_info.round,
                        ?scores,
                        "Final validator scores, by authority index",
                    );
                    output.record_final_validator_scores(scores);
                }
            }
        }
        self.process_user_signatures(
            verified_non_randomness_transactions
                .iter()
                .chain(verified_randomness_transactions.iter()),
        );
        output.record_consensus_commit_stats(consensus_stats.clone());

        // Create pending checkpoints if we are still accepting tx.
        let should_accept_tx = if let Some(lock) = &lock {
            lock.should_accept_tx()
        } else {
            // It is ok to just release lock here as functions called by this one are the
            // only place that transition reconfig state, and this function itself is always
            // executed from consensus task. At this point if the lock was not already
            // provided above, we know we won't be transitioning state for this
            // commit.
            self.get_reconfig_state_read_lock_guard().should_accept_tx()
        };
        let make_checkpoint = should_accept_tx || final_round;
        if make_checkpoint {
            let checkpoint_height =
                self.calculate_pending_checkpoint_height(consensus_commit_info.round);

            let mut non_randomness_roots: Vec<TransactionKey> = Vec::with_capacity(roots.len() + 1);

            if let Some(consensus_commit_prologue_root) = consensus_commit_prologue_root {
                // Put consensus commit prologue root at the beginning of the checkpoint roots.
                non_randomness_roots.push(consensus_commit_prologue_root);
            }
            non_randomness_roots.extend(roots.into_iter());

            if let Some(randomness_round) = randomness_round {
                randomness_roots.insert(TransactionKey::RandomnessRound(
                    self.epoch(),
                    randomness_round,
                ));
            }

            // Determine whether to write pending checkpoint for user tx with randomness.
            // - If randomness is not generated for this commit, we will skip the checkpoint with
            //   the associated height. Therefore checkpoint heights may not be contiguous.
            // - Exception: if DKG fails, we always need to write out a PendingCheckpoint for
            //   randomness tx that are canceled.
            let should_write_random_checkpoint =
                randomness_round.is_some() || (dkg_failed && !randomness_roots.is_empty());

            // The handler object state assigns the commit to exactly the
            // roots written to its pending checkpoints, and `root_commits`
            // records the same roots when transaction dependencies are
            // enabled, or when an address can be claimed again after a failed
            // claim: both are decided from the commit and outcome of a root.
            if self.pcool_bookkeeping_enabled {
                let mut commit_roots = non_randomness_roots.clone();
                if should_write_random_checkpoint {
                    commit_roots.extend(randomness_roots.iter().copied());
                }
                if self.protocol_config.enable_transaction_dependencies()
                    || self
                        .protocol_config
                        .allow_claim_account_after_failed_claim()
                {
                    output.set_root_transactions(
                        commit_roots
                            .iter()
                            .filter_map(|key| match key {
                                TransactionKey::Digest(digest) => Some(*digest),
                                _ => None,
                            })
                            .collect(),
                    );
                }
                self.assign_commit_to_transactions(consensus_commit_info.index, commit_roots);
                if let Some(highest_fully_executed) = self.subscribe_highest_fully_executed_commit()
                {
                    authority_metrics
                        .consensus_handler_commit_execution_lag
                        .set(
                            consensus_commit_info
                                .index
                                .saturating_sub(*highest_fully_executed.borrow())
                                as i64,
                        );
                }
            }

            let pending_checkpoint = PendingCheckpoint::V1(PendingCheckpointContentsV1 {
                roots: non_randomness_roots,
                details: PendingCheckpointInfo {
                    timestamp_ms: consensus_commit_info.timestamp,
                    last_of_epoch: final_round && !should_write_random_checkpoint,
                    checkpoint_height,
                },
            });
            self.write_pending_checkpoint(&mut output, &pending_checkpoint)?;

            if should_write_random_checkpoint {
                let pending_checkpoint = PendingCheckpoint::V1(PendingCheckpointContentsV1 {
                    roots: randomness_roots.into_iter().collect(),
                    details: PendingCheckpointInfo {
                        timestamp_ms: consensus_commit_info.timestamp,
                        last_of_epoch: final_round,
                        checkpoint_height: checkpoint_height + 1,
                    },
                });
                self.write_pending_checkpoint(&mut output, &pending_checkpoint)?;
            }
        }

        {
            if self
                .protocol_config
                .congestion_control_gas_price_feedback_mechanism()
            {
                let mut deferred_transactions =
                    self.consensus_output_cache.deferred_transactions_v2.lock();
                for deleted_deferred_key in output.get_deleted_deferred_txn_keys() {
                    deferred_transactions.remove(&deleted_deferred_key);
                }
            } else {
                let mut deferred_transactions =
                    self.consensus_output_cache.deferred_transactions.lock();
                for deleted_deferred_key in output.get_deleted_deferred_txn_keys() {
                    deferred_transactions.remove(&deleted_deferred_key);
                }
            }
        }

        let processed_keys = if self
            .protocol_config
            .consensus_dedup_only_recorded_messages()
        {
            output
                .consensus_messages_processed()
                .filter(|key| matches!(key, SequencedConsensusTransactionKey::External(_)))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        // Write details of the this consensus commit to consensus output quarantine.
        self.consensus_quarantine
            .write()
            .push_consensus_output(output, self)?;
        // After the push, so that a transaction scheduled from the deferred
        // set is in `root_commits` before it leaves the index.
        self.consensus_output_cache
            .rebuild_deferred_transaction_digests(&self.protocol_config);
        drop(write_output_scope);

        // Release pre-consensus soft locks now that permanent locks are visible
        // in the quarantine. Both accepted and rejected transactions are
        // released: accepted ones now hold permanent locks, rejected ones need
        // their non-conflicting owned objects freed for new transactions.
        //
        // If the P-COOL flow produced digests to release but the OnceCell
        // was never wired, that's a startup bug — locks would leak until TTL
        // expiry. Log at `error!` so alerts fire; tests that exercise the
        // P-COOL path without a validator service take this branch
        // harmlessly.
        if !soft_lock_release_tx_digests.is_empty() {
            if let Some(soft_locks) = self.soft_locks.get() {
                soft_locks.release_for_batch(&soft_lock_release_tx_digests);
            } else {
                error!(
                    count = soft_lock_release_tx_digests.len(),
                    "P-COOL flow produced soft-lock release digests but \
                         soft_locks OnceCell was never set — wiring bug in \
                         start_epoch_specific_validator_components"
                );
            }
        }

        // Only after batch is written, notify checkpoint service to start building any
        // new pending checkpoints.
        if make_checkpoint {
            debug!(
                ?consensus_commit_info.round,
                "Notifying checkpoint service about new pending checkpoint(s)",
            );
            checkpoint_service.notify_checkpoint()?;
        }

        // Once commit processing is recorded, kick off randomness generation.
        if let Some(randomness_round) = randomness_round {
            let epoch = self.epoch();
            randomness_manager
                .as_ref()
                .expect("randomness manager should exist if randomness round is provided")
                .generate_randomness(epoch, randomness_round);
        }

        self.process_notifications(&notifications, &end_of_publish_transactions);

        if final_round {
            info!(
                epoch=?self.epoch(),
                // Accessing lock on purpose so that the compiler ensures
                // the lock is not yet dropped.
                lock=?lock.as_ref(),
                final_round=?final_round,
                "Notified last checkpoint"
            );
            self.record_end_of_message_quorum_time_metric();
        }

        let all_txns = [
            verified_non_randomness_transactions,
            verified_randomness_transactions,
        ]
        .concat();

        Ok((all_txns, assigned_versions, processed_keys))
    }

    fn calculate_pending_checkpoint_height(&self, consensus_round: u64) -> u64 {
        consensus_round * 2
    }

    /// Injects `TransactionDenyRulesUpdate` system transactions bringing the
    /// on-chain object to the current proposal aggregate, chunked and gated
    /// by `compute_deny_rule_update_chunks`. Runs only for commits that record
    /// a proposal. Advances the mirrored state to the injected target in the
    /// same commit output that persists it. Each scheduled update becomes a
    /// checkpoint root: nothing else in the commit can depend on the object,
    /// so an unrooted update would never be checkpointed.
    pub(crate) fn add_deny_rule_update_transactions(
        &self,
        output: &mut ConsensusCommitOutput,
        transactions: &mut VecDeque<SchedulableAttestedTransaction>,
        roots: &mut BTreeSet<TransactionKey>,
        consensus_commit_info: &ConsensusCommitInfo,
    ) -> IotaResult<()> {
        if !self.protocol_config().enable_pcool_flow() {
            return Ok(());
        }
        // Mirroring starts the epoch after the object is created: without the
        // object there is nothing to update.
        let Some(initial_shared_version) = self
            .epoch_start_config()
            .transaction_deny_rules_obj_initial_shared_version()
        else {
            return Ok(());
        };
        // A commit that records no proposal would find nothing new.
        if output.deny_rule_proposals().is_empty() {
            return Ok(());
        }

        // The aggregate from every recorded proposal, this commit's included.
        let mut proposals = self
            .consensus_quarantine
            .read()
            .current_deny_rule_proposals();
        proposals.extend(
            output
                .deny_rule_proposals()
                .iter()
                .map(|(authority, proposal)| (*authority, proposal.clone())),
        );
        let aggregate = Self::compute_active_transaction_deny_rules(&proposals, self.committee());
        let mirror = self.mirrored_transaction_deny_rules.load_full();
        // A validator that has not announced this epoch may still support
        // what the object holds, so removals wait for explicit non-support
        // rather than for a share of the committee to have announced.
        let removable =
            Self::compute_removable_transaction_deny_rules(&proposals, self.committee(), &mirror);

        let (chunks, target) = compute_deny_rule_update_chunks(
            &aggregate,
            &mirror,
            &removable,
            self.protocol_config().deny_rule_update_max_entries_per_tx() as usize,
            self.epoch(),
            consensus_commit_info.round,
            initial_shared_version,
        );
        if chunks.is_empty() {
            return Ok(());
        }
        let chunk_count = chunks.len();

        let mut all_scheduled = true;
        for chunk in chunks {
            let transaction = VerifiedExecutableTransaction::new_system(
                VerifiedTransaction::new_transaction_deny_rules_update(chunk),
                self.epoch(),
            );
            match self.process_consensus_system_transaction(&transaction) {
                ConsensusTransactionResult::Scheduled {
                    transaction,
                    start_time: _,
                } => {
                    roots.insert(transaction.key());
                    transactions.push_front(Schedulable::Transaction(transaction));
                }
                ConsensusTransactionResult::IgnoredSystem => {
                    all_scheduled = false;
                }
                _ => unreachable!(
                    "process_consensus_system_transaction returned unexpected ConsensusTransactionResult."
                ),
            }
            output.record_consensus_message_processed(SequencedConsensusTransactionKey::System(
                *transaction.digest(),
            ));
        }
        // Scheduling is all-or-nothing today: proposals are recorded only
        // while transactions are still accepted, and the epoch closes after
        // this runs. A partial schedule would leave the object ahead of the
        // held-back mirror until the next proposal-recording commit re-sends
        // the delta or the boundary re-seeds the mirror from the object, so a
        // removal the object applied would stay enforced until then.
        if all_scheduled {
            self.metrics.deny_rule_updates_injected.inc();
            self.metrics
                .deny_rule_update_transactions_injected
                .inc_by(chunk_count as u64);
            output.record_deny_rule_mirror(target.clone());
            self.mirrored_transaction_deny_rules.store(Arc::new(target));
        }

        Ok(())
    }

    // Adds the consensus commit prologue transaction to the beginning of input
    // `transactions` to update the system clock used in all transactions in the
    // current consensus commit. Returns the root of the consensus commit
    // prologue transaction if it was added to the input.
    fn add_consensus_commit_prologue_transaction(
        &self,
        output: &mut ConsensusCommitOutput,
        transactions: &mut VecDeque<SchedulableAttestedTransaction>,
        consensus_commit_info: &ConsensusCommitInfo,
        cancelled_txns: &BTreeMap<TransactionDigest, CancelConsensusTransactionReason>,
    ) -> IotaResult<Option<TransactionKey>> {
        {
            if consensus_commit_info.skip_consensus_commit_prologue_in_test() {
                return Ok(None);
            }
        }

        let mut cancelled_transactions: Vec<CanceledTransaction> = Vec::new();

        let mut shared_input_next_version = HashMap::new();
        for txn in transactions.iter() {
            let key = txn.key();
            if key
                .as_digest()
                .is_some_and(|digest| cancelled_txns.contains_key(digest))
            {
                let version_assignments = SharedObjVerManager::assign_versions_for_transaction(
                    self,
                    txn,
                    &mut shared_input_next_version,
                    cancelled_txns,
                    self.protocol_config
                        .congestion_control_gas_price_feedback_mechanism(),
                );
                cancelled_transactions.push(CanceledTransaction {
                    digest: *key.unwrap_digest(),
                    version_assignments,
                });
            }
        }

        fail_point_arg!(
            "additional_cancelled_txns_for_tests",
            |additional_cancelled_txns: Vec<CanceledTransaction>| {
                cancelled_transactions.extend(additional_cancelled_txns);
            }
        );

        let transaction = consensus_commit_info
            .create_consensus_commit_prologue_transaction(self.epoch(), cancelled_transactions);
        let consensus_commit_prologue_root = match self
            .process_consensus_system_transaction(&transaction)
        {
            ConsensusTransactionResult::Scheduled {
                transaction,
                start_time: _,
            } => {
                transactions.push_front(Schedulable::Transaction(transaction.clone()));
                Some(transaction.key())
            }
            ConsensusTransactionResult::IgnoredSystem => None,
            _ => unreachable!(
                "process_consensus_system_transaction returned unexpected ConsensusTransactionResult."
            ),
        };

        output.record_consensus_message_processed(SequencedConsensusTransactionKey::System(
            *transaction.digest(),
        ));
        Ok(consensus_commit_prologue_root)
    }

    // Assigns shared object versions to transactions and updates the next shared
    // object version state. Shared object versions in cancelled transactions
    // are assigned to special versions that will cause the transactions to be
    // cancelled in execution engine.
    fn process_consensus_transaction_shared_object_versions(
        &self,
        cache_reader: &dyn ObjectCacheRead,
        non_randomness_transactions: &[SchedulableAttestedTransaction],
        randomness_transactions: &[SchedulableAttestedTransaction],
        cancelled_txns: &BTreeMap<TransactionDigest, CancelConsensusTransactionReason>,
        output: &mut ConsensusCommitOutput,
    ) -> IotaResult<AssignedTxAndVersions> {
        let all_certs = non_randomness_transactions
            .iter()
            .chain(randomness_transactions.iter());

        let ConsensusSharedObjVerAssignment {
            shared_input_next_versions,
            assigned_versions,
        } = SharedObjVerManager::assign_versions_from_consensus(
            self,
            cache_reader,
            all_certs,
            cancelled_txns,
        )?;

        output.set_next_shared_object_versions(shared_input_next_versions);
        Ok(assigned_versions)
    }

    pub fn get_highest_pending_checkpoint_height(&self) -> CheckpointHeight {
        self.consensus_quarantine
            .read()
            .get_highest_pending_checkpoint_height()
            .unwrap_or_default()
    }

    // Caller is not required to set ExecutionIndices with the right semantics in
    // VerifiedSequencedConsensusTransaction.
    // Also, ConsensusStats and hash will not be updated in the db with this
    // function, unlike in process_consensus_transactions_and_commit_boundary().
    /// # Panics
    ///
    /// Panics if runtime shutdown cancels DKG message processing.
    pub async fn process_consensus_transactions_for_tests<C: CheckpointServiceNotify>(
        self: &Arc<Self>,
        transactions: Vec<SequencedConsensusTransaction>,
        checkpoint_service: &Arc<C>,
        cache_reader: &dyn ObjectCacheRead,
        authority_metrics: &Arc<AuthorityMetrics>,
        skip_consensus_commit_prologue_in_test: bool,
        authority_state: &AuthorityState,
    ) -> IotaResult<(Vec<SchedulableAttestedTransaction>, AssignedTxAndVersions)> {
        let round = self.get_highest_pending_checkpoint_height() / 2 + 1;
        // With the handler object state, each commit takes a new index, and
        // the earlier ones count as fully executed: no execution watcher runs
        // here to complete them.
        let commit_index = match &self.handler_object_state {
            Some(handler_object_state) => {
                let index = handler_object_state.next_commit_index_for_testing();
                handler_object_state.mark_fully_executed_for_testing(index - 1);
                index
            }
            None => round,
        };
        let verified_transactions = transactions
            .into_iter()
            .map(|mut transaction| {
                // Sequenced in this commit, as the handler would record.
                transaction.consensus_index.sub_dag_index = commit_index;
                transaction.consensus_index.last_committed_round = round;
                transaction
            })
            .filter_map(|transaction| {
                self.verify_consensus_transaction(
                    transaction,
                    &authority_metrics.skipped_consensus_txns,
                )
            })
            .collect();
        self.process_consensus_transactions_and_commit_boundary(
            verified_transactions,
            &ExecutionIndicesWithStats::default(),
            checkpoint_service,
            cache_reader,
            &ConsensusCommitInfo::new_for_test(
                commit_index,
                round,
                0,
                skip_consensus_commit_prologue_in_test,
            ),
            authority_metrics,
            authority_state,
        )
        .await
        .map(|(schedulables, assigned_versions, _)| (schedulables, assigned_versions))
        .map_err(|e| match e {
            AdvanceDkgError::Iota(e) => e,
            AdvanceDkgError::RuntimeShutdown => panic!("runtime shutdown during test commit"),
        })
    }

    pub fn assign_shared_object_versions_for_tests(
        self: &Arc<Self>,
        cache_reader: &dyn ObjectCacheRead,
        transactions: &[VerifiedExecutableTransaction],
    ) -> IotaResult<AssignedTxAndVersions> {
        let mut output = ConsensusCommitOutput::new(0, 0);
        let transactions: Vec<_> = transactions
            .iter()
            .cloned()
            .map(|tx| {
                Schedulable::Transaction(VerifiedExecutableAttestedTransaction::new(
                    tx,
                    AttestationSource::Unattested,
                ))
            })
            .collect();
        let assigned_versions = self.process_consensus_transaction_shared_object_versions(
            cache_reader,
            &transactions,
            &[],
            &BTreeMap::new(),
            &mut output,
        )?;
        let mut batch = self.db_batch()?;
        output.set_default_commit_stats_for_testing();
        output.write_to_batch(self, &mut batch)?;
        batch.write()?;
        Ok(assigned_versions)
    }

    fn process_notifications(
        &self,
        notifications: &[SequencedConsensusTransactionKey],
        end_of_publish: &[VerifiedSequencedConsensusTransaction],
    ) {
        for key in notifications
            .iter()
            .cloned()
            .chain(end_of_publish.iter().map(|tx| tx.0.transaction.key()))
        {
            self.consensus_notify_read.notify(&key, &());
        }
    }

    /// Depending on the type of the `VerifiedSequencedConsensusTransaction`
    /// wrappers,
    /// - Verify and initialize the state to execute the transactions. Return
    ///   `VerifiedExecutableTransaction` for each executable transaction
    /// - Or update the state for checkpoint or epoch change protocol.
    #[instrument("process_consensus_transactions", level = "trace", skip_all)]
    #[expect(clippy::type_complexity)]
    pub(crate) async fn process_consensus_transactions<C: CheckpointServiceNotify>(
        &self,
        output: &mut ConsensusCommitOutput,
        // The system transactions and the user transactions that
        // `shared_object_congestion_tracker` schedules: with the combined
        // congestion tracker, all of them, also those that use randomness.
        // The returned lists are always split by randomness use.
        transactions: &[VerifiedSequencedConsensusTransaction],
        // The transactions that use randomness where a separate tracker
        // schedules them. Empty with the combined congestion tracker.
        randomness_transactions: &[VerifiedSequencedConsensusTransaction],
        end_of_publish_transactions: &[VerifiedSequencedConsensusTransaction],
        checkpoint_service: &Arc<C>,
        cache_reader: &dyn ObjectCacheRead,
        consensus_commit_info: &ConsensusCommitInfo,
        non_randomness_roots: &mut BTreeSet<TransactionKey>,
        randomness_roots: &mut BTreeSet<TransactionKey>,
        mut previously_deferred_tx_digests: PreviouslyDeferredTransactions,
        mut randomness_manager: Option<&mut RandomnessManager>,
        dkg_failed: bool,
        randomness_round: Option<RandomnessRound>,
        authority_metrics: &Arc<AuthorityMetrics>,
        mut shared_object_congestion_tracker: SharedObjectCongestionTracker,
        // `None` when the combined tracker schedules all transactions.
        mut shared_object_using_randomness_congestion_tracker: Option<
            SharedObjectCongestionTracker,
        >,
    ) -> Result<
        (
            // non-randomness transactions to schedule
            Vec<SchedulableAttestedTransaction>,
            // randomness transactions to schedule
            Vec<SchedulableAttestedTransaction>,
            Vec<SequencedConsensusTransactionKey>, // keys to notify as complete
            Option<RwLockWriteGuard<'_, ReconfigState>>,
            bool,                   // true if final round
            Option<TransactionKey>, // consensus commit prologue root
            AssignedTxAndVersions,
        ),
        AdvanceDkgError,
    > {
        if randomness_round.is_some() {
            assert!(!dkg_failed); // invariant check
        }

        // A transaction that uses randomness can be scheduled only in a commit
        // that generates it. Where such transactions have their own deferral
        // limit, it counts those commits only: the rounds since the previous
        // one, or all rounds before the epoch's first one, are taken out of
        // the count of every such transaction deferred earlier.
        if randomness_round.is_some()
            && self
                .protocol_config()
                .max_deferral_rounds_for_congestion_control_for_randomness_as_option()
                .is_some()
        {
            let commit_round = consensus_commit_info.round;
            let last_randomness_commit_round = self.get_randomness_last_commit_round()?;
            for transaction in transactions
                .iter()
                .chain(randomness_transactions)
                .filter(|transaction| transaction.0.is_user_tx_with_randomness())
            {
                let Some((deferral_key, _)) = transaction
                    .0
                    .transaction
                    .executable_transaction_digest()
                    .and_then(|digest| previously_deferred_tx_digests.get_mut(&digest))
                else {
                    continue;
                };
                let deferred_from_round = deferral_key.deferred_from_round();
                let counted_from_round = match last_randomness_commit_round {
                    // Counted up to the previous commit that generated
                    // randomness: the rounds since then are left out.
                    Some(last) if deferred_from_round <= last => {
                        deferred_from_round + commit_round.saturating_sub(last + 1)
                    }
                    // First deferred after that commit, or before the
                    // epoch's first one: counted from this commit.
                    _ => commit_round,
                };
                *deferral_key = deferral_key.with_deferred_from_round(counted_from_round);
            }
        }

        let mut notifications =
            Vec::with_capacity(transactions.len() + randomness_transactions.len());

        let mut deferred_txns: BTreeMap<DeferralKey, Vec<DeferredTransaction>> = BTreeMap::new();
        let mut cancelled_txns: BTreeMap<TransactionDigest, CancelConsensusTransactionReason> =
            BTreeMap::new();

        fail_point_arg!(
            "initial_congestion_tracker",
            |tracker: SharedObjectCongestionTracker| {
                info!(
                    "Initialize shared_object_congestion_tracker to {:?}",
                    tracker
                );
                shared_object_congestion_tracker = tracker;
            }
        );

        let mut suggested_gas_price_calculator = SuggestedGasPriceCalculator::new(
            shared_object_congestion_tracker
                .congestion_control_parameters()
                .clone(),
            self.reference_gas_price(),
        );
        // Only used when a separate randomness tracker exists (both trackers
        // share the same congestion control parameters).
        let mut suggested_gas_price_calculator_for_randomness = SuggestedGasPriceCalculator::new(
            shared_object_congestion_tracker
                .congestion_control_parameters()
                .clone(),
            self.reference_gas_price(),
        );

        fail_point_arg!(
            "initial_suggested_gas_price_calculator",
            |calculator: SuggestedGasPriceCalculator| {
                info!(
                    "Initialize suggested_gas_price_calculator to {:?}",
                    calculator
                );
                suggested_gas_price_calculator = calculator;
            }
        );

        let mut randomness_state_updated = false;
        let mut sequenced_non_randomness = Vec::new();
        let mut sequenced_randomness = Vec::new();
        let mut dependency_state = if self.protocol_config.enable_transaction_dependencies() {
            CommitDependencyState::new(transactions.iter().chain(randomness_transactions.iter()))
        } else {
            None
        };

        for entry in transactions
            .iter()
            .map(Either::Left)
            .chain(randomness_transactions.iter().map(Either::Right))
        {
            let (tx, congestion_tracker, sgp_calculator) = match entry {
                Either::Left(tx) => (
                    tx,
                    &mut shared_object_congestion_tracker,
                    &mut suggested_gas_price_calculator,
                ),
                // Randomness transactions arm is only reached in the two-tracker mode because the
                // sgp calculator is directly linked to the congestion tracker, so the combined
                // tracker uses one combined calculator.
                Either::Right(tx) => (
                    tx,
                    shared_object_using_randomness_congestion_tracker
                        .as_mut()
                        .expect(
                            "randomness transactions are processed separately only when the \
                            randomness congestion tracker exists",
                        ),
                    if self
                        .protocol_config
                        .separate_gas_price_feedback_mechanism_for_randomness()
                    {
                        &mut suggested_gas_price_calculator_for_randomness
                    } else {
                        &mut suggested_gas_price_calculator
                    },
                ),
            };
            let key = tx.0.transaction.key();
            let mut ignored = false;
            let mut filter_roots = false;
            match self
                .process_consensus_transaction(
                    output,
                    tx,
                    checkpoint_service,
                    consensus_commit_info.round,
                    &previously_deferred_tx_digests,
                    randomness_manager.as_deref_mut(),
                    dkg_failed,
                    randomness_round.is_some(),
                    congestion_tracker,
                    sgp_calculator,
                    authority_metrics,
                    dependency_state.as_ref(),
                )
                .await?
            {
                ConsensusTransactionResult::Scheduled {
                    transaction,
                    start_time,
                } => {
                    notifications.push(key.clone());
                    if let Some(dependency_state) = &mut dependency_state {
                        dependency_state
                            .scheduled
                            .insert(*transaction.digest(), transaction.uses_randomness());
                    }
                    // Transactions using randomness execute in the separate
                    // randomness phase and checkpoint, whichever list they
                    // were scheduled from.
                    if transaction.uses_randomness() {
                        sequenced_randomness.push((transaction, start_time));
                    } else {
                        sequenced_non_randomness.push((transaction, start_time));
                    }
                }
                ConsensusTransactionResult::Deferred {
                    deferral_key,
                    suggested_gas_price,
                } => {
                    // Note: record_consensus_message_processed() must be called for this
                    // transaction even though we are not processing it now!
                    deferred_txns
                        .entry(deferral_key)
                        .or_default()
                        .push(DeferredTransaction::new(tx.clone(), suggested_gas_price));
                    filter_roots = true;
                    if tx.0.transaction.is_executable_transaction() {
                        // Notify consensus adapter that the consensus handler has received the
                        // transaction.
                        notifications.push(key.clone());
                    }
                }
                ConsensusTransactionResult::Cancelled((transaction, reason)) => {
                    notifications.push(key.clone());
                    // A cancelled transaction executes, so its dependents
                    // can be scheduled: they fail at execution.
                    if let Some(dependency_state) = &mut dependency_state {
                        dependency_state
                            .scheduled
                            .insert(*transaction.digest(), transaction.uses_randomness());
                    }
                    assert!(
                        cancelled_txns
                            .insert(*transaction.digest(), reason)
                            .is_none()
                    );
                    let start_time = congestion_tracker.max_occupied_slot_end_time();
                    if transaction.uses_randomness() {
                        sequenced_randomness.push((transaction, start_time));
                    } else {
                        sequenced_non_randomness.push((transaction, start_time));
                    }
                }
                ConsensusTransactionResult::RandomnessConsensusMessage => {
                    randomness_state_updated = true;
                    notifications.push(key.clone());
                }
                ConsensusTransactionResult::ConsensusMessage => notifications.push(key.clone()),
                ConsensusTransactionResult::IgnoredSystem => {
                    filter_roots = true;
                }
                // Note: ignored external transactions must not be recorded as processed. Otherwise
                // they may not get reverted after restart during epoch change. A later copy of
                // an ignored transaction is then processed like a new one, so every validator
                // must reach it: the consensus handler's processed-transaction cache must hold
                // only recorded keys (see `consensus_dedup_only_recorded_messages`).
                // TODO: waiters on `consensus_messages_processed_notify` do not learn about the
                // drop.
                ConsensusTransactionResult::Ignored => {
                    ignored = true;
                    filter_roots = true;
                }
            }
            if !ignored {
                output.record_consensus_message_processed(key.clone());
            }
            if filter_roots {
                if let Some(txn_key) =
                    tx.0.transaction
                        .executable_transaction_digest()
                        .map(TransactionKey::Digest)
                {
                    non_randomness_roots.remove(&txn_key);
                    randomness_roots.remove(&txn_key);
                }
            }
        }

        // sort the sequenced transactions based on their start_time from the
        // sequencing result and add these to the `verified_transactions`.
        sequenced_non_randomness.sort_by_key(|(_, start_time)| *start_time);
        let mut verified_non_randomness_transactions: VecDeque<_> = sequenced_non_randomness
            .into_iter()
            .map(|(tx, _)| Schedulable::Transaction(tx))
            .collect();
        sequenced_randomness.sort_by_key(|(_, start_time)| *start_time);
        let mut verified_randomness_transactions: VecDeque<_> = sequenced_randomness
            .into_iter()
            .map(|(tx, _)| Schedulable::Transaction(tx))
            .collect();

        // Front of the queue: the update must be assigned the randomness object's
        // version before the transactions below that read it.
        if let Some(round) = randomness_round {
            verified_randomness_transactions
                .push_front(Schedulable::RandomnessStateUpdate(self.epoch(), round));
        }
        let commit_has_deferred_txns = !deferred_txns.is_empty();
        let mut total_deferred_txns = 0;
        {
            if self
                .protocol_config
                .congestion_control_gas_price_feedback_mechanism()
            {
                let mut deferred_transactions =
                    self.consensus_output_cache.deferred_transactions_v2.lock();
                for (key, txns) in deferred_txns.into_iter() {
                    total_deferred_txns += txns.len();
                    deferred_transactions.insert(key, txns.clone());
                    output.defer_transactions(key, txns);
                }
            } else {
                let mut deferred_transactions =
                    self.consensus_output_cache.deferred_transactions.lock();

                for (key, txns) in deferred_txns.into_iter() {
                    total_deferred_txns += txns.len();
                    deferred_transactions.insert(
                        key,
                        txns.iter()
                            .map(|tx| tx.transaction.clone())
                            .collect::<Vec<_>>(),
                    );
                    output.defer_transactions(key, txns);
                }
            }
        }

        authority_metrics
            .consensus_handler_deferred_transactions
            .inc_by(total_deferred_txns as u64);
        authority_metrics
            .consensus_handler_commit_deferred_transactions
            .set(total_deferred_txns as i64);
        authority_metrics
            .consensus_handler_max_object_costs
            .with_label_values(&["regular_commit"])
            .set(shared_object_congestion_tracker.max_occupied_slot_end_time() as i64);
        if let Some(randomness_tracker) = &shared_object_using_randomness_congestion_tracker {
            authority_metrics
                .consensus_handler_max_object_costs
                .with_label_values(&["randomness_commit"])
                .set(randomness_tracker.max_occupied_slot_end_time() as i64);
        } else {
            // The combined tracker schedules randomness-using transactions
            // together with the rest, so there is no separate randomness
            // tracker to report. Report zero rather than leaving the last
            // value from before the combined tracker was enabled.
            authority_metrics
                .consensus_handler_max_object_costs
                .with_label_values(&["randomness_commit"])
                .set(0);
        }

        // Record accumulated debts from this consensus commit following sequencing.
        // This output will be written to consensus quarantine so the debts can be
        // loaded in the future consensus commit rounds where the objects are involved.
        let mut execution_worker_debt: ExecutionTime = 0;
        if let Some(max_execution_duration_per_commit) = shared_object_congestion_tracker
            .congestion_control_parameters()
            .max_execution_duration_per_commit()
        {
            // Carry over the execution-worker debt that runs past the
            // per-commit limit (computed before the tracker is consumed for
            // the per-object debts below). `None` when worker control is off.
            if let Some(debt) = shared_object_congestion_tracker
                .accumulated_worker_debt(max_execution_duration_per_commit)
            {
                execution_worker_debt = debt
                    .iter()
                    .map(|(start_time, end_time, worker_count)| {
                        end_time
                            .saturating_sub(*start_time)
                            .saturating_mul(u64::from(*worker_count))
                    })
                    .fold(0, ExecutionTime::saturating_add);
                output.set_congestion_control_worker_debt(debt);
            }
            if self.protocol_config.enable_transaction_dependencies() {
                let mut transaction_debts = shared_object_congestion_tracker
                    .accumulated_transaction_debts(max_execution_duration_per_commit);
                if let Some(randomness_tracker) = &shared_object_using_randomness_congestion_tracker
                {
                    transaction_debts.extend(
                        randomness_tracker
                            .accumulated_transaction_debts(max_execution_duration_per_commit),
                    );
                }
                output.set_congestion_control_transaction_debts(transaction_debts);
            }
            output.set_congestion_control_object_debts(
                shared_object_congestion_tracker
                    .accumulated_object_debts(max_execution_duration_per_commit),
            );
            if let Some(randomness_tracker) = shared_object_using_randomness_congestion_tracker {
                output.set_congestion_control_randomness_object_debts(
                    randomness_tracker.accumulated_object_debts(max_execution_duration_per_commit),
                );
            }
        }
        authority_metrics
            .consensus_handler_execution_worker_debt
            .set(execution_worker_debt as i64);

        // With `allow_dkg_completion_after_timeout` off, advance the DKG state
        // machine on every commit while it is still pending, even when no new
        // messages or confirmations arrived this commit, so it can resolve from
        // already-persisted state -- completing, or failing once the timeout
        // round passes. Without this, advance_dkg only runs on commits carrying
        // fresh DKG traffic, so a validator that sees no new inbound traffic
        // (e.g. one that restarted) can stay Pending forever -- deferring all
        // randomness-using transactions and blocking epoch close.
        //
        // With the flag on, DKG never fails, and the timeout is checked per
        // commit by `dkg_status_for_commit_round`, so randomness-using
        // transactions are canceled instead of deferred and do not block epoch
        // close. Merging and completion can then only make progress when new
        // DKG messages or confirmations arrive, so DKG is advanced only on
        // those commits.
        let dkg_pending = !self.protocol_config().allow_dkg_completion_after_timeout()
            && randomness_manager
                .as_ref()
                .is_some_and(|rm| rm.dkg_status() == DkgStatus::Pending);
        if randomness_state_updated || dkg_pending {
            if let Some(randomness_manager) = randomness_manager.as_mut() {
                randomness_manager
                    .advance_dkg(output, consensus_commit_info.round)
                    .await?;
            }
        }

        // Inject deny-rule updates before the prologue is prepended, so the
        // prologue stays the first transaction of the commit.
        self.add_deny_rule_update_transactions(
            output,
            &mut verified_non_randomness_transactions,
            non_randomness_roots,
            consensus_commit_info,
        )?;

        // Add the consensus commit prologue transaction to the beginning of
        // `verified_non_randomness_transactions`.
        let consensus_commit_prologue_root = self.add_consensus_commit_prologue_transaction(
            output,
            &mut verified_non_randomness_transactions,
            consensus_commit_info,
            &cancelled_txns,
        )?;

        let verified_non_randomness_transactions: Vec<_> =
            verified_non_randomness_transactions.into();
        let verified_randomness_transactions: Vec<_> = verified_randomness_transactions.into();

        let assigned_tx_and_versions = self.process_consensus_transaction_shared_object_versions(
            cache_reader,
            &verified_non_randomness_transactions,
            &verified_randomness_transactions,
            &cancelled_txns,
            output,
        )?;

        let (lock, final_round) = self.process_end_of_publish_transactions_and_reconfig(
            output,
            end_of_publish_transactions,
            commit_has_deferred_txns,
        )?;

        Ok((
            verified_non_randomness_transactions,
            verified_randomness_transactions,
            notifications,
            lock,
            final_round,
            consensus_commit_prologue_root,
            assigned_tx_and_versions,
        ))
    }

    fn process_end_of_publish_transactions_and_reconfig(
        &self,
        output: &mut ConsensusCommitOutput,
        transactions: &[VerifiedSequencedConsensusTransaction],
        commit_has_deferred_txns: bool,
    ) -> IotaResult<(
        Option<RwLockWriteGuard<'_, ReconfigState>>,
        bool, // true if final round
    )> {
        let mut lock = None;

        for transaction in transactions {
            let VerifiedSequencedConsensusTransaction(SequencedConsensusTransaction {
                transaction,
                ..
            }) = transaction;

            if let SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::EndOfPublish(authority),
                ..
            }) = transaction
            {
                debug!(
                    "Received EndOfPublish for epoch {} from {:?}",
                    self.committee.epoch,
                    authority.concise()
                );

                // It is ok to just release lock here as this function is the only place that
                // transition into RejectAllCerts state And this function itself
                // is always executed from consensus task
                let collected_end_of_publish = if lock.is_none()
                    && self
                        .get_reconfig_state_read_lock_guard()
                        .should_accept_consensus_certs()
                {
                    output.insert_end_of_publish(*authority);
                    self.end_of_publish.try_lock()
                        .expect("No contention on Authority::end_of_publish as it is only accessed from consensus handler")
                        .insert_generic(*authority, ()).is_quorum_reached()
                    // end_of_publish lock is released here.
                } else {
                    // If we past the stage where we are accepting consensus certificates we also
                    // don't record end of publish messages
                    debug!(
                        "Ignoring end of publish message from validator {:?} as we already collected enough end of publish messages",
                        authority.concise()
                    );
                    false
                };

                if collected_end_of_publish {
                    assert!(lock.is_none());
                    debug!(
                        "Collected enough end_of_publish messages for epoch {} with last message from validator {:?}",
                        self.committee.epoch,
                        authority.concise(),
                    );
                    let mut l = self.get_reconfig_state_write_lock_guard();
                    l.close_all_certs();
                    output.store_reconfig_state(l.clone());
                    // Holding this lock until end of
                    // process_consensus_transactions_and_commit_boundary() where we write batch to
                    // DB
                    lock = Some(l);
                };
                // Important: we actually rely here on fact that ConsensusHandler panics if its
                // operation returns error. If some day we won't panic in ConsensusHandler on
                // error we need to figure out here how to revert in-memory
                // state of .end_of_publish and .reconfig_state when write
                // fails.
                output.record_consensus_message_processed(transaction.key());
            } else {
                panic!(
                    "process_end_of_publish_transactions_and_reconfig called with non-end-of-publish transaction"
                );
            }
        }

        // Determine if we're ready to advance reconfig state to RejectAllTx.
        let is_reject_all_certs = if let Some(lock) = &lock {
            lock.is_reject_all_certs()
        } else {
            // It is ok to just release lock here as this function is the only place that
            // transitions into RejectAllTx state, and this function itself is always
            // executed from consensus task.
            self.get_reconfig_state_read_lock_guard()
                .is_reject_all_certs()
        };

        if !is_reject_all_certs || !self.deferred_transactions_empty() || commit_has_deferred_txns {
            // Don't end epoch until all deferred transactions are processed.
            if is_reject_all_certs {
                debug!(
                    "Blocking end of epoch on deferred transactions, from previous commits?={}, from this commit?={commit_has_deferred_txns}",
                    !self.deferred_transactions_empty(),
                );
            }
            return Ok((lock, false));
        }

        // Acquire lock to advance state if we don't already have it.
        let mut lock = lock.unwrap_or_else(|| self.get_reconfig_state_write_lock_guard());
        lock.close_all_tx();
        output.store_reconfig_state(lock.clone());
        Ok((Some(lock), true))
    }

    #[instrument(level = "trace", skip_all)]
    async fn process_consensus_transaction<C: CheckpointServiceNotify>(
        &self,
        output: &mut ConsensusCommitOutput,
        transaction: &VerifiedSequencedConsensusTransaction,
        checkpoint_service: &Arc<C>,
        commit_round: CommitRound,
        previously_deferred_tx_digests: &PreviouslyDeferredTransactions,
        mut randomness_manager: Option<&mut RandomnessManager>,
        dkg_failed: bool,
        generating_randomness: bool,
        shared_object_congestion_tracker: &mut SharedObjectCongestionTracker,
        suggested_gas_price_calculator: &mut SuggestedGasPriceCalculator,
        authority_metrics: &Arc<AuthorityMetrics>,
        dependency_state: Option<&CommitDependencyState>,
    ) -> IotaResult<ConsensusTransactionResult> {
        let _scope = monitored_scope("HandleConsensusTransaction");
        let VerifiedSequencedConsensusTransaction(SequencedConsensusTransaction {
            certificate_author_index: _,
            certificate_author,
            consensus_index,
            transaction,
        }) = transaction;
        let tracking_id = transaction.get_tracking_id();

        match &transaction {
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::CertifiedTransaction(certificate),
                ..
            }) => {
                if certificate.epoch() != self.epoch() {
                    // Epoch has changed after this certificate was sequenced, ignore it.
                    debug!(
                        "Certificate epoch ({:?}) doesn't match the current epoch ({:?})",
                        certificate.epoch(),
                        self.epoch()
                    );
                    return Ok(ConsensusTransactionResult::Ignored);
                }
                // TODO(#13170): remove with the flag. With it on, `verify_consensus_transaction`
                // already dropped this copy.
                if self.has_sent_end_of_publish(certificate_author)?
                    && !previously_deferred_tx_digests.contains_key(certificate.digest())
                {
                    // This can not happen with valid authority
                    // With some edge cases consensus might sometimes resend previously seen
                    // certificate after EndOfPublish However this certificate
                    // will be filtered out before this line by `consensus_message_processed` call
                    // in `verify_consensus_transaction` If we see some new
                    // certificate here it means authority is byzantine and sent certificate after
                    // EndOfPublish (or we have some bug in ConsensusAdapter)
                    warn!(
                        "[Byzantine authority] Authority {:?} sent a new, previously unseen
                            certificate {:?} after it sent EndOfPublish message to consensus",
                        certificate_author.concise(),
                        certificate.digest()
                    );
                    return Ok(ConsensusTransactionResult::Ignored);
                }
                // Safe because signatures are verified when consensus called into
                // IotaTxValidator::validate_batch.
                let certificate = VerifiedCertificate::new_unchecked(*certificate.clone());
                let transaction = VerifiedExecutableTransaction::new_from_certificate(certificate);

                debug!(
                    ?tracking_id,
                    tx_digest = ?transaction.digest(),
                    "handle_consensus_transaction UserTransaction",
                );

                if !self
                    .get_reconfig_state_read_lock_guard()
                    .should_accept_consensus_certs()
                    && !previously_deferred_tx_digests.contains_key(transaction.digest())
                {
                    debug!(
                        "Ignoring consensus certificate for transaction {:?} because of end of epoch",
                        transaction.digest()
                    );
                    return Ok(ConsensusTransactionResult::Ignored);
                }

                let attested_transaction = VerifiedExecutableAttestedTransaction::new(
                    transaction,
                    AttestationSource::Unattested,
                );

                let scheduling_result = self.try_schedule(
                    &attested_transaction,
                    commit_round,
                    dkg_failed,
                    generating_randomness,
                    previously_deferred_tx_digests,
                    shared_object_congestion_tracker,
                    dependency_state,
                    authority_metrics,
                );

                self.handle_scheduling_result(
                    scheduling_result,
                    attested_transaction,
                    previously_deferred_tx_digests,
                    dkg_failed,
                    shared_object_congestion_tracker,
                    suggested_gas_price_calculator,
                    authority_metrics,
                )
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::CheckpointSignature(info),
                ..
            }) => {
                // We usually call notify_checkpoint_signature in IotaTxValidator, but that step
                // can be skipped when a batch is already part of a certificate,
                // so we must also notify here.
                checkpoint_service.notify_checkpoint_signature(self, info)?;
                Ok(ConsensusTransactionResult::ConsensusMessage)
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::EndOfPublish(_),
                ..
            }) => {
                // these are partitioned earlier
                panic!("process_consensus_transaction called with end-of-publish transaction");
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::MisbehaviorReport(report),
                ..
            }) => {
                if !self.protocol_config().calculate_validator_scores() {
                    warn!(
                        "Received misbehavior report from {:?} but validator scores are disabled, so the report is ignored",
                        report.authority.concise()
                    );
                    return Ok(ConsensusTransactionResult::ConsensusMessage);
                }
                if !self
                    .get_reconfig_state_read_lock_guard()
                    .should_accept_consensus_certs()
                {
                    debug!(
                        "Ignoring misbehavior report from {:?} because of end of epoch",
                        report.authority.concise()
                    );
                    return Ok(ConsensusTransactionResult::ConsensusMessage);
                }

                // Safe: verify_consensus_transaction already validated the
                // report and confirmed the sender matches the consensus block
                // author (a committee member). The reconfig guard above
                // covers the end-of-epoch lock-out.
                let authority_index = self
                    .committee
                    .authority_index(&report.authority)
                    .expect("authority in committee");
                let snapshot = self
                    .report_aggregator
                    .process_report(authority_index, report);
                output.record_report_state_snapshot(authority_index, snapshot);

                Ok(ConsensusTransactionResult::ConsensusMessage)
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::CapabilityNotificationV1(capabilities),
                ..
            }) => {
                // Records capabilities for the authority.
                let authority = capabilities.authority;
                if self
                    .get_reconfig_state_read_lock_guard()
                    .should_accept_consensus_certs()
                {
                    debug!(
                        "Received CapabilityNotificationV1 from {:?}",
                        authority.concise()
                    );
                    self.record_capabilities_v1(capabilities)?;
                } else {
                    debug!(
                        "Ignoring CapabilityNotificationV1 from {:?} because of end of epoch",
                        authority.concise()
                    );
                }
                Ok(ConsensusTransactionResult::ConsensusMessage)
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::SignedCapabilityNotificationV1(signed_capabilities),
                ..
            }) => {
                // Records capabilities for the authority.
                // The signature is checked in a previous step, so we can safely access data
                let capabilities = signed_capabilities.data();
                let authority = capabilities.authority;
                if self
                    .get_reconfig_state_read_lock_guard()
                    .should_accept_consensus_certs()
                {
                    debug!(
                        "Received SignedCapabilityNotificationV1 from {:?}",
                        authority.concise()
                    );
                    self.record_capabilities_v1(capabilities)?;
                } else {
                    debug!(
                        "Ignoring SignedCapabilityNotificationV1 from {:?} because of end of epoch",
                        authority.concise()
                    );
                }
                Ok(ConsensusTransactionResult::ConsensusMessage)
            }
            #[allow(deprecated)]
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::NewJWKFetchedDeprecated,
                ..
            }) => {
                // Deprecated: Authenticator state (JWK) is deprecated and
                // was never enabled. These consensus transaction kinds are retained
                // only for BCS enum variant compatibility.
                debug!("Ignoring NewJWKFetchedDeprecated transaction");
                Ok(ConsensusTransactionResult::ConsensusMessage)
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::RandomnessDkgMessage(authority, bytes),
                ..
            }) => {
                if self.get_reconfig_state_read_lock_guard().should_accept_tx() {
                    if let Some(randomness_manager) = randomness_manager.as_mut() {
                        debug!(
                            "Received RandomnessDkgMessage from {:?}",
                            authority.concise()
                        );
                        match bcs::from_bytes(bytes) {
                            Ok(message) => randomness_manager.add_message(authority, message)?,
                            Err(e) => {
                                warn!(
                                    "Failed to deserialize RandomnessDkgMessage from {:?}: {e:?}",
                                    authority.concise()
                                );
                            }
                        }
                    } else {
                        debug!(
                            "Ignoring RandomnessDkgMessage from {:?} because randomness is not enabled",
                            authority.concise()
                        );
                    }
                } else {
                    debug!(
                        "Ignoring RandomnessDkgMessage from {:?} because of end of epoch",
                        authority.concise()
                    );
                }
                Ok(ConsensusTransactionResult::RandomnessConsensusMessage)
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::RandomnessDkgConfirmation(authority, bytes),
                ..
            }) => {
                if self.get_reconfig_state_read_lock_guard().should_accept_tx() {
                    if let Some(randomness_manager) = randomness_manager.as_mut() {
                        debug!(
                            "Received RandomnessDkgConfirmation from {:?}",
                            authority.concise()
                        );
                        match bcs::from_bytes(bytes) {
                            Ok(message) => {
                                randomness_manager.add_confirmation(output, authority, message)?
                            }
                            Err(e) => {
                                warn!(
                                    "Failed to deserialize RandomnessDkgConfirmation from {:?}: {e:?}",
                                    authority.concise(),
                                );
                            }
                        }
                    } else {
                        debug!(
                            "Ignoring RandomnessDkgMessage from {:?} because randomness is not enabled",
                            authority.concise()
                        );
                    }
                } else {
                    debug!(
                        "Ignoring RandomnessDkgMessage from {:?} because of end of epoch",
                        authority.concise()
                    );
                }
                Ok(ConsensusTransactionResult::RandomnessConsensusMessage)
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::UserTransactionV1(attested_tx),
                ..
            }) => {
                let transaction = &attested_tx.transaction;
                if transaction.is_system_tx() {
                    warn!("UserTransactionV1 contains system transaction, ignoring");
                    return Ok(ConsensusTransactionResult::Ignored);
                }
                // TODO(#13170): remove with the flag. With it on, `verify_consensus_transaction`
                // already dropped this copy.
                if self.has_sent_end_of_publish(certificate_author)?
                    && !previously_deferred_tx_digests.contains_key(transaction.digest())
                {
                    // A validator that has sent EndOfPublish must not inject new user
                    // transactions. Previously-deferred transactions are excluded because
                    // consensus may replay them and they should still be processed.
                    warn!(
                        "[Byzantine authority] Authority {:?} sent a new UserTransactionV1 \
                         {:?} after it sent EndOfPublish message to consensus",
                        certificate_author.concise(),
                        transaction.digest()
                    );
                    return Ok(ConsensusTransactionResult::Ignored);
                }
                // TODO: re-think the epoch-switching flow
                if !self
                    .get_reconfig_state_read_lock_guard()
                    .should_accept_consensus_certs()
                    && !previously_deferred_tx_digests.contains_key(transaction.digest())
                {
                    debug!(
                        "Ignoring P-COOL transaction {:?} because of end of epoch",
                        transaction.digest()
                    );
                    return Ok(ConsensusTransactionResult::Ignored);
                }
                // TODO: verify that all the same validation actions are performed as for a
                // Certificate. Possibly extract common code to a separate
                // function to avoid code duplication.

                // Create `VerifiedExecutableTransaction` with `ConsensusOrdered` proof.
                // In contrast to `new_from_certificate` (the proof was authorized by 2f+1
                // pre-consensus signatures), the `ConsensusOrdered` certificate proof
                // is authorized by consensus ordering post owned-object conflict resolution.
                let attestation = match attested_tx.attestation.clone() {
                    Some(attestation) => AttestationSource::Attestation {
                        attestation,
                        sequenced_at: *consensus_index,
                    },
                    None => AttestationSource::Unattested,
                };
                let executable_tx = VerifiedExecutableAttestedTransaction::new(
                    VerifiedExecutableTransaction::new_unchecked(
                        ExecutableTransaction::new_from_data_and_sig(
                            transaction.data().clone(),
                            CertificateProof::ConsensusOrdered(self.epoch()),
                        ),
                    ),
                    attestation,
                );

                let scheduling_result = self.try_schedule(
                    &executable_tx,
                    commit_round,
                    dkg_failed,
                    generating_randomness,
                    previously_deferred_tx_digests,
                    shared_object_congestion_tracker,
                    dependency_state,
                    authority_metrics,
                );

                self.handle_scheduling_result(
                    scheduling_result,
                    executable_tx,
                    previously_deferred_tx_digests,
                    dkg_failed,
                    shared_object_congestion_tracker,
                    suggested_gas_price_calculator,
                    authority_metrics,
                )
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::OverloadNotificationV1(authority, _, percentage),
                ..
            }) => {
                if self
                    .get_reconfig_state_read_lock_guard()
                    .should_accept_consensus_certs()
                {
                    debug!(
                        "Received OverloadNotificationV1 from {:?} with percentage {}",
                        authority.concise(),
                        percentage
                    );
                    output.record_overload_notification(*authority, *percentage);
                } else {
                    debug!(
                        "Ignoring OverloadNotificationV1 from {:?} because of end of epoch",
                        authority.concise()
                    );
                }
                Ok(ConsensusTransactionResult::ConsensusMessage)
            }
            SequencedConsensusTransactionKind::External(ConsensusTransaction {
                kind: ConsensusTransactionKind::TransactionDenyRuleProposal(proposal),
                ..
            }) => {
                // The `enable_pcool_flow` feature gate is enforced in
                // `verify_consensus_transaction`, which filters every
                // sequenced transaction before it reaches this point.
                if !self
                    .get_reconfig_state_read_lock_guard()
                    .should_accept_consensus_certs()
                {
                    debug!(
                        "Ignoring TransactionDenyRuleProposal from {:?} because of end of epoch",
                        proposal.authority.concise()
                    );
                } else if self.should_record_deny_rule_proposal(proposal) {
                    debug!(
                        "Received TransactionDenyRuleProposal from {:?} with generation {}",
                        proposal.authority.concise(),
                        proposal.generation
                    );
                    output.record_deny_rule_proposal(proposal.clone());
                } else {
                    debug!(
                        "Ignoring TransactionDenyRuleProposal from {:?} with stale generation {}",
                        proposal.authority.concise(),
                        proposal.generation
                    );
                }
                Ok(ConsensusTransactionResult::ConsensusMessage)
            }
            SequencedConsensusTransactionKind::System(system_transaction) => {
                Ok(self.process_consensus_system_transaction(system_transaction))
            }
        }
    }

    /// Handles `SchedulingResult`, i.e., the output of the
    /// `self.try_schedule()` function, for the given
    /// `VerifiedExecutableTransaction`.
    fn handle_scheduling_result(
        &self,
        scheduling_result: SchedulingResult,
        verified_executable_tx: VerifiedExecutableAttestedTransaction,
        previously_deferred_tx_digests: &PreviouslyDeferredTransactions,
        dkg_failed: bool,
        shared_object_congestion_tracker: &mut SharedObjectCongestionTracker,
        suggested_gas_price_calculator: &mut SuggestedGasPriceCalculator,
        authority_metrics: &Arc<AuthorityMetrics>,
    ) -> IotaResult<ConsensusTransactionResult> {
        match scheduling_result {
            SchedulingResult::Defer(deferral_key, deferral_reason) => {
                debug!(
                    "Deferring verified executable transaction {:?} until {deferral_key:?}",
                    verified_executable_tx.digest(),
                );

                let deferral_result = match deferral_reason {
                    DeferralReason::RandomnessNotReady => {
                        // Always defer transaction due to randomness not ready.
                        // The wait records no price of its own. Where
                        // randomness-using transactions have their own deferral
                        // limit, it keeps the one an earlier deferral recorded.
                        let suggested_gas_price = self
                            .protocol_config()
                            .max_deferral_rounds_for_congestion_control_for_randomness_as_option()
                            .and_then(|_| {
                                previously_deferred_tx_digests.get(verified_executable_tx.digest())
                            })
                            .and_then(|(_, suggested_gas_price)| *suggested_gas_price);
                        ConsensusTransactionResult::Deferred {
                            deferral_key,
                            suggested_gas_price,
                        }
                    }
                    DeferralReason::Congestion(reason) => {
                        let reason_label = reason.metric_label();
                        authority_metrics
                            .consensus_handler_congested_transactions
                            .with_label_values(&[reason_label])
                            .inc();

                        let for_dependency =
                            matches!(reason, CongestionReason::PendingTransactionDependency);
                        let within_limit = transaction_deferral_within_limit(
                            &deferral_key,
                            self.max_deferral_rounds(&verified_executable_tx),
                        );
                        // A cancellation reported as a wait for the transaction
                        // dependency carries no suggested gas price.
                        let cancelled_for_dependency = for_dependency
                            && !within_limit
                            && self
                                .protocol_config
                                .report_pending_transaction_dependency_error();
                        let suggested_gas_price = if cancelled_for_dependency {
                            None
                        } else if for_dependency && within_limit {
                            // The transaction waits for its dependency, not for its own
                            // objects, so this deferral records no price of its own. It
                            // keeps the one an earlier deferral recorded, if any.
                            previously_deferred_tx_digests
                                .get(verified_executable_tx.digest())
                                .and_then(|(_, suggested_gas_price)| *suggested_gas_price)
                        } else if self
                            .protocol_config
                            .congestion_control_gas_price_feedback_mechanism()
                        {
                            let current_commit_suggested_gas_price = suggested_gas_price_calculator
                                .calculate_suggested_gas_price(&verified_executable_tx);

                            let suggested_gas_price = previously_deferred_tx_digests
                                .get(verified_executable_tx.digest())
                                .map_or_else(
                                    || current_commit_suggested_gas_price,
                                    |deferral_key_suggested_gas_price_pair| {
                                        deferral_key_suggested_gas_price_pair
                                            .1
                                            // If None, this could mean the transaction was
                                            // deferred due to randomness unavailable in
                                            // the previous round, but in the current
                                            // round, it gets deferred due to congestion.
                                            // Since this is the first round the
                                            // transaction is deferred due to congestion,
                                            // we return the suggested gas price from the
                                            // current round.
                                            .unwrap_or(current_commit_suggested_gas_price)
                                            .min(current_commit_suggested_gas_price)
                                    },
                                );

                            Some(suggested_gas_price)
                        } else {
                            None
                        };

                        if within_limit {
                            ConsensusTransactionResult::Deferred {
                                deferral_key,
                                suggested_gas_price,
                            }
                        } else {
                            // Cancel the transaction that has been deferred for too long.
                            authority_metrics
                                .consensus_handler_cancelled_transactions
                                .with_label_values(&[reason_label])
                                .inc();
                            debug!(
                                "Cancelling verified executable transaction {:?} with deferral \
                                    key {deferral_key:?} due to {reason:?}: actual gas price: {}, \
                                    suggested gas price: {suggested_gas_price:?}",
                                verified_executable_tx.digest(),
                                verified_executable_tx.transaction().gas_price(),
                            );

                            let cancellation = match reason {
                                CongestionReason::SharedObjectCongestion { congested_objects } => {
                                    CancelConsensusTransactionReason::SharedObjectCongestion {
                                        congested_objects,
                                        suggested_gas_price,
                                    }
                                }
                                CongestionReason::ExecutionWorkerCongestion => {
                                    CancelConsensusTransactionReason::ExecutionWorkerCongestion {
                                        suggested_gas_price,
                                    }
                                }
                                CongestionReason::PendingTransactionDependency
                                    if cancelled_for_dependency =>
                                {
                                    CancelConsensusTransactionReason::PendingTransactionDependency
                                }
                                // Without `report_pending_transaction_dependency_error`, a
                                // wait for the transaction dependency is reported as
                                // congestion: of all the shared inputs, or of the execution
                                // workers for a transaction without shared inputs.
                                CongestionReason::PendingTransactionDependency => {
                                    let shared_inputs: Vec<_> = verified_executable_tx
                                        .shared_input_objects()
                                        .iter()
                                        .map(|obj| obj.object_id)
                                        .collect();
                                    if shared_inputs.is_empty() {
                                        CancelConsensusTransactionReason::ExecutionWorkerCongestion {
                                            suggested_gas_price,
                                        }
                                    } else {
                                        CancelConsensusTransactionReason::SharedObjectCongestion {
                                            congested_objects: shared_inputs,
                                            suggested_gas_price,
                                        }
                                    }
                                }
                            };
                            // A suggested gas price is reported with congestion only.
                            if let CancelConsensusTransactionReason::SharedObjectCongestion {
                                suggested_gas_price: Some(suggested_gas_price),
                                ..
                            }
                            | CancelConsensusTransactionReason::ExecutionWorkerCongestion {
                                suggested_gas_price: Some(suggested_gas_price),
                            } = &cancellation
                            {
                                authority_metrics
                                    .consensus_handler_suggested_gas_price_increase
                                    .with_label_values(&[reason_label])
                                    .observe(suggested_gas_price.saturating_sub(
                                        verified_executable_tx.transaction().gas_price(),
                                    ) as f64);
                            }

                            ConsensusTransactionResult::Cancelled((
                                verified_executable_tx,
                                cancellation,
                            ))
                        }
                    }
                };

                Ok(deferral_result)
            }
            SchedulingResult::Schedule(start_time) => {
                if dkg_failed && verified_executable_tx.uses_randomness() {
                    debug!(
                        "Canceling randomness-using verified executable transaction {:?} because \
                            DKG failed",
                        verified_executable_tx.digest(),
                    );
                    authority_metrics
                        .consensus_handler_cancelled_transactions
                        .with_label_values(&["randomness_unavailable"])
                        .inc();

                    return Ok(ConsensusTransactionResult::Cancelled((
                        verified_executable_tx,
                        CancelConsensusTransactionReason::DkgFailed,
                    )));
                }

                // This transaction will be scheduled. We update the congestion
                // tracker (execution slots / worker slots) and the suggested
                // gas price calculator when it touches a shared object, when
                // execution-worker congestion control is active (every
                // transaction occupies an execution worker), or when the epoch
                // enables transaction dependencies (the tracker records when
                // every transaction ends, for the transactions that depend on
                // it).
                let worker_congestion_control_active = shared_object_congestion_tracker
                    .congestion_control_parameters()
                    .max_concurrent_execution_workers()
                    .is_some();
                if shared_object_congestion_tracker
                    .congestion_control_parameters()
                    .is_congestion_control_enabled()
                    && (verified_executable_tx.contains_shared_object()
                        || worker_congestion_control_active
                        || self.protocol_config.enable_transaction_dependencies())
                {
                    // We only need to do this if congestion control is enabled,
                    // since otherwise this bumping will panic as object execution
                    // slots are only initialized if
                    // `max_execution_duration_per_commit` is not `None`.
                    let bump_result = shared_object_congestion_tracker
                        .bump_object_execution_slots(&verified_executable_tx, start_time);

                    suggested_gas_price_calculator.update_congestion_info(bump_result);
                }

                Ok(ConsensusTransactionResult::Scheduled {
                    transaction: verified_executable_tx,
                    start_time,
                })
            }
        }
    }

    fn process_consensus_system_transaction(
        &self,
        system_transaction: &VerifiedExecutableTransaction,
    ) -> ConsensusTransactionResult {
        if !self.get_reconfig_state_read_lock_guard().should_accept_tx() {
            debug!(
                "Ignoring system transaction {:?} because of end of epoch",
                system_transaction.digest()
            );
            return ConsensusTransactionResult::IgnoredSystem;
        }

        // If needed we can support owned object system transactions as well...
        assert!(system_transaction.contains_shared_object());
        ConsensusTransactionResult::Scheduled {
            transaction: VerifiedExecutableAttestedTransaction::new(
                system_transaction.clone(),
                AttestationSource::Unattested,
            ),
            start_time: 0,
        }
    }

    pub(crate) fn write_pending_checkpoint(
        &self,
        output: &mut ConsensusCommitOutput,
        checkpoint: &PendingCheckpoint,
    ) -> IotaResult {
        assert!(
            !self.pending_checkpoint_exists(&checkpoint.height())?,
            "Duplicate pending checkpoint notification at height {:?}",
            checkpoint.height()
        );

        debug!(
            checkpoint_commit_height = checkpoint.height(),
            "Pending checkpoint has {} roots",
            checkpoint.roots().len(),
        );
        trace!(
            checkpoint_commit_height = checkpoint.height(),
            "Transaction roots for pending checkpoint: {:?}",
            checkpoint.roots()
        );

        output.insert_pending_checkpoint(checkpoint.clone());

        Ok(())
    }

    pub fn get_pending_checkpoints(
        &self,
        last: Option<CheckpointHeight>,
    ) -> IotaResult<Vec<(CheckpointHeight, PendingCheckpoint)>> {
        Ok(self
            .consensus_quarantine
            .read()
            .get_pending_checkpoints(last))
    }

    pub fn pending_checkpoint_exists(&self, index: &CheckpointHeight) -> IotaResult<bool> {
        Ok(self
            .consensus_quarantine
            .read()
            .pending_checkpoint_exists(index))
    }

    pub fn process_constructed_checkpoint(
        &self,
        commit_height: CheckpointHeight,
        content_info: NonEmpty<(CheckpointSummary, CheckpointContents)>,
    ) {
        // A build that fails before this point reads the user signatures
        // again when it retries.
        let removed_signatures: Vec<_> = {
            let mut user_sigs = self
                .consensus_output_cache
                .user_signatures_for_checkpoints
                .lock();
            content_info
                .iter()
                .flat_map(|(_, contents)| contents.iter())
                .filter_map(|digests| user_sigs.remove(&digests.transaction))
                .collect()
        };
        // Free the signatures without holding the lock the consensus handler
        // needs.
        drop(removed_signatures);

        let mut consensus_quarantine = self.consensus_quarantine.write();
        for (position_in_commit, (summary, transactions)) in content_info.into_iter().enumerate() {
            let sequence_number = summary.sequence_number;
            let summary = BuilderCheckpointSummary {
                summary,
                checkpoint_height: Some(commit_height),
                position_in_commit,
            };

            consensus_quarantine.insert_builder_summary(sequence_number, summary, transactions);
        }

        // Because builder can run behind state sync, the data may be immediately ready
        // to be committed.
        consensus_quarantine
            .commit(self)
            .expect("commit cannot fail");
    }

    /// Register genesis checkpoint in builder DB
    pub fn put_genesis_checkpoint_in_builder(
        &self,
        summary: &CheckpointSummary,
        contents: &CheckpointContents,
    ) -> IotaResult<()> {
        let sequence = summary.sequence_number;
        for transaction in contents.iter() {
            let digest = transaction.transaction;
            debug!(
                "Manually inserting genesis transaction in checkpoint DB: {:?}",
                digest
            );
            self.tables()?
                .builder_digest_to_checkpoint
                .insert(&digest, &sequence)?;
        }
        let builder_summary = BuilderCheckpointSummary {
            summary: summary.clone(),
            checkpoint_height: None,
            position_in_commit: 0,
        };
        self.tables()?
            .builder_checkpoint_summary
            .insert(&summary.sequence_number(), &builder_summary)?;
        Ok(())
    }

    pub fn last_built_checkpoint_builder_summary(
        &self,
    ) -> IotaResult<Option<BuilderCheckpointSummary>> {
        if let Some(summary) = self.consensus_quarantine.read().last_built_summary() {
            return Ok(Some(summary.clone()));
        }

        Ok(self
            .tables()?
            .builder_checkpoint_summary
            .safe_range_iter_reversed(..)
            .next()
            .transpose()?
            .map(|(_, s)| s))
    }

    pub fn last_built_checkpoint_summary(
        &self,
    ) -> IotaResult<Option<(CheckpointSequenceNumber, CheckpointSummary)>> {
        if let Some(BuilderCheckpointSummary { summary, .. }) =
            self.consensus_quarantine.read().last_built_summary()
        {
            let seq = summary.sequence_number();
            debug!(
                "returning last_built_summary from consensus quarantine: {:?}",
                seq
            );
            Ok(Some((seq, summary.clone())))
        } else {
            let seq = self
                .tables()?
                .builder_checkpoint_summary
                .safe_range_iter_reversed(..)
                .next()
                .transpose()?
                .map(|(seq, s)| (seq, s.summary));
            debug!(
                "returning last_built_summary from builder_checkpoint_summary: {:?}",
                seq
            );
            Ok(seq)
        }
    }

    /// The executed-checkpoint watermark the consensus quarantine flushes
    /// against. Unlike the checkpoint store's watermark it advances as soon as
    /// a checkpoint's effects are committed.
    pub fn highest_executed_checkpoint_for_testing(&self) -> CheckpointSequenceNumber {
        self.consensus_quarantine
            .read()
            .highest_executed_checkpoint()
    }

    pub fn get_built_checkpoint_builder_summary(
        &self,
        sequence: CheckpointSequenceNumber,
    ) -> IotaResult<Option<BuilderCheckpointSummary>> {
        if let Some(summary) = self.consensus_quarantine.read().get_built_summary(sequence) {
            return Ok(Some(summary.clone()));
        }

        Ok(self.tables()?.builder_checkpoint_summary.get(&sequence)?)
    }

    pub fn get_built_checkpoint_summary(
        &self,
        sequence: CheckpointSequenceNumber,
    ) -> IotaResult<Option<CheckpointSummary>> {
        Ok(self
            .get_built_checkpoint_builder_summary(sequence)?
            .map(|s| s.summary))
    }

    pub fn builder_included_transactions_in_checkpoint<'a>(
        &self,
        digests: impl Iterator<Item = &'a TransactionDigest>,
    ) -> IotaResult<Vec<bool>> {
        let digests: Vec<_> = digests.cloned().collect();
        let tables = self.tables()?;
        Ok(do_fallback_lookup(
            &digests,
            |digest| {
                let consensus_quarantine = self.consensus_quarantine.read();
                if consensus_quarantine.included_transaction_in_checkpoint(digest) {
                    CacheResult::Hit(true)
                } else {
                    CacheResult::Miss
                }
            },
            |remaining| {
                tables
                    .builder_digest_to_checkpoint
                    .multi_contains_keys(remaining)
                    .expect("db error")
            },
        ))
    }

    pub fn get_last_checkpoint_signature_index(&self) -> IotaResult<u64> {
        Ok(self
            .tables()?
            .pending_checkpoint_signatures
            .safe_range_iter_reversed(..)
            .next()
            .transpose()?
            .map(|((_, index), _)| index)
            .unwrap_or_default())
    }

    pub fn insert_checkpoint_signature(
        &self,
        checkpoint_seq: CheckpointSequenceNumber,
        index: u64,
        info: &CheckpointSignatureMessage,
    ) -> IotaResult<()> {
        Ok(self
            .tables()?
            .pending_checkpoint_signatures
            .insert(&(checkpoint_seq, index), info)?)
    }

    pub(crate) fn record_epoch_pending_certs_process_time_metric(&self) {
        if let Some(epoch_close_time) = *self.epoch_close_time.read() {
            self.metrics
                .epoch_pending_certs_processed_time_since_epoch_close_ms
                .set(epoch_close_time.elapsed().as_millis() as i64);
        }
    }

    pub fn record_end_of_message_quorum_time_metric(&self) {
        if let Some(epoch_close_time) = *self.epoch_close_time.read() {
            self.metrics
                .epoch_end_of_publish_quorum_time_since_epoch_close_ms
                .set(epoch_close_time.elapsed().as_millis() as i64);
        }
    }

    pub(crate) fn report_epoch_metrics_at_last_checkpoint(&self, stats: EpochStats) {
        if let Some(epoch_close_time) = *self.epoch_close_time.read() {
            self.metrics
                .epoch_last_checkpoint_created_time_since_epoch_close_ms
                .set(epoch_close_time.elapsed().as_millis() as i64);
        }
        info!(epoch=?self.epoch(), "Epoch statistics: checkpoint_count={:?}, transaction_count={:?}, total_gas_reward={:?}", stats.checkpoint_count, stats.transaction_count, stats.total_gas_reward);
        self.metrics
            .epoch_checkpoint_count
            .set(stats.checkpoint_count as i64);
        self.metrics
            .epoch_transaction_count
            .set(stats.transaction_count as i64);
        self.metrics
            .epoch_total_gas_reward
            .set(stats.total_gas_reward as i64);
    }

    pub fn record_epoch_reconfig_start_time_metric(&self) {
        if let Some(epoch_close_time) = *self.epoch_close_time.read() {
            self.metrics
                .epoch_reconfig_start_time_since_epoch_close_ms
                .set(epoch_close_time.elapsed().as_millis() as i64);
        }
    }

    fn record_reconfig_halt_duration_metric(&self) {
        if let Some(epoch_close_time) = *self.epoch_close_time.read() {
            self.metrics
                .epoch_validator_halt_duration_ms
                .set(epoch_close_time.elapsed().as_millis() as i64);
        }
    }

    pub(crate) fn record_epoch_first_checkpoint_creation_time_metric(&self) {
        self.metrics
            .epoch_first_checkpoint_created_time_since_epoch_begin_ms
            .set(self.epoch_open_time.elapsed().as_millis() as i64);
    }

    pub fn record_is_safe_mode_metric(&self, safe_mode: bool) {
        self.metrics.is_safe_mode.set(safe_mode as i64);
    }

    pub fn record_checkpoint_builder_is_safe_mode_metric(&self, safe_mode: bool) {
        if safe_mode {
            // allow tests to inject a panic here.
            fail_point!("record_checkpoint_builder_is_safe_mode_metric");
        }
        self.metrics
            .checkpoint_builder_advance_epoch_is_safe_mode
            .set(safe_mode as i64)
    }

    fn record_epoch_total_duration_metric(&self) {
        self.metrics
            .epoch_total_duration
            .set(self.epoch_open_time.elapsed().as_millis() as i64);
    }

    pub fn clear_signature_cache(&self) {
        self.signature_verifier.clear_signature_cache();
    }

    pub(crate) fn check_all_executed_transactions_in_checkpoint(&self) {
        let uncheckpointed_transactions = self
            .consensus_output_cache
            .get_uncheckpointed_transactions();

        if uncheckpointed_transactions.is_empty() {
            info!("Verified that all executed transactions are in a checkpoint");
            return;
        }

        // TODO: should this be debug_fatal? Its potentially very serious in that it
        // could indicate that we broke the checkpoint inclusion guarantee, but
        // we won't be able to do anything about it if it happens.
        fatal!(
            "The following transactions were neither reverted nor checkpointed: {:?}",
            uncheckpointed_transactions
        );
    }

    /// Loads the stored transaction debts of `digests` from the consensus
    /// quarantine, as `(round, debt)`.
    #[cfg(test)]
    pub(crate) fn load_stored_transaction_debts_for_testing(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<(CommitRound, u64)>> {
        self.consensus_quarantine
            .read()
            .load_stored_transaction_debts_for_testing(digests)
    }

    // Only for testing purposes. Loads initial object debts from the consensus
    // quarantine.
    #[cfg(test)]
    pub(crate) fn load_stored_object_debts_for_testing(
        &self,
        for_randomness: bool,
        object_ids: &[ObjectId],
    ) -> IotaResult<Vec<Option<CongestionPerObjectDebt>>> {
        self.consensus_quarantine
            .read()
            .load_stored_object_debts_for_testing(for_randomness, object_ids)
    }

    /// The execution-worker debt row in the epoch tables, with the round
    /// that recorded it. Debt of commits still in the quarantine is not
    /// there.
    #[cfg(test)]
    pub(crate) fn stored_worker_debt_for_testing(
        &self,
    ) -> IotaResult<
        Option<(
            CommitRound,
            crate::authority::shared_object_congestion_tracker::WorkerDebtSlots,
        )>,
    > {
        Ok(self
            .tables()?
            .congestion_control_worker_debt
            .get(&SINGLETON_KEY)?
            .map(CongestionWorkerDebt::into_v1))
    }

    #[cfg(test)]
    pub(crate) fn insert_dropped_digests_for_testing(
        &self,
        dropped: &[(TransactionDigest, IotaError)],
    ) {
        self.dropped_tx_status_cache.insert_and_notify(dropped);
    }
}

impl ExecutionComponents {
    fn new(
        protocol_config: &ProtocolConfig,
        store: Arc<dyn BackingPackageStore + Send + Sync>,
        metrics: Arc<ResolverMetrics>,
        // Keep this as a parameter for possible future use
        _expensive_safety_check_config: &ExpensiveSafetyCheckConfig,
    ) -> Self {
        let silent = true;
        let executor = iota_execution::executor(protocol_config, silent, None)
            .expect("Creating an executor should not fail here");

        let module_cache = Arc::new(SyncModuleCache::new(ResolverWrapper::new(
            store,
            metrics.clone(),
        )));
        Self {
            executor,
            module_cache,
            metrics,
        }
    }

    pub(crate) fn metrics(&self) -> Arc<ResolverMetrics> {
        self.metrics.clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LockDetailsWrapper {
    V1(TransactionDigest),
}

impl LockDetailsWrapper {
    pub fn migrate(self) -> Self {
        // TODO: when there are multiple versions, we must iteratively migrate from
        // version N to N+1 until we arrive at the latest version
        self
    }

    // Always returns the most recent version. Older versions are migrated to the
    // latest version at read time, so there is never a need to access older
    // versions.
    pub fn inner(&self) -> &LockDetails {
        match self {
            Self::V1(v1) => v1,

            // can remove #[expect] when there are multiple versions
            #[expect(unreachable_patterns)]
            _ => panic!("lock details should have been migrated to latest version at read time"),
        }
    }
    pub fn into_inner(self) -> LockDetails {
        match self {
            Self::V1(v1) => v1,

            // can remove #[expect] when there are multiple versions
            #[expect(unreachable_patterns)]
            _ => panic!("lock details should have been migrated to latest version at read time"),
        }
    }
}

pub type LockDetails = TransactionDigest;

impl From<LockDetails> for LockDetailsWrapper {
    fn from(details: LockDetails) -> Self {
        // always use latest version.
        LockDetailsWrapper::V1(details)
    }
}

/// The union of two deny rule sets: an entry or switch is active when it is
/// active in either. Enforcement combines the mirrored on-chain state with
/// the current epoch's aggregate this way, so on-chain rules keep applying
/// before their supporters have re-announced.
pub(crate) fn union_deny_rule_sets(mut rules: DenyRuleSet, other: &DenyRuleSet) -> DenyRuleSet {
    rules
        .denied_addresses
        .extend(other.denied_addresses.iter().copied());
    rules
        .denied_objects
        .extend(other.denied_objects.iter().copied());
    rules
        .denied_packages
        .extend(other.denied_packages.iter().copied());
    rules.package_publish_disabled |= other.package_publish_disabled;
    rules.package_upgrade_disabled |= other.package_upgrade_disabled;
    rules.shared_object_disabled |= other.shared_object_disabled;
    rules.user_transaction_disabled |= other.user_transaction_disabled;
    rules.receiving_objects_disabled |= other.receiving_objects_disabled;
    rules.move_authenticator_disabled |= other.move_authenticator_disabled;
    rules
}

/// Computes the `TransactionDenyRulesUpdate` transactions that bring the
/// on-chain object from `mirror` towards `aggregate`: additions and switch
/// activations always, removals and switch deactivations only for the part of
/// `mirror` in `removable`. A delta larger than `max_entries_per_tx` is split
/// into disjoint chunks of the sorted delta, each carrying the absolute switch
/// states. Returns the chunks (empty when the object is up to date) and the
/// state the object holds once they have executed, which is the next mirror.
/// Pure, so every validator derives the same transactions at the same commit.
pub(crate) fn compute_deny_rule_update_chunks(
    aggregate: &DenyRuleSet,
    mirror: &DenyRuleSet,
    removable: &DenyRuleSet,
    max_entries_per_tx: usize,
    epoch: EpochId,
    round: u64,
    deny_rules_obj_initial_shared_version: Version,
) -> (Vec<TransactionDenyRulesUpdate>, DenyRuleSet) {
    let switch = |aggregate_switch: bool, mirror_switch: bool, removable_switch: bool| {
        aggregate_switch || (mirror_switch && !removable_switch)
    };
    fn removed<T: Ord + Copy>(
        mirror: &BTreeSet<T>,
        aggregate: &BTreeSet<T>,
        removable: &BTreeSet<T>,
    ) -> BTreeSet<T> {
        mirror
            .difference(aggregate)
            .filter(|entry| removable.contains(entry))
            .copied()
            .collect()
    }
    let delta = TransactionDenyRulesUpdate {
        epoch,
        round,
        added_addresses: aggregate
            .denied_addresses
            .difference(&mirror.denied_addresses)
            .copied()
            .collect(),
        removed_addresses: removed(
            &mirror.denied_addresses,
            &aggregate.denied_addresses,
            &removable.denied_addresses,
        ),
        added_objects: aggregate
            .denied_objects
            .difference(&mirror.denied_objects)
            .copied()
            .collect(),
        removed_objects: removed(
            &mirror.denied_objects,
            &aggregate.denied_objects,
            &removable.denied_objects,
        ),
        added_packages: aggregate
            .denied_packages
            .difference(&mirror.denied_packages)
            .copied()
            .collect(),
        removed_packages: removed(
            &mirror.denied_packages,
            &aggregate.denied_packages,
            &removable.denied_packages,
        ),
        package_publish_disabled: switch(
            aggregate.package_publish_disabled,
            mirror.package_publish_disabled,
            removable.package_publish_disabled,
        ),
        package_upgrade_disabled: switch(
            aggregate.package_upgrade_disabled,
            mirror.package_upgrade_disabled,
            removable.package_upgrade_disabled,
        ),
        shared_object_disabled: switch(
            aggregate.shared_object_disabled,
            mirror.shared_object_disabled,
            removable.shared_object_disabled,
        ),
        user_transaction_disabled: switch(
            aggregate.user_transaction_disabled,
            mirror.user_transaction_disabled,
            removable.user_transaction_disabled,
        ),
        receiving_objects_disabled: switch(
            aggregate.receiving_objects_disabled,
            mirror.receiving_objects_disabled,
            removable.receiving_objects_disabled,
        ),
        move_authenticator_disabled: switch(
            aggregate.move_authenticator_disabled,
            mirror.move_authenticator_disabled,
            removable.move_authenticator_disabled,
        ),
        deny_rules_obj_initial_shared_version,
    };

    // The object state once the delta has executed.
    let target = DenyRuleSet {
        denied_addresses: mirror
            .denied_addresses
            .union(&delta.added_addresses)
            .filter(|key| !delta.removed_addresses.contains(key))
            .copied()
            .collect(),
        denied_objects: mirror
            .denied_objects
            .union(&delta.added_objects)
            .filter(|key| !delta.removed_objects.contains(key))
            .copied()
            .collect(),
        denied_packages: mirror
            .denied_packages
            .union(&delta.added_packages)
            .filter(|key| !delta.removed_packages.contains(key))
            .copied()
            .collect(),
        package_publish_disabled: delta.package_publish_disabled,
        package_upgrade_disabled: delta.package_upgrade_disabled,
        shared_object_disabled: delta.shared_object_disabled,
        user_transaction_disabled: delta.user_transaction_disabled,
        receiving_objects_disabled: delta.receiving_objects_disabled,
        move_authenticator_disabled: delta.move_authenticator_disabled,
    };

    let switches_changed = delta.package_publish_disabled != mirror.package_publish_disabled
        || delta.package_upgrade_disabled != mirror.package_upgrade_disabled
        || delta.shared_object_disabled != mirror.shared_object_disabled
        || delta.user_transaction_disabled != mirror.user_transaction_disabled
        || delta.receiving_objects_disabled != mirror.receiving_objects_disabled
        || delta.move_authenticator_disabled != mirror.move_authenticator_disabled;
    let entry_count = delta.added_addresses.len()
        + delta.removed_addresses.len()
        + delta.added_objects.len()
        + delta.removed_objects.len()
        + delta.added_packages.len()
        + delta.removed_packages.len();
    if entry_count == 0 && !switches_changed {
        return (Vec::new(), target);
    }

    // Deterministic chunking: cut each (already sorted) delta set into runs,
    // filling one chunk to the limit before starting the next.
    let max_entries_per_tx = max_entries_per_tx.max(1);
    let chunk_count = entry_count.div_ceil(max_entries_per_tx).max(1);
    let empty = TransactionDenyRulesUpdate {
        added_addresses: BTreeSet::new(),
        removed_addresses: BTreeSet::new(),
        added_objects: BTreeSet::new(),
        removed_objects: BTreeSet::new(),
        added_packages: BTreeSet::new(),
        removed_packages: BTreeSet::new(),
        ..delta
    };
    let mut chunks = vec![empty; chunk_count];
    let mut slot = 0;
    {
        let mut fill =
            |set: BTreeSet<Address>,
             select: fn(&mut TransactionDenyRulesUpdate) -> &mut BTreeSet<Address>| {
                for key in set {
                    select(&mut chunks[slot / max_entries_per_tx]).insert(key);
                    slot += 1;
                }
            };
        fill(delta.added_addresses, |chunk| &mut chunk.added_addresses);
        fill(delta.removed_addresses, |chunk| {
            &mut chunk.removed_addresses
        });
    }
    {
        let mut fill =
            |set: BTreeSet<ObjectId>,
             select: fn(&mut TransactionDenyRulesUpdate) -> &mut BTreeSet<ObjectId>| {
                for key in set {
                    select(&mut chunks[slot / max_entries_per_tx]).insert(key);
                    slot += 1;
                }
            };
        fill(delta.added_objects, |chunk| &mut chunk.added_objects);
        fill(delta.removed_objects, |chunk| &mut chunk.removed_objects);
        fill(delta.added_packages, |chunk| &mut chunk.added_packages);
        fill(delta.removed_packages, |chunk| &mut chunk.removed_packages);
    }

    (chunks, target)
}
