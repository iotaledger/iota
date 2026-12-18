// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    vec,
};

use arc_swap::{ArcSwap, Guard};
use async_trait::async_trait;
use authority_per_epoch_store::TxLockGuard;
pub use authority_store::{AuthorityStore, ResolverWrapper, UpdateType};
use fastcrypto::{
    encoding::{Base58, Encoding},
    hash::MultisetHash,
};
use iota_common::{debug_fatal, fatal};
use iota_config::{
    NodeConfig,
    genesis::Genesis,
    node::{AuthorityOverloadConfig, ExpensiveSafetyCheckConfig, StateDebugDumpConfig},
};
use iota_framework::{BuiltInFramework, SystemPackage as FrameworkSystemPackage};
use iota_json_rpc_types::{EventFilter, IotaEvent, IotaObjectDataFilter, TransactionFilter};
use iota_macros::{fail_point, fail_point_async, fail_point_if};
use iota_metrics::{
    TX_TYPE_SHARED_OBJ_TX, TX_TYPE_SINGLE_WRITER_TX, monitored_scope, spawn_monitored_task,
};
use iota_sdk_types::{
    Address, CheckpointCommitment, CheckpointContents, CheckpointContentsDigest, CheckpointDigest,
    CheckpointSummary, Digest, EndOfEpochTransactionKind, Event, ExecutionStatus, GasCostSummary,
    InputSharedObject, MoveAuthenticator, ObjectDigest, ObjectId, ObjectReference, RandomnessRound,
    SenderSignedTransaction, StructTag, SystemPackage, Transaction, TransactionDigest,
    TransactionEffects, TransactionEffectsDigest, TransactionEvents, TransactionKind, TypeTag,
    Version,
    crypto::{Intent, IntentScope},
};
use iota_storage::{
    key_value_store::{
        KVStoreTransactionData, TransactionKeyValueStore, TransactionKeyValueStoreTrait,
    },
    key_value_store_metrics::KeyValueStoreMetrics,
};
use iota_traffic_controller::{TrafficController, metrics::TrafficControllerMetrics};
use iota_transaction_checks::VerifierLimitsSource;
#[cfg(msim)]
use iota_types::committee::CommitteeTrait;
use iota_types::{
    account_abstraction::authenticator_function::{
        AuthenticatorFunctionRef, AuthenticatorFunctionRefForExecution,
        MoveAuthenticatorForExecution, MoveAuthenticatorsForExecution,
        authenticator_function_ref_v1_from_dynamic_field_object,
        derive_authenticator_function_ref_v1_dynamic_field_id, extract_auth_fun_refs,
    },
    attestation::{AttestationRecord, AttestationVerdict, GasOwnerPays},
    auth_context::AuthContextData,
    base_types::{AuthorityName, ConciseableName, VersionNumber},
    committee::{Committee, EpochId, ProtocolVersion},
    crypto::{AggregateAuthorityPublicKey, AuthoritySignInfo, AuthoritySignature, Signer},
    deny_list_v1::{check_coin_deny_list_v1, coin_types_for_denylist_check},
    deny_rule_governance::DenyRuleConfig,
    digests::ChainIdentifier,
    dynamic_field::{self, DynamicFieldInfo},
    effects::{
        SignedTransactionEffects, TransactionEffectsAPI, TransactionEffectsExt,
        VerifiedSignedTransactionEffects,
    },
    error::{ExecutionError, ExecutionErrorKind, IotaError, IotaResult, UserInputError},
    event::{EventID, SystemEpochInfoEvent},
    executable_transaction::VerifiedExecutableTransaction,
    execution_config_utils::to_binary_config,
    fp_ensure,
    gas::IotaGasStatus,
    gas_coin::mock_simulation_gas_coin,
    inner_temporary_store::InnerTemporaryStore,
    iota_system_state::{
        IotaSystemState, IotaSystemStateTrait,
        epoch_start_iota_system_state::EpochStartSystemStateTrait, get_iota_system_state,
    },
    layout_resolver::into_struct_layout,
    message_envelope::Message,
    messages_checkpoint::{
        CertifiedCheckpointSummary, CheckpointContentsExt, CheckpointRequest, CheckpointResponse,
        CheckpointSequenceNumber, CheckpointSummaryResponse, CheckpointTimestamp,
        ECMHLiveObjectSetDigest, VerifiedCheckpoint,
    },
    messages_consensus::AuthorityCapabilitiesV1,
    messages_grpc::{
        HandleTransactionResponse, LayoutGenerationOption, ObjectInfoRequest,
        ObjectInfoRequestKind, ObjectInfoResponse, TransactionInfoRequest, TransactionInfoResponse,
        TransactionStatus,
    },
    metrics::{BytecodeVerifierMetrics, LimitsMetrics},
    move_authenticator::MoveAuthenticatorExt,
    object::{Object, ObjectRead, ObjectSet, PastObjectRead},
    storage::{
        BackingPackageStore, BackingStore, InputKey, ObjectKey, ObjectOrTombstone, ObjectStore,
        OwnedObjectCursor, PageSnapshotRef, TrackingBackingStore,
    },
    supported_protocol_versions::{
        ProtocolConfig, SupportedProtocolVersions, SupportedProtocolVersionsWithHashes,
    },
    traffic_control::{PolicyConfig, TrafficControlReconfigParams},
    transaction::*,
    transaction_executor::{InputCheckRules, SimulateTransactionResult, VmChecks},
};
use itertools::Itertools;
use move_binary_format::{CompiledModule, binary_config::BinaryConfig};
use move_core_types::{
    account_address::AccountAddress, annotated_value::MoveStructLayout, language_storage::ModuleId,
};
use parking_lot::Mutex;
use prometheus_filtered::{
    Histogram, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, MetricLevel,
    Registry, register_histogram_vec_with_registry, register_histogram_with_registry,
    register_int_counter_vec_with_registry, register_int_counter_with_registry,
    register_int_gauge_vec_with_registry, register_int_gauge_with_registry,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tap::TapFallible;
use tokio::{
    sync::{Notify, RwLock, mpsc, mpsc::unbounded_channel, oneshot, watch},
    task::JoinHandle,
};
use tracing::{debug, error, info, instrument, trace, warn};
use typed_store::TypedStoreError;

use self::{attestation::attestation_record, authority_store::ExecutionLockWriteGuard};
#[cfg(msim)]
pub use crate::checkpoints::checkpoint_executor::utils::{
    CheckpointTimeoutConfig, init_checkpoint_timeout_config,
};
use crate::{
    authority::{
        attestation_semaphore::{AttestationPermit, AttestationSemaphore},
        authority_per_epoch_store::{AuthorityPerEpochStore, TxGuard},
        authority_per_epoch_store_pruner::AuthorityPerEpochStorePruner,
        authority_store::{ExecutionLockReadGuard, ObjectLockStatus},
        epoch_start_configuration::{EpochStartConfigTrait, EpochStartConfiguration},
        historic_ledger::HistoricLedger,
        historic_objects::HistoricObjects,
        object_retention::{ObjectRetention, ObjectRetentionGuard},
        shared_object_version_manager::{AssignedVersions, Schedulable},
    },
    authority_client::NetworkAuthorityClient,
    checkpoints::{CheckpointBuilderError, CheckpointBuilderResult, CheckpointStore},
    congestion_tracker::CongestionTracker,
    consensus_adapter::{ConsensusAdapter, InflightSlot},
    epoch::committee_store::CommitteeStore,
    epoch_buckets::PrunedBuckets,
    epoch_end_db_snapshot::{EpochEndDbSnapshotHandle, HandOver},
    execution_cache::{
        CheckpointCache, ExecutionCacheCommit, ExecutionCacheReconfigAPI,
        ExecutionCacheTraitPointers, ExecutionCacheWrite, ObjectCacheRead, StateSyncAPI,
        TransactionCacheRead,
    },
    execution_driver::execution_process,
    execution_scheduler::{
        ExecutionSchedulerAPI, ExecutionSchedulerWrapper, transaction_dependency_input_key,
        transaction_manager::AttestationSource,
    },
    global_state_hasher::{GlobalStateHashStore, GlobalStateHasher},
    metrics::{LatencyObserver, RateTracker},
    module_cache_metrics::ResolverMetrics,
    overload_monitor::{
        AuthorityOverloadInfo, compute_graduated_load_shedding_percentage,
        overload_monitor_accept_tx,
    },
    post_consensus_input_reader::{
        AccountVerdict, ClaimedAddressAtHorizon, InputResolution, ReceivingObjectsResolution,
        ValidationAtCommit, ValidationInputsAtCommit,
        reader::{CommitIndexedReader, DenyListAtCommit},
    },
    post_consensus_validation::plain_signed_addresses,
    rpc_indexes::{
        RpcIndexesStore,
        jsonrpc_api::{
            CachingLayoutResolver, OwnedCoinsPage, OwnedObjectsPage, try_create_dynamic_field_info,
        },
        schema::{IndexGroup, OwnerTypeFilter},
    },
    stake_aggregator::StakeAggregator,
    transaction_input_loader::TransactionInputLoader,
    transaction_outputs::TransactionOutputs,
    validator_tx_finalizer::ValidatorTxFinalizer,
};

#[cfg(test)]
#[path = "unit_tests/authority_tests.rs"]
pub mod authority_tests;

#[cfg(test)]
#[path = "unit_tests/transaction_tests.rs"]
pub mod transaction_tests;

#[cfg(test)]
#[path = "unit_tests/batch_transaction_tests.rs"]
mod batch_transaction_tests;

#[cfg(test)]
#[path = "unit_tests/move_integration_tests.rs"]
pub mod move_integration_tests;

#[cfg(test)]
#[path = "unit_tests/gas_tests.rs"]
mod gas_tests;

#[cfg(test)]
#[path = "unit_tests/batch_verification_tests.rs"]
mod batch_verification_tests;

#[cfg(test)]
#[path = "unit_tests/coin_deny_list_tests.rs"]
mod coin_deny_list_tests;

#[cfg(test)]
#[path = "unit_tests/pre_execution_failure_tests.rs"]
mod pre_execution_failure_tests;

#[cfg(test)]
#[path = "unit_tests/cancelled_move_authenticator_tests.rs"]
mod cancelled_move_authenticator_tests;

#[cfg(test)]
#[path = "unit_tests/move_authenticator_attestation_tests.rs"]
mod move_authenticator_attestation_tests;

#[cfg(test)]
#[path = "unit_tests/transaction_dependency_execution_tests.rs"]
mod transaction_dependency_execution_tests;

#[cfg(test)]
#[path = "unit_tests/auth_unit_test_utils.rs"]
pub mod auth_unit_test_utils;

#[cfg(test)]
#[path = "unit_tests/abstract_account_test_utils.rs"]
pub mod abstract_account_test_utils;

#[cfg(test)]
#[path = "unit_tests/attestation_test_utils.rs"]
pub mod attestation_test_utils;

#[cfg(test)]
#[path = "unit_tests/attestation_verdict_tests.rs"]
mod attestation_verdict_tests;

#[cfg(any(test, feature = "test-utils"))]
pub mod authority_test_utils;

pub(crate) mod attestation;
pub(crate) mod attestation_semaphore;
mod attestation_verdict;
pub mod authority_per_epoch_store;
pub mod authority_per_epoch_store_pruner;

pub mod authority_store_tables;
pub mod authority_store_types;
pub mod epoch_markers;
pub mod epoch_start_configuration;
pub mod historic_ledger;
pub mod historic_objects;
pub mod object_retention;
pub mod shared_object_congestion_tracker;
pub mod shared_object_version_manager;
pub mod suggested_gas_price_calculator;
#[cfg(any(test, feature = "test-utils"))]
pub mod test_authority_builder;
pub mod transaction_deferral;

pub(crate) mod authority_store;
pub mod backpressure;
pub(crate) mod dropped_tx_status_cache;

/// Prometheus metrics which can be displayed in Grafana, queried and alerted on
pub struct AuthorityMetrics {
    tx_orders: IntCounter,
    total_certs: IntCounter,
    total_cert_attempts: IntCounter,
    total_effects: IntCounter,
    pub shared_obj_tx: IntCounter,
    sponsored_tx: IntCounter,
    tx_already_processed: IntCounter,
    num_input_objs: Histogram,
    num_shared_objects: Histogram,
    batch_size: Histogram,

    authority_state_handle_transaction_latency: Histogram,

    execute_certificate_latency_single_writer: Histogram,
    execute_certificate_latency_shared_object: Histogram,

    internal_execution_latency: Histogram,
    /// Number of times the validator refused to report effects (signed or
    /// unsigned, labeled by RPC surface) because it had previously signed
    /// different effects for the same transaction.
    signed_effects_equivocation_prevented: IntCounterVec,
    execution_load_input_objects_latency: Histogram,
    prepare_certificate_latency: Histogram,
    commit_certificate_latency: Histogram,
    epoch_end_db_snapshot_handover_latency: Histogram,
    epoch_end_db_snapshots_skipped: IntCounter,

    pub(crate) transaction_manager_num_enqueued_certificates: IntCounterVec,
    pub(crate) transaction_manager_num_missing_objects: IntGauge,
    pub(crate) transaction_manager_num_pending_certificates: IntGauge,
    pub(crate) transaction_manager_num_executing_certificates: IntGauge,
    pub(crate) transaction_manager_num_ready: IntGauge,
    pub(crate) transaction_manager_object_cache_size: IntGauge,
    pub(crate) transaction_manager_object_cache_hits: IntCounter,
    pub(crate) transaction_manager_object_cache_misses: IntCounter,
    pub(crate) transaction_manager_object_cache_evictions: IntCounter,
    pub(crate) transaction_manager_package_cache_size: IntGauge,
    pub(crate) transaction_manager_package_cache_hits: IntCounter,
    pub(crate) transaction_manager_package_cache_misses: IntCounter,
    pub(crate) transaction_manager_package_cache_evictions: IntCounter,
    pub(crate) transaction_manager_executed_transaction_cache_size: IntGauge,
    pub(crate) transaction_manager_executed_transaction_cache_hits: IntCounter,
    pub(crate) transaction_manager_executed_transaction_cache_misses: IntCounter,
    pub(crate) transaction_manager_transaction_queue_age_s: Histogram,

    pub(crate) execution_driver_executed_transactions: IntCounter,
    pub(crate) execution_driver_dispatch_queue: IntGauge,
    pub(crate) execution_queueing_delay_s: Histogram,
    pub(crate) prepare_cert_gas_latency_ratio: Histogram,
    pub(crate) execution_gas_latency_ratio: Histogram,

    /// Modified objects whose pre-image was neither an input nor a read
    /// object of the transaction, and so was not moved to the historic store.
    pub(crate) superseded_capture_misses: IntCounter,

    pub(crate) skipped_consensus_txns: IntCounter,
    pub(crate) skipped_consensus_txns_cache_hit: IntCounter,

    /// Per store, the oldest epoch whose history the node still holds,
    /// published each time an expiry runs with retention on. Not advancing
    /// across epochs means expiry is stuck.
    pub(crate) historic_bucket_earliest_retained_epoch: IntGaugeVec,
    /// Per store, how long the expiries that dropped a bucket took.
    pub(crate) historic_bucket_expiry_duration: HistogramVec,

    pub(crate) authority_overload_status: IntGauge,
    /// Percentage of transactions shed due to consensus queue length.
    pub(crate) consensus_queue_load_shedding_percentage: IntGauge,
    /// This authority's locally computed load shedding percentage, taken as the
    /// max of its latency/rate-based, transaction-manager-queue-based, and
    /// writeback-cache-backpressure signals.
    pub(crate) local_post_consensus_load_shedding_percentage: IntGauge,

    pub(crate) transaction_overload_sources: IntCounterVec,

    /// Number of attestation dry runs running now, each counted from the
    /// checks before it until it has ended and its transaction holds its soft
    /// locks.
    pub(crate) attestations_in_progress: IntGauge,
    /// Number of submissions waiting for a free attestation dry run.
    pub(crate) attestations_waiting: IntGauge,
    /// Number of submissions rejected since the node started. A submission is
    /// rejected when every attestation dry run is taken and the queue is full
    /// or the wait for one is too long.
    pub(crate) attestations_rejected_total: IntCounter,
    /// How long submissions waited for a free attestation dry run, near zero
    /// when one was free. Rejected submissions are not recorded.
    pub(crate) attestation_permit_wait: Histogram,
    /// Number of attestation dry runs that took the soft locks of their
    /// transaction, since the node started.
    pub(crate) attestation_dry_runs_total: IntCounter,

    /// Checkpoint-inclusion waits that timed out before the RPC indexes
    /// caught up.
    pub(crate) checkpoint_inclusion_index_wait_timeouts: IntCounter,

    // Consensus handler metrics
    pub consensus_handler_processed: IntCounterVec,
    pub consensus_handler_transaction_sizes: HistogramVec,
    pub consensus_handler_num_low_scoring_authorities: IntGauge,
    pub consensus_handler_scores: IntGaugeVec,
    pub consensus_handler_deferred_transactions: IntCounter,
    /// Transactions deferred or cancelled at sequencing for congestion, by
    /// `reason`: `shared_object_congestion`, `execution_worker_congestion`, or
    /// `transaction_dependency` for a wait for the transaction dependency.
    pub consensus_handler_congested_transactions: IntCounterVec,
    pub consensus_handler_dependency_deferred_transactions: IntCounter,
    /// Transactions cancelled at sequencing, by `reason`: the three reasons
    /// above or `randomness_unavailable`.
    pub consensus_handler_cancelled_transactions: IntCounterVec,
    /// Transactions the most recent consensus commit deferred to a later one.
    pub(crate) consensus_handler_commit_deferred_transactions: IntGauge,
    /// For each transaction cancelled for congestion, its suggested gas price
    /// minus its own gas price (0 when the suggestion is not higher), by the
    /// same `reason` as the counters above.
    pub(crate) consensus_handler_suggested_gas_price_increase: HistogramVec,
    /// Execution-worker debt carried out of the most recent consensus commit:
    /// over all workers, the estimated execution duration scheduled past the
    /// per-commit limit. 0 when execution-worker congestion control is off.
    pub(crate) consensus_handler_execution_worker_debt: IntGauge,
    /// Number of user transactions dropped during a consensus commit because
    /// post-consensus conflict/lock validation rejected them. Distinct from
    /// `consensus_handler_load_shedding_dropped_transactions`.
    pub consensus_handler_validation_dropped_transactions: IntCounter,
    /// Results of the commit-indexed reader in post-consensus validation, by
    /// result (keep, drop or missing) and the reason that decided it. Only with
    /// the P-COOL flow on.
    pub consensus_handler_validation_reader_verdicts: IntCounterVec,
    /// Transactions whose inputs post-consensus validation read, by when:
    /// `ahead` of the validation loop and used by it, `inline` in the loop,
    /// or `unused`, read ahead for a transaction the loop dropped before
    /// its inputs mattered. Only with the P-COOL flow on.
    pub consensus_handler_validation_input_reads: IntCounterVec,
    /// The commit being validated minus the highest fully executed commit, set
    /// once per commit. Only with the P-COOL flow on.
    pub consensus_handler_commit_execution_lag: IntGauge,
    /// Attested transactions that passed post-consensus validation, by
    /// attestation kind; a deferred transaction counts again when reloaded.
    pub(crate) consensus_handler_validation_attested_transactions: IntCounterVec,
    /// Attested transactions dropped by post-consensus validation because
    /// their attestor is cut off for the rest of the epoch.
    pub(crate) consensus_handler_validation_attestor_cut_off_transactions: IntCounter,
    /// Attested transactions that were cancelled at sequencing, by attestor's
    /// hostname, by whether the gas owner was charged, and by `reason`: the
    /// value that [`cancellation_metric_label()`] returns for their execution
    /// status. A transaction this validator executes from a checkpoint is not
    /// counted.
    pub(crate) cancelled_attested_transactions: IntCounterVec,
    /// Number of verdicts on the attestations of the transactions this node
    /// executed, by attestor's hostname and by verdict: the verdict the node
    /// reached itself, or the certified one for a transaction it executed
    /// from a checkpoint. A `Valid` verdict is not certified, so it is not
    /// counted for a transaction executed from a checkpoint.
    pub(crate) attestation_verdicts_total: IntCounterVec,
    /// Sum of the units of the `Refuted` verdicts that
    /// `attestation_verdicts_total` counts, by attestor's hostname.
    pub(crate) attestation_refuted_units: IntCounterVec,
    /// Number of user transactions dropped during a consensus commit by
    /// post-consensus load shedding, i.e. probabilistically rejected at the
    /// quorum `consensus_handler_load_shedding_percentage` rate.
    pub consensus_handler_load_shedding_dropped_transactions: IntCounter,
    /// Stake-weighted quorum (2f+1) load shedding percentage enforced on user
    /// transactions in the most recent consensus commit. This is the cluster
    /// value actually applied post-consensus, as opposed to this authority's
    /// own `authority_load_shedding_percentage`. 0 when the P-COOL flow is
    /// disabled.
    pub consensus_handler_load_shedding_percentage: IntGauge,
    pub consensus_handler_max_object_costs: IntGaugeVec,
    pub consensus_committed_subdags: IntCounterVec,
    pub consensus_committed_messages: IntGaugeVec,
    pub consensus_committed_user_transactions: IntGaugeVec,
    pub consensus_handler_leader_round: IntGauge,
    pub consensus_calculated_throughput: IntGauge,
    pub consensus_calculated_throughput_profile: IntGauge,

    pub validator_scoreboard_scores: IntGaugeVec,
    pub validator_final_scores: IntGaugeVec,
    pub validator_final_scores_epoch: IntGauge,
    pub validator_presence_round: IntGauge,
    pub validator_absent_rounds: IntGaugeVec,
    pub validator_rounds_without_committed_header: IntGaugeVec,
    pub validator_presence_credit: IntGaugeVec,
    pub invalid_misbehavior_reports_by_authority: IntGaugeVec,

    pub limits_metrics: Arc<LimitsMetrics>,

    /// bytecode verifier metrics for tracking timeouts
    pub bytecode_verifier_metrics: Arc<BytecodeVerifierMetrics>,

    /// Count of multisig signatures
    pub multisig_sig_count: IntCounter,

    // Tracks recent average txn queueing delay between when it is ready for execution
    // until it starts executing.
    pub execution_queueing_latency: LatencyObserver,

    // Tracks the rate at which transactions become ready for execution in the
    // scheduler. The need for the Mutex is that the tracker is updated in the
    // scheduler and read in the overload_monitor. There should be low mutex
    // contention because the update side is effectively single threaded and the
    // read rate in overload_monitor is low. If the update side becomes
    // multi-threaded, we can create one rate tracker per thread.
    pub txn_ready_rate_tracker: Arc<Mutex<RateTracker>>,

    // Tracks the rate of transactions starts execution in execution driver.
    // Similar reason for using a Mutex here as to `txn_ready_rate_tracker`.
    pub execution_rate_tracker: Arc<Mutex<RateTracker>>,
}

/// How long the historic bucket expiry waits, once a retention guard that kept
/// a bucket is dropped, before it tries again.
const HELD_BACK_EXPIRY_INTERVAL: Duration = Duration::from_secs(1);

/// How far behind the network a node's newest executed checkpoint may be for
/// the node to count as caught up; until then, closed buckets are not
/// compacted.
const CATCH_UP_LAG: Duration = Duration::from_secs(10 * 60);

/// How old a validator's newest executed checkpoint may be for the validator
/// to attest.
const ATTESTATION_MAX_EXECUTION_LAG: Duration = Duration::from_secs(30);

/// How often the background expiry checks again whether the node has caught
/// up, while that holds back the compaction of closed buckets.
const COMPACTION_RECHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

// Override default Prom buckets for positive numbers in 0-10M range
const POSITIVE_INT_BUCKETS: &[f64] = &[
    1., 2., 5., 7., 10., 20., 50., 70., 100., 200., 500., 700., 1000., 2000., 5000., 7000., 10000.,
    20000., 50000., 70000., 100000., 200000., 500000., 700000., 1000000., 2000000., 5000000.,
    7000000., 10000000.,
];

// `POSITIVE_INT_BUCKETS` up to `max_gas_price` (100 000), which also caps the
// suggested gas price.
const GAS_PRICE_BUCKETS: &[f64] = &[
    1., 2., 5., 7., 10., 20., 50., 70., 100., 200., 500., 700., 1000., 2000., 5000., 7000., 10000.,
    20000., 50000., 70000., 100000.,
];

const LATENCY_SEC_BUCKETS: &[f64] = &[
    0.0005, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1., 2., 3., 4., 5., 6., 7., 8., 9.,
    10., 20., 30., 60., 90.,
];

// Buckets for low latency samples. Starts from 10us.
const LOW_LATENCY_SEC_BUCKETS: &[f64] = &[
    0.00001, 0.00002, 0.00005, 0.0001, 0.0002, 0.0005, 0.001, 0.002, 0.005, 0.01, 0.02, 0.05, 0.1,
    0.2, 0.5, 1., 2., 5., 10., 20., 50., 100.,
];

// An expiry deletes the tombstones of the epochs it drops, which can take
// minutes.
const HISTORIC_BUCKET_EXPIRY_SEC_BUCKETS: &[f64] = &[
    0.01, 0.05, 0.1, 0.5, 1., 2., 5., 10., 30., 60., 120., 300., 600., 1200., 1800.,
];

const GAS_LATENCY_RATIO_BUCKETS: &[f64] = &[
    10.0, 50.0, 100.0, 200.0, 300.0, 400.0, 500.0, 600.0, 700.0, 800.0, 900.0, 1000.0, 2000.0,
    3000.0, 4000.0, 5000.0, 6000.0, 7000.0, 8000.0, 9000.0, 10000.0, 50000.0, 100000.0, 1000000.0,
];

impl AuthorityMetrics {
    pub fn new(registry: &prometheus_filtered::Registry) -> AuthorityMetrics {
        let execute_certificate_latency = register_histogram_vec_with_registry!(
            "authority_state_execute_certificate_latency",
            "Latency of executing certificates, including waiting for inputs",
            &["tx_type"],
            LATENCY_SEC_BUCKETS.to_vec(),
            registry;
            MetricLevel::Info,
        )
        .unwrap();

        let execute_certificate_latency_single_writer =
            execute_certificate_latency.with_label_values(&[TX_TYPE_SINGLE_WRITER_TX]);
        let execute_certificate_latency_shared_object =
            execute_certificate_latency.with_label_values(&[TX_TYPE_SHARED_OBJ_TX]);

        Self {
            tx_orders: register_int_counter_with_registry!(
                "total_transaction_orders",
                "Total number of transaction orders",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            total_certs: register_int_counter_with_registry!(
                "total_transaction_certificates",
                "Total number of transaction certificates handled",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            total_cert_attempts: register_int_counter_with_registry!(
                "total_handle_certificate_attempts",
                "Number of calls to handle_certificate",
                registry,
            )
                .unwrap(),
            // total_effects == total transactions finished
            total_effects: register_int_counter_with_registry!(
                "total_transaction_effects",
                "Total number of transaction effects produced",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),

            shared_obj_tx: register_int_counter_with_registry!(
                "num_shared_obj_tx",
                "Number of transactions involving shared objects",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),

            sponsored_tx: register_int_counter_with_registry!(
                "num_sponsored_tx",
                "Number of sponsored transactions",
                registry,
            )
                .unwrap(),

            tx_already_processed: register_int_counter_with_registry!(
                "num_tx_already_processed",
                "Number of transaction orders already processed previously",
                registry,
            )
                .unwrap(),
            num_input_objs: register_histogram_with_registry!(
                "num_input_objects",
                "Distribution of number of input TX objects per TX",
                POSITIVE_INT_BUCKETS.to_vec(),
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            num_shared_objects: register_histogram_with_registry!(
                "num_shared_objects",
                "Number of shared input objects per TX",
                POSITIVE_INT_BUCKETS.to_vec(),
                registry,
            )
                .unwrap(),
            batch_size: register_histogram_with_registry!(
                "batch_size",
                "Distribution of size of transaction batch",
                POSITIVE_INT_BUCKETS.to_vec(),
                registry,
            )
                .unwrap(),
            authority_state_handle_transaction_latency: register_histogram_with_registry!(
                "authority_state_handle_transaction_latency",
                "Latency of handling transactions",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
                .unwrap(),
            execute_certificate_latency_single_writer,
            execute_certificate_latency_shared_object,
            internal_execution_latency: register_histogram_with_registry!(
                "authority_state_internal_execution_latency",
                "Latency of actual certificate executions",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
                .unwrap(),
            signed_effects_equivocation_prevented: register_int_counter_vec_with_registry!(
                "authority_state_signed_effects_equivocation_prevented",
                "Number of times the validator refused to report effects that differ from previously signed effects for the same transaction, by RPC surface",
                &["surface"],
                registry,
            )
            .unwrap(),
            execution_load_input_objects_latency: register_histogram_with_registry!(
                "authority_state_execution_load_input_objects_latency",
                "Latency of loading input objects for execution",
                LOW_LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
                .unwrap(),
            prepare_certificate_latency: register_histogram_with_registry!(
                "authority_state_prepare_certificate_latency",
                "Latency of executing certificates, before committing the results",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
                .unwrap(),
            commit_certificate_latency: register_histogram_with_registry!(
                "authority_state_commit_certificate_latency",
                "Latency of committing certificate execution results",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
                .unwrap(),
            epoch_end_db_snapshot_handover_latency: register_histogram_with_registry!(
                "epoch_end_db_snapshot_handover_latency",
                "Time the epoch boundary waits for the consumer to take its database \
                 snapshot of the perpetual store",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            ).unwrap(),
            epoch_end_db_snapshots_skipped: register_int_counter_with_registry!(
                "epoch_end_db_snapshots_skipped",
                "Epoch boundaries whose database snapshot was not taken, because the \
                 consumer was busy or did not take it in time",
                registry,
            ).unwrap(),
            transaction_manager_num_enqueued_certificates: register_int_counter_vec_with_registry!(
                "transaction_manager_num_enqueued_certificates",
                "Current number of certificates enqueued to TransactionManager",
                &["result"],
                registry,
            )
                .unwrap(),
            transaction_manager_num_missing_objects: register_int_gauge_with_registry!(
                "transaction_manager_num_missing_objects",
                "Current number of missing objects in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_num_pending_certificates: register_int_gauge_with_registry!(
                "transaction_manager_num_pending_certificates",
                "Number of certificates pending in TransactionManager, with at least 1 missing input object",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            transaction_manager_num_executing_certificates: register_int_gauge_with_registry!(
                "transaction_manager_num_executing_certificates",
                "Number of executing certificates, including queued and actually running certificates",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            transaction_manager_num_ready: register_int_gauge_with_registry!(
                "transaction_manager_num_ready",
                "Number of ready transactions in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_object_cache_size: register_int_gauge_with_registry!(
                "transaction_manager_object_cache_size",
                "Current size of object-availability cache in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_object_cache_hits: register_int_counter_with_registry!(
                "transaction_manager_object_cache_hits",
                "Number of object-availability cache hits in TransactionManager",
                registry,
            )
                .unwrap(),
            historic_bucket_earliest_retained_epoch: register_int_gauge_vec_with_registry!(
                "historic_bucket_earliest_retained_epoch",
                "Earliest epoch whose history a store retains",
                &["store"],
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            historic_bucket_expiry_duration: register_histogram_vec_with_registry!(
                "historic_bucket_expiry_duration_seconds",
                "How long a store's expiries of historic buckets that dropped a bucket took",
                &["store"],
                HISTORIC_BUCKET_EXPIRY_SEC_BUCKETS.to_vec(),
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            authority_overload_status: register_int_gauge_with_registry!(
                "authority_overload_status",
                "Whether authority is current experiencing overload and enters load shedding mode.",
                registry;
                MetricLevel::Warn,)
                .unwrap(),
            local_post_consensus_load_shedding_percentage: register_int_gauge_with_registry!(
                "authority_load_shedding_percentage",
                "This authority's locally computed load shedding percentage. In the P-COOL flow this is the value broadcast to peers, not necessarily the rate enforced (see consensus_handler_load_shedding_percentage).",
                registry;
                MetricLevel::Info,)
                .unwrap(),
            consensus_queue_load_shedding_percentage: register_int_gauge_with_registry!(
                "consensus_queue_load_shedding_percentage",
                "Percentage of transactions shed due to consensus queue length. Separate admission-control signal, not an input to authority_load_shedding_percentage.",
                registry)
                .unwrap(),
            transaction_manager_object_cache_misses: register_int_counter_with_registry!(
                "transaction_manager_object_cache_misses",
                "Number of object-availability cache misses in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_object_cache_evictions: register_int_counter_with_registry!(
                "transaction_manager_object_cache_evictions",
                "Number of object-availability cache evictions in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_package_cache_size: register_int_gauge_with_registry!(
                "transaction_manager_package_cache_size",
                "Current size of package-availability cache in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_package_cache_hits: register_int_counter_with_registry!(
                "transaction_manager_package_cache_hits",
                "Number of package-availability cache hits in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_package_cache_misses: register_int_counter_with_registry!(
                "transaction_manager_package_cache_misses",
                "Number of package-availability cache misses in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_package_cache_evictions: register_int_counter_with_registry!(
                "transaction_manager_package_cache_evictions",
                "Number of package-availability cache evictions in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_executed_transaction_cache_size: register_int_gauge_with_registry!(
                "transaction_manager_executed_transaction_cache_size",
                "Current size of the executed-transaction cache in TransactionManager, which dependents wait on",
                registry,
            )
                .unwrap(),
            transaction_manager_executed_transaction_cache_hits: register_int_counter_with_registry!(
                "transaction_manager_executed_transaction_cache_hits",
                "Number of executed-transaction cache hits in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_executed_transaction_cache_misses: register_int_counter_with_registry!(
                "transaction_manager_executed_transaction_cache_misses",
                "Number of executed-transaction cache misses in TransactionManager",
                registry,
            )
                .unwrap(),
            transaction_manager_transaction_queue_age_s: register_histogram_with_registry!(
                "transaction_manager_transaction_queue_age_s",
                "Time spent in waiting for transaction in the queue",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            transaction_overload_sources: register_int_counter_vec_with_registry!(
                "transaction_overload_sources",
                "Number of times each source indicates transaction overload.",
                &["source"],
                registry)
                .unwrap(),
            attestations_in_progress: register_int_gauge_with_registry!(
                "attestations_in_progress",
                "Number of attestation dry runs running, each counted from the checks before it \
                    until it has ended and its transaction holds its soft locks",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            attestations_waiting: register_int_gauge_with_registry!(
                "attestations_waiting",
                "Number of submissions waiting for a free attestation dry run",
                registry,
            )
                .unwrap(),
            attestations_rejected_total: register_int_counter_with_registry!(
                "attestations_rejected_total",
                "Number of submissions rejected because every attestation dry run was taken \
                    and the queue was full or the wait for one too long",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            attestation_permit_wait: register_histogram_with_registry!(
                "attestation_permit_wait",
                "Time submissions waited for a free attestation dry run, near zero when one was \
                    free; rejected submissions are not recorded",
                LOW_LATENCY_SEC_BUCKETS.to_vec(),
                registry;
                MetricLevel::Info,
            )
                .unwrap(),
            attestation_dry_runs_total: register_int_counter_with_registry!(
                "attestation_dry_runs_total",
                "Number of attestation dry runs that took the soft locks of their transaction",
                registry,
            )
                .unwrap(),
            execution_driver_executed_transactions: register_int_counter_with_registry!(
                "execution_driver_executed_transactions",
                "Cumulative number of transaction executed by execution driver",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            execution_driver_dispatch_queue: register_int_gauge_with_registry!(
                "execution_driver_dispatch_queue",
                "Number of transaction pending in execution driver dispatch queue",
                registry,
            )
                .unwrap(),
            execution_queueing_delay_s: register_histogram_with_registry!(
                "execution_queueing_delay_s",
                "Queueing delay between a transaction is ready for execution until it starts executing.",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry
            )
                .unwrap(),
            prepare_cert_gas_latency_ratio: register_histogram_with_registry!(
                "prepare_cert_gas_latency_ratio",
                "The ratio of computation gas divided by VM execution latency.",
                GAS_LATENCY_RATIO_BUCKETS.to_vec(),
                registry
            )
                .unwrap(),
            execution_gas_latency_ratio: register_histogram_with_registry!(
                "execution_gas_latency_ratio",
                "The ratio of computation gas divided by certificate execution latency, include committing certificate.",
                GAS_LATENCY_RATIO_BUCKETS.to_vec(),
                registry
            )
                .unwrap(),
            superseded_capture_misses: register_int_counter_with_registry!(
                "superseded_capture_misses",
                "Count of modified object versions whose pre-image could not be captured for relocation into the historic store",
                registry;
                MetricLevel::Warn,
            )
                .unwrap(),
            skipped_consensus_txns: register_int_counter_with_registry!(
                "skipped_consensus_txns",
                "Total number of consensus transactions skipped",
                registry,
            )
                .unwrap(),
            skipped_consensus_txns_cache_hit: register_int_counter_with_registry!(
                "skipped_consensus_txns_cache_hit",
                "Total number of consensus transactions skipped because of local cache hit",
                registry,
            )
                .unwrap(),
            checkpoint_inclusion_index_wait_timeouts: register_int_counter_with_registry!(
                "checkpoint_inclusion_index_wait_timeouts",
                "Total number of checkpoint-inclusion waits that returned before the RPC indexes had caught up",
                registry,
            )
                .unwrap(),
            consensus_handler_processed: register_int_counter_vec_with_registry!(
                "consensus_handler_processed",
                "Number of transactions processed by consensus handler",
                &["class"],
                registry
            ).unwrap(),
            consensus_handler_transaction_sizes: register_histogram_vec_with_registry!(
                "consensus_handler_transaction_sizes",
                "Sizes of each type of transactions processed by consensus handler",
                &["class"],
                POSITIVE_INT_BUCKETS.to_vec(),
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_num_low_scoring_authorities: register_int_gauge_with_registry!(
                "consensus_handler_num_low_scoring_authorities",
                "Number of low scoring authorities based on reputation scores from consensus",
                registry
            ).unwrap(),
            consensus_handler_scores: register_int_gauge_vec_with_registry!(
                "consensus_handler_scores",
                "scores from consensus for each authority",
                &["authority"],
                registry,
            ).unwrap(),
            validator_scoreboard_scores: register_int_gauge_vec_with_registry!(
                "validator_scoreboard_scores",
                "Per-authority validator scores published by the local Scoreboard after each consensus commit. Range [0, MAX_SCORE].",
                &["authority"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            validator_final_scores: register_int_gauge_vec_with_registry!(
                "validator_final_scores",
                "Final validator scores of the epoch in `validator_final_scores_epoch`, kept across the epoch change while the process runs.",
                &["authority"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            validator_final_scores_epoch: {
                let gauge = register_int_gauge_with_registry!(
                    "validator_final_scores_epoch",
                    "Epoch of the scores in `validator_final_scores`, or -1 before the first.",
                    registry;
                    MetricLevel::Warn,
                ).unwrap();
                gauge.set(-1);
                gauge
            },
            validator_presence_round: register_int_gauge_with_registry!(
                "validator_presence_round",
                "Leader round used to calculate the scorer 3 presence metrics, or 0 before the first calculation in the epoch.",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            validator_absent_rounds: register_int_gauge_vec_with_registry!(
                "validator_absent_rounds",
                "Scorer version 3: rounds of the current epoch counted as absences of each authority, as if the epoch ended at the last commit. Divide by `validator_presence_round` for the share.",
                &["authority"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            validator_rounds_without_committed_header: register_int_gauge_vec_with_registry!(
                "validator_rounds_without_committed_header",
                "Scorer version 3: rounds of the current epoch up to the last commit's leader round without a committed header of each authority. Divide by `validator_presence_round` for the share.",
                &["authority"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            validator_presence_credit: register_int_gauge_vec_with_registry!(
                "validator_presence_credit",
                "Scorer version 3: presence credit of each authority, as if the epoch ended at the last commit. Range [0, 65536]; the final score is the credit at the EndOfPublish quorum commit times the fault score, divided by 65536.",
                &["authority"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            invalid_misbehavior_reports_by_authority: register_int_gauge_vec_with_registry!(
                "invalid_misbehavior_reports_by_authority",
                "Cumulative count of invalid misbehavior reports received from each reporting authority in the current epoch. Bumped when a `MisbehaviorReport` consensus transaction fails sender/authority match or payload validation. Snapshot republished after each consensus commit.",
                &["authority"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_deferred_transactions: register_int_counter_with_registry!(
                "consensus_handler_deferred_transactions",
                "Number of transactions deferred by consensus handler",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_congested_transactions: register_int_counter_vec_with_registry!(
                "consensus_handler_congested_transactions",
                "Number of transactions deferred or cancelled at sequencing for congestion, by reason: shared_object_congestion, execution_worker_congestion or transaction_dependency",
                &["reason"],
                registry;
                MetricLevel::Warn,
            )
            // A series that is created by its first event is absent until
            // then, and `rate()` does not count that event.
            .inspect(|counter| {
                for reason in [
                    "shared_object_congestion",
                    "execution_worker_congestion",
                    "transaction_dependency",
                ] {
                    counter.with_label_values(&[reason]);
                }
            })
            .unwrap(),
            consensus_handler_dependency_deferred_transactions: register_int_counter_with_registry!(
                "consensus_handler_dependency_deferred_transactions",
                "Number of times the consensus handler deferred a transaction for the transaction it depends on",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_cancelled_transactions: register_int_counter_vec_with_registry!(
                "consensus_handler_cancelled_transactions",
                "Number of transactions cancelled at sequencing, by reason: shared_object_congestion, execution_worker_congestion, transaction_dependency or randomness_unavailable",
                &["reason"],
                registry;
                MetricLevel::Warn,
            )
            .inspect(|counter| {
                for reason in [
                    "shared_object_congestion",
                    "execution_worker_congestion",
                    "transaction_dependency",
                    "randomness_unavailable",
                ] {
                    counter.with_label_values(&[reason]);
                }
            })
            .unwrap(),
            consensus_handler_commit_deferred_transactions: register_int_gauge_with_registry!(
                "consensus_handler_commit_deferred_transactions",
                "Number of transactions the most recent consensus commit deferred to a later commit",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_suggested_gas_price_increase: register_histogram_vec_with_registry!(
                "consensus_handler_suggested_gas_price_increase",
                "For each transaction cancelled at sequencing for congestion, its suggested gas price minus its own gas price (0 when the suggestion is not higher), by reason: shared_object_congestion, execution_worker_congestion or transaction_dependency",
                &["reason"],
                GAS_PRICE_BUCKETS.to_vec(),
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_execution_worker_debt: register_int_gauge_with_registry!(
                "consensus_handler_execution_worker_debt",
                "Execution-worker debt carried out of the most recent consensus commit: over all workers, the estimated execution duration scheduled past the per-commit limit. 0 when execution-worker congestion control is off",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_validation_dropped_transactions: register_int_counter_with_registry!(
                "consensus_handler_validation_dropped_transactions",
                "Number of user transactions dropped by post-consensus validation",
                registry,
            ).unwrap(),
            consensus_handler_validation_reader_verdicts: register_int_counter_vec_with_registry!(
                "consensus_handler_validation_reader_verdicts",
                "Verdicts of the commit-indexed reader in post-consensus validation, by verdict and deciding reason",
                &["verdict", "reason"],
                registry,
            ).unwrap(),
            consensus_handler_validation_input_reads: register_int_counter_vec_with_registry!(
                "consensus_handler_validation_input_reads",
                "Transactions whose inputs post-consensus validation read, by when: ahead of the validation loop, inline in it, or unused",
                &["when"],
                registry,
            ).unwrap(),
            consensus_handler_commit_execution_lag: register_int_gauge_with_registry!(
                "consensus_handler_commit_execution_lag",
                "The consensus commit being validated minus the highest fully executed commit",
                registry,
            ).unwrap(),
            consensus_handler_validation_attested_transactions: register_int_counter_vec_with_registry!(
                "consensus_handler_validation_attested_transactions",
                "Number of attested transactions that passed post-consensus validation, by attestation kind; a deferred transaction counts again when reloaded",
                &["attestation"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_validation_attestor_cut_off_transactions: register_int_counter_with_registry!(
                "consensus_handler_validation_attestor_cut_off_transactions",
                "Number of attested transactions dropped by post-consensus validation because their attestor is cut off for the rest of the epoch",
                registry,
            ).unwrap(),
            cancelled_attested_transactions: register_int_counter_vec_with_registry!(
                "cancelled_attested_transactions",
                "Number of attested transactions cancelled at sequencing, by attestor's hostname, \
                 by whether the gas owner was charged, and by reason, taken from the error in the \
                 effects: shared_object_congestion, execution_worker_congestion, \
                 transaction_dependency or randomness_unavailable. Without the protocol feature \
                 flag report_pending_transaction_dependency_error, the effects report a \
                 cancellation for a pending transaction dependency as congestion. A transaction \
                 this validator executes from a checkpoint is not counted.",
                &["authority", "charged", "reason"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            attestation_verdicts_total: register_int_counter_vec_with_registry!(
                "attestation_verdicts_total",
                "Number of verdicts on the attestations of executed transactions, by attestor's hostname and by verdict. A valid verdict is not counted for a transaction executed from a checkpoint.",
                &["authority", "verdict"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            attestation_refuted_units: register_int_counter_vec_with_registry!(
                "attestation_refuted_units",
                "Sum of the units of the refuted verdicts that attestation_verdicts_total counts, by attestor's hostname",
                &["authority"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_load_shedding_dropped_transactions: register_int_counter_with_registry!(
                "consensus_handler_load_shedding_dropped_transactions",
                "Number of user transactions dropped by post-consensus load shedding, based on the quorum load shedding percentage",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_load_shedding_percentage: register_int_gauge_with_registry!(
                "consensus_handler_load_shedding_percentage",
                "Stake-weighted quorum (2f+1) load shedding percentage enforced on user transactions in the most recent consensus commit. 0 when the P-COOL flow is disabled.",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_handler_max_object_costs: register_int_gauge_vec_with_registry!(
                "consensus_handler_max_congestion_control_object_costs",
                "Max object costs for congestion control in the current consensus commit. When execution-worker congestion control is active, the end time of the last occupied execution-worker slot is included",
                &["commit_type"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_committed_subdags: register_int_counter_vec_with_registry!(
                "consensus_committed_subdags",
                "Number of committed subdags, sliced by leader",
                &["authority"],
                registry,
            ).unwrap(),
            consensus_committed_messages: register_int_gauge_vec_with_registry!(
                "consensus_committed_messages",
                "Total number of committed consensus messages, sliced by author",
                &["authority"],
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            consensus_committed_user_transactions: register_int_gauge_vec_with_registry!(
                "consensus_committed_user_transactions",
                "Number of committed user transactions, sliced by submitter",
                &["authority"],
                registry,
            ).unwrap(),
            consensus_handler_leader_round: register_int_gauge_with_registry!(
                "consensus_handler_leader_round",
                "The leader round of the current consensus output being processed in the consensus handler",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            limits_metrics: Arc::new(LimitsMetrics::new(registry)),
            bytecode_verifier_metrics: Arc::new(BytecodeVerifierMetrics::new(registry)),
            multisig_sig_count: register_int_counter_with_registry!(
                "multisig_sig_count",
                "Count of multisig signatures",
                registry,
            )
                .unwrap(),
            consensus_calculated_throughput: register_int_gauge_with_registry!(
                "consensus_calculated_throughput",
                "The calculated throughput from consensus output. Result is calculated based on unique transactions.",
                registry,
            ).unwrap(),
            consensus_calculated_throughput_profile: register_int_gauge_with_registry!(
                "consensus_calculated_throughput_profile",
                "The current active calculated throughput profile",
                registry
            ).unwrap(),
            execution_queueing_latency: LatencyObserver::new(),
            txn_ready_rate_tracker: Arc::new(Mutex::new(RateTracker::new(Duration::from_secs(10)))),
            execution_rate_tracker: Arc::new(Mutex::new(RateTracker::new(Duration::from_secs(10)))),
        }
    }

    /// Reset the current-epoch metrics that contain `hostname` as one of the
    /// labels. This is needed to avoid retaining metrics for long-gone
    /// committee members and only exposing metrics for the committee in the
    /// current epoch.
    pub fn reset_on_reconfigure(&self) {
        self.consensus_committed_messages.reset();
        self.consensus_handler_scores.reset();
        self.validator_scoreboard_scores.reset();
        self.validator_absent_rounds.reset();
        self.validator_rounds_without_committed_header.reset();
        self.validator_presence_credit.reset();
        self.validator_presence_round.set(0);
        self.invalid_misbehavior_reports_by_authority.reset();
        self.consensus_committed_user_transactions.reset();
        self.cancelled_attested_transactions.reset();
        self.attestation_verdicts_total.reset();
        self.attestation_refuted_units.reset();
    }
}

/// Returns the value of the `reason` label under which
/// [`AuthorityMetrics::cancelled_attested_transactions`] counts an attested
/// transaction whose effects report `status`. Returns `None` when `status`
/// reports no cancellation at sequencing: a success, any other error, or
/// [`ExecutionErrorKind::CertificateDenied`], which comes from this node's own
/// deny list.
///
/// The values are those of
/// [`AuthorityMetrics::consensus_handler_cancelled_transactions`], taken from
/// the error in `status`. For a transaction cancelled for a pending transaction
/// dependency, that error reports congestion unless the protocol feature flag
/// `report_pending_transaction_dependency_error` is on, so the value is
/// `shared_object_congestion` or `execution_worker_congestion`, while the
/// consensus handler counts the transaction as `transaction_dependency`.
fn cancellation_metric_label(status: &ExecutionStatus) -> Option<&'static str> {
    let ExecutionStatus::Failure { error, .. } = status else {
        return None;
    };

    match error {
        ExecutionErrorKind::ExecutionCanceledDueToSharedObjectCongestion { .. }
        | ExecutionErrorKind::ExecutionCanceledDueToSharedObjectCongestionV2 { .. } => {
            Some("shared_object_congestion")
        }
        ExecutionErrorKind::ExecutionCanceledDueToExecutionWorkerCongestion { .. } => {
            Some("execution_worker_congestion")
        }
        ExecutionErrorKind::ExecutionCanceledDueToPendingTransactionDependency => {
            Some("transaction_dependency")
        }
        ExecutionErrorKind::ExecutionCanceledDueToRandomnessUnavailable => {
            Some("randomness_unavailable")
        }
        ExecutionErrorKind::CertificateDenied => None,
        // `ExecutionErrorKind` is non-exhaustive, and `is_cancellation` lists no
        // other kind.
        _ => None,
    }
}

/// a Trait object for `Signer` that is:
/// - Pin, i.e. confined to one place in memory (we don't want to copy private keys).
/// - Sync, i.e. can be safely shared between threads.
///
/// Typically instantiated with Box::pin(keypair) where keypair is a `KeyPair`
pub type StableSyncAuthoritySigner = Pin<Arc<dyn Signer<AuthoritySignature> + Send + Sync>>;

/// The checked transaction inputs and, per Move authenticator, its checked inputs.
type CheckedValidationInputs = (CheckedInputObjects, Vec<CheckedInputObjects>);

/// Execution env contains the "environment" for the transaction to be executed
/// in, that is, all the information necessary for execution that is not
/// specified by the transaction itself.
#[derive(Debug, Clone, Default)]
pub struct ExecutionEnv {
    /// The assigned version of each shared object for the transaction.
    pub assigned_versions: AssignedVersions,
    /// The expected digest of the effects of the transaction, if executing from
    /// checkpoint or other sources where the effects are known in advance.
    pub expected_effects_digest: Option<TransactionEffectsDigest>,
    /// Where the verdict on the transaction's attestation comes from.
    pub attestation: AttestationSource,
}

impl ExecutionEnv {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn with_expected_effects_digest(
        mut self,
        expected_effects_digest: TransactionEffectsDigest,
    ) -> Self {
        self.expected_effects_digest = Some(expected_effects_digest);
        self
    }

    pub fn with_assigned_versions(mut self, assigned_versions: AssignedVersions) -> Self {
        if !assigned_versions.is_empty() {
            self.assigned_versions = assigned_versions;
        }
        self
    }

    pub fn with_attestation(mut self, attestation: AttestationSource) -> Self {
        self.attestation = attestation;
        self
    }
}

/// `execute_transaction()`'s result. The fourth element holds every object read
/// during execution, where the pre-image of a mutated object that is not a
/// declared input, such as a dynamic field, is found; the last is the record of
/// an attested transaction's verdict.
type TransactionExecutionResult = (
    InnerTemporaryStore,
    TransactionEffects,
    Option<ExecutionError>,
    ObjectSet,
    Option<AttestationRecord>,
);

/// Reads latest versions from the live object set, and exact versions from it
/// or, after a miss there, from the historic buckets.
struct ObjectStoreWithHistoricFallback<'a>(&'a AuthorityState);

impl ObjectStore for ObjectStoreWithHistoricFallback<'_> {
    fn try_get_object(
        &self,
        object_id: &ObjectId,
    ) -> iota_types::storage::error::Result<Option<Object>> {
        self.0.get_object_store().try_get_object(object_id)
    }

    fn try_get_object_by_key(
        &self,
        object_id: &ObjectId,
        version: Version,
    ) -> iota_types::storage::error::Result<Option<Object>> {
        self.0
            .get_object_with_historic_fallback(&ObjectKey(*object_id, version))
            .map_err(iota_types::storage::error::Error::custom)
    }

    fn try_multi_get_objects_by_key(
        &self,
        object_keys: &[ObjectKey],
    ) -> iota_types::storage::error::Result<Vec<Option<Object>>> {
        let mut objects = self
            .0
            .get_object_store()
            .try_multi_get_objects_by_key(object_keys)?;
        self.0
            .historic_objects
            .fill_missing(object_keys, &mut objects, None)
            .map_err(iota_types::storage::error::Error::custom)?;
        Ok(objects)
    }
}

pub struct AuthorityState {
    /// The `Arc` this state lives in, for [`Self::shared`].
    this: Weak<AuthorityState>,
    // Fixed size, static, identity of the authority
    /// The name of this authority.
    pub name: AuthorityName,
    /// The signature key of the authority.
    pub secret: StableSyncAuthoritySigner,

    /// The database
    input_loader: TransactionInputLoader,
    execution_cache_trait_pointers: ExecutionCacheTraitPointers,

    epoch_store: ArcSwap<AuthorityPerEpochStore>,

    /// This lock denotes current 'execution epoch'.
    /// Execution acquires read lock, checks transaction epoch and holds it
    /// until all writes are complete. Reconfiguration acquires write lock,
    /// changes the epoch and revert all transactions from previous epoch
    /// that are executed but did not make into checkpoint.
    execution_lock: RwLock<EpochId>,

    /// The RPC index store, absent when this node maintains no index group.
    pub rpc_indexes_store: Option<Arc<RpcIndexesStore>>,

    /// Superseded object versions, bucketed by epoch.
    historic_objects: Arc<HistoricObjects>,

    /// Executed transactions keyed by checkpoint, bucketed by epoch.
    historic_ledger: Arc<HistoricLedger>,

    pub checkpoint_store: Arc<CheckpointStore>,

    committee_store: Arc<CommitteeStore>,

    /// Schedules transaction execution.
    execution_scheduler: Arc<ExecutionSchedulerWrapper>,

    /// Shuts down the execution task. Used only in testing.
    #[cfg_attr(not(test), expect(unused))]
    tx_execution_shutdown: Mutex<Option<oneshot::Sender<()>>>,

    pub metrics: Arc<AuthorityMetrics>,
    authority_per_epoch_pruner: AuthorityPerEpochStorePruner,
    /// The checkpoints execution responses still read superseded object
    /// versions from; bucket expiry keeps their epochs.
    object_retention: Arc<ObjectRetention>,

    /// Announces each epoch entered to the task that expires the historic
    /// buckets.
    historic_bucket_expiry: watch::Sender<EpochId>,
    /// Set by [`Self::stop_historic_bucket_work`].
    historic_bucket_work_stopped: Arc<AtomicBool>,

    pub config: NodeConfig,

    /// Current overload status in this authority. Updated periodically.
    pub overload_info: AuthorityOverloadInfo,

    /// Limits the attestation dry runs of submitted transactions.
    attestation_semaphore: AttestationSemaphore,

    pub validator_tx_finalizer: Option<Arc<ValidatorTxFinalizer<NetworkAuthorityClient>>>,

    /// The chain identifier is derived from the digest of the genesis
    /// checkpoint.
    chain_identifier: ChainIdentifier,

    pub(crate) congestion_tracker: Arc<CongestionTracker>,

    /// Traffic controller for IOTA core servers (json-rpc, validator service)
    pub traffic_controller: Option<Arc<TrafficController>>,
    /// Set when a consumer wants a database snapshot of the perpetual store at
    /// each epoch boundary. See [`Self::hand_over_epoch_end_db_snapshot`].
    epoch_end_db_snapshots: Option<EpochEndDbSnapshotHandle>,
}

/// Outputs of the shared transaction validation pipeline used by both
/// `handle_transaction_validation_checks` and `attest_transaction`.
struct ValidationOutputs<'a> {
    per_authenticator_inputs: Vec<(InputObjects, ObjectReadResult)>,
    move_authenticators: Vec<&'a MoveAuthenticator>,
    gas_status: IotaGasStatus,
    tx_checked_input_objects: CheckedInputObjects,
    per_authenticator_checked_inputs: Vec<(CheckedInputObjects, AuthenticatorFunctionRef)>,
}

/// The authority state encapsulates all state, drives execution, and ensures
/// safety.
///
/// Note the authority operations can be accessed through a read ref (&) and do
/// not require &mut. Internally a database is synchronized through a mutex
/// lock.
///
/// Repeating valid commands should produce no changes and return no error.
impl AuthorityState {
    pub fn is_committee_validator(&self, epoch_store: &AuthorityPerEpochStore) -> bool {
        epoch_store.committee().authority_exists(&self.name)
    }

    pub fn is_active_validator(&self, epoch_store: &AuthorityPerEpochStore) -> bool {
        epoch_store
            .active_validators()
            .iter()
            .any(|a| AuthorityName::from(a) == self.name)
    }

    pub fn is_fullnode(&self, epoch_store: &AuthorityPerEpochStore) -> bool {
        !self.is_committee_validator(epoch_store)
    }

    pub fn committee_store(&self) -> &Arc<CommitteeStore> {
        &self.committee_store
    }

    pub fn clone_committee_store(&self) -> Arc<CommitteeStore> {
        self.committee_store.clone()
    }

    pub fn overload_config(&self) -> &AuthorityOverloadConfig {
        &self.config.authority_overload_config
    }

    pub fn get_epoch_state_commitments(
        &self,
        epoch: EpochId,
    ) -> IotaResult<Option<Vec<CheckpointCommitment>>> {
        self.checkpoint_store.get_epoch_state_commitments(epoch)
    }

    /// Runs deny list, input object validation, gas checks, coin deny list, and
    /// MoveAuthenticator checks. Returns the owned object refs for optional
    /// version validation. Does NOT acquire locks or sign the transaction.
    ///
    /// [`Self::handle_transaction_validation_checks_at_commit`] repeats the
    /// checks after loading the inputs for post-consensus validation at a
    /// commit, so a check added here belongs there too.
    ///
    /// `deny_config` is the deny rule source to enforce, chosen per caller:
    /// the local config alone, or with `enable_pcool_flow` the local config
    /// combined with the governance rules.
    ///
    /// These are the checks of validator-local admission: the coin deny list
    /// is read at its latest value, so a denial or global pause applies at
    /// once, and published packages are verified with this validator's own
    /// `VerifierSigningConfig`. Post-consensus validation does not call this
    /// function: [`Self::handle_transaction_validation_checks_at_commit`]
    /// reads the deny list as of the commit's horizon, where a change made
    /// this epoch counts from the horizon distance after the commit that made
    /// it, and verifies packages with the protocol config's limits, so every
    /// validator reaches the same verdict.
    #[instrument(level = "trace", skip_all, fields(tx_digest = ?transaction.digest()))]
    pub(crate) async fn handle_transaction_validation_checks(
        &self,
        transaction: &VerifiedTransaction,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        deny_config: &dyn DenyRuleConfig,
    ) -> IotaResult<Vec<ObjectReference>> {
        let protocol_config = epoch_store.protocol_config();
        let tx = transaction.data().transaction();

        let ValidationOutputs {
            move_authenticators,
            gas_status,
            tx_checked_input_objects,
            per_authenticator_checked_inputs,
            per_authenticator_inputs: _,
        } = self.run_validation_checks(transaction, epoch_store, deny_config, false)?;

        let (_, signer, gas_data) = tx.execution_parts();

        let (sender_authenticator_function_ref, sponsor_authenticator_function_ref) =
            extract_auth_fun_refs(signer, gas_data.owner, |address| {
                move_authenticators
                    .iter()
                    .zip(per_authenticator_checked_inputs.iter())
                    .find(|(move_authenticator, _)| move_authenticator.address() == address)
                    .map(|(_, (_, auth_fun_ref))| auth_fun_ref.clone())
            });

        // Filter the authenticators and their checked inputs down to those that must
        // be executed pre-consensus. This is done *after* the deny-list check so
        // that all MoveAuthenticator input objects are covered by that check regardless
        // of deferral.
        let pre_consensus_move_authenticators =
            pre_consensus_move_authenticators(transaction, protocol_config);
        // Asserted before the zip below pairs them positionally; the two lists
        // come from independent computations.
        debug_assert_eq!(
            move_authenticators.len(),
            per_authenticator_checked_inputs.len(),
            "Move authenticators amount must match the number of checked authenticator inputs"
        );
        let (move_authenticators, per_authenticator_checked_inputs): (Vec<_>, Vec<_>) =
            move_authenticators
                .into_iter()
                .zip(per_authenticator_checked_inputs)
                .filter(|(a, _)| pre_consensus_move_authenticators.contains(a))
                .unzip();
        // If there are `MoveAuthenticator` signatures, execute them and check if they
        // all succeed.
        if !move_authenticators.is_empty() {
            let authenticators = move_authenticators
                .into_iter()
                .zip(per_authenticator_checked_inputs)
                .map(
                    |(
                        move_authenticator,
                        (authenticator_checked_input_objects, authenticator_function_ref),
                    )| {
                        (
                            move_authenticator.to_owned(),
                            authenticator_function_ref,
                            authenticator_checked_input_objects,
                        )
                    },
                )
                .collect();
            self.authenticate_before_consensus(
                epoch_store,
                transaction,
                gas_status,
                authenticators,
                (
                    sender_authenticator_function_ref,
                    sponsor_authenticator_function_ref,
                ),
            )?;
        }

        Ok(tx_checked_input_objects.inner().filter_owned_objects())
    }

    /// Runs the checks of [`Self::handle_transaction_validation_checks`]
    /// without running the Move authenticators, for a transaction that is
    /// rejected whatever they answer.
    #[instrument(level = "trace", skip_all, fields(tx_digest = ?transaction.digest()))]
    pub(crate) fn handle_transaction_validation_checks_without_authentication(
        &self,
        transaction: &VerifiedTransaction,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        deny_config: &dyn DenyRuleConfig,
    ) -> IotaResult<()> {
        self.run_validation_checks(transaction, epoch_store, deny_config, false)?;

        Ok(())
    }

    /// Runs `authenticators` on their own, metered by `gas_status`, and fails
    /// as admission does when one rejects the transaction or runs out of gas,
    /// with the error of [`Self::authentication_failure`].
    /// `function_refs` are the sender's and the gas owner's authenticator
    /// functions, resolved over every authenticator of the transaction.
    fn authenticate_before_consensus(
        &self,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        transaction: &VerifiedTransaction,
        gas_status: IotaGasStatus,
        authenticators: Vec<(
            MoveAuthenticator,
            AuthenticatorFunctionRef,
            CheckedInputObjects,
        )>,
        function_refs: (
            Option<AuthenticatorFunctionRef>,
            Option<AuthenticatorFunctionRef>,
        ),
    ) -> IotaResult<()> {
        let tx = transaction.data().transaction();
        let (kind, signer, gas_data) = tx.execution_parts();
        let input_objects: Vec<_> = authenticators
            .iter()
            .map(|(_, _, input_objects)| input_objects)
            .collect();
        let aggregated_authenticator_input_objects =
            iota_transaction_checks::aggregate_authenticator_input_objects(&input_objects)?;
        let (sender_auth_digest, sponsor_auth_digest) =
            transaction.data().compute_auth_digests()?;
        let (sender_authenticator_function_ref, sponsor_authenticator_function_ref) = function_refs;
        let auth_context_data = AuthContextData {
            transaction_data_bytes: bcs::to_bytes(tx)
                .expect("Transaction serialization cannot fail"),
            sender_auth_digest,
            sponsor_auth_digest,
            sender_authenticator_function_ref,
            sponsor_authenticator_function_ref,
        };

        let (_gas_status, result) = epoch_store.executor().authenticate_transaction(
            self.get_backing_store().as_ref(),
            epoch_store.protocol_config(),
            self.metrics.limits_metrics.clone(),
            epoch_store.get_chain_identifier(),
            &epoch_store.epoch_start_config().epoch_data().epoch_id(),
            epoch_store
                .epoch_start_config()
                .epoch_data()
                .epoch_start_timestamp(),
            gas_data,
            gas_status,
            authenticators,
            aggregated_authenticator_input_objects,
            kind,
            signer,
            transaction.digest().to_owned(),
            auth_context_data,
            &mut None,
        );
        result.map_err(|error| {
            self.authentication_failure(
                tx,
                epoch_store.epoch(),
                move_authentication_failure(&error),
            )
        })
    }

    /// The `Arc` this state lives in.
    ///
    /// # Panics
    ///
    /// Never while the caller holds the reference: a state is only ever
    /// built inside its `Arc`.
    pub(crate) fn shared(&self) -> Arc<AuthorityState> {
        self.this
            .upgrade()
            .expect("a borrowed authority state is alive")
    }

    /// Like [`Self::handle_transaction_validation_checks`], but for
    /// post-consensus validation at the commit `reader` was built for: the
    /// inputs and receiving objects are read as of that commit through the
    /// commit-indexed reader. Returns `Drop` or `Missing` when one of them is
    /// dropped or not visible yet. Any other failed check returns the same
    /// `Err` as at admission, except that the coin deny list is read as of the
    /// reader's horizon, with changes counting from there rather than from the
    /// next epoch. The Move authenticator's account is not resolved and the
    /// authenticators are not run here: both happen at execution. Instead,
    /// each account must have had its authenticator function field at the
    /// horizon, or the transaction is reported missing. The package that
    /// field names, and its dependencies, read as of the horizon, are checked
    /// against the deny rules of the commit, and a denial is returned as
    /// [`ValidationAtCommit::AuthenticatorPackageDenied`], since it holds for
    /// every copy of the transaction. So an account whose function is changed
    /// to a denied package above the horizon is not caught here.
    ///
    /// An attested transaction (`attested`) runs the input checks execution
    /// runs, so a kept one cannot fail them at execution. It also runs the
    /// checks on receiving objects and, with
    /// `meter_packages_of_attested_transactions`, the publish verifier.
    #[instrument(level = "trace", skip_all, fields(tx_digest = ?transaction.digest()))]
    pub(crate) fn handle_transaction_validation_checks_at_commit(
        &self,
        reader: &CommitIndexedReader,
        transaction: &VerifiedTransaction,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        deny_config: &dyn DenyRuleConfig,
        verifier_limits_source: VerifierLimitsSource<'_>,
        attested: bool,
    ) -> IotaResult<ValidationAtCommit> {
        let protocol_config = epoch_store.protocol_config();
        let reference_gas_price = epoch_store.reference_gas_price();

        let tx = transaction.data().transaction();

        // A claim of an address already claimed at the horizon, or a plain
        // signature for one. A claim kept above the horizon holds the
        // address's lock, which the caller checks before this.
        if matches!(tx.kind(), TransactionKind::ClaimAccount(_))
            && reader.read_claimed_address(tx.sender())? == ClaimedAddressAtHorizon::Claimed
        {
            return Err(UserInputError::AccountAlreadyExplicit {
                address: tx.sender(),
            }
            .into());
        }
        if protocol_config.reject_plain_signatures_for_explicit_accounts() {
            for address in plain_signed_addresses(transaction.data()) {
                if reader.read_claimed_address(address)? == ClaimedAddressAtHorizon::Claimed {
                    return Err(UserInputError::PlainSignatureForExplicitAccount { address }.into());
                }
            }
        }

        let (tx_input_objects, tx_receiving_objects, per_authenticator_inputs) = match self
            .read_objects_for_validation_at_commit(reader, transaction, protocol_config)?
        {
            ValidationInputsAtCommit::Loaded {
                tx_input_objects,
                tx_receiving_objects,
                per_authenticator_inputs,
            } => (
                tx_input_objects,
                tx_receiving_objects,
                per_authenticator_inputs,
            ),
            ValidationInputsAtCommit::Drop(kind, reason) => {
                return Ok(ValidationAtCommit::Drop(kind, reason));
            }
            ValidationInputsAtCommit::Missing(kind, reason) => {
                return Ok(ValidationAtCommit::Missing(kind, reason));
            }
        };

        // The deny rules load packages through the reader. They run after the
        // inputs are loaded, so a call into a package not visible at this
        // commit has already answered missing instead of failing here as not
        // found.
        iota_transaction_checks::deny::check_transaction_for_validation(
            tx,
            transaction.signatures(),
            &transaction
                .input_objects(protocol_config.move_authenticator_type_arg_packages_as_inputs())?,
            &tx.receiving_objects(),
            deny_config,
            reader,
        )?;

        let move_authenticators = transaction.move_authenticators();

        // The account is not resolved and the authenticators are not run
        // here. Both read a shared object's contents, and a shared input names
        // no version, so this would read whatever version this validator
        // holds, which differs between validators. Execution reads every
        // shared input at the version consensus assigned, so both happen
        // there, and a failure there produces failure effects. What is left
        // here asks only what the rows can answer: whether each authenticator
        // input exists and is what the transaction declares, and whether each
        // account had its authenticator function field at the horizon. That
        // field also names the package checked against the deny rules below,
        // and an account without it is reported missing last.
        let (tx_checked_input_objects, per_authenticator_checked_inputs) = if attested {
            self.check_attested_transaction_inputs_at_commit(
                protocol_config,
                reference_gas_price,
                tx,
                tx_input_objects,
                &tx_receiving_objects,
                &move_authenticators,
                per_authenticator_inputs,
                verifier_limits_source,
            )?
        } else {
            self.check_transaction_inputs_at_commit(
                protocol_config,
                reference_gas_price,
                tx,
                tx_input_objects,
                &tx_receiving_objects,
                &move_authenticators,
                per_authenticator_inputs,
                verifier_limits_source,
            )?
        };

        let per_authenticator_checked_input_objects =
            per_authenticator_checked_inputs.iter().collect::<Vec<_>>();

        debug_assert!(
            per_authenticator_checked_input_objects
                .iter()
                .all(|objects| objects.inner().filter_owned_objects().is_empty()),
            "Move authenticator input objects must not contain owned objects"
        );

        // Each account's authenticator function field as of the horizon, read
        // once: the deny check below reads the package it names, and an
        // account without it is reported missing last.
        let accounts = move_authenticators
            .iter()
            .map(|move_authenticator| {
                let account_kind = move_authenticator
                    .object_to_authenticate()
                    .input_object_kind()
                    .expect("the object to authenticate is validated before consensus");
                Ok((account_kind, reader.read_account(account_kind.object_id())?))
            })
            .collect::<IotaResult<Vec<_>>>()?;

        // The package holding each authenticate function, as at admission,
        // but named by the account's field as of the horizon, the same on
        // every validator.
        if protocol_config.deny_authenticator_packages() && deny_config.has_denied_packages() {
            let mut function_refs = Vec::new();
            for (account_kind, verdict) in &accounts {
                if let AccountVerdict::Account(field) = verdict {
                    function_refs.extend(
                        reader
                            .visible_authenticator_function_ref(account_kind.object_id(), field)?,
                    );
                }
            }
            if let Err(error) = iota_transaction_checks::deny::check_authenticator_packages(
                deny_config,
                &function_refs,
                reader,
            ) {
                if error.is_storage_or_epoch_error() {
                    return Err(error);
                }
                return Ok(ValidationAtCommit::AuthenticatorPackageDenied(error));
            }
        }

        // The sender against the coin types of its inputs and receiving
        // objects, as at admission, but with the deny list as of the horizon,
        // the same on every validator. A kept receiving object was loaded at
        // the version the transaction names. A shared input's object is not
        // loaded, so its type is read on its own. Execution also checks the
        // coins Move code receives, and the coins it writes, against the deny
        // list as the epoch started.
        let mut coin_types = coin_types_for_denylist_check(
            tx_checked_input_objects
                .inner()
                .iter_objects()
                .chain(
                    per_authenticator_checked_input_objects
                        .iter()
                        .flat_map(|objects| objects.inner().iter_objects()),
                )
                .chain(tx_receiving_objects.iter_objects()),
        );
        for input in tx_checked_input_objects.inner().iter().chain(
            per_authenticator_checked_input_objects
                .iter()
                .flat_map(|objects| objects.inner().iter()),
        ) {
            if let (
                InputObjectKind::SharedMoveObject {
                    id,
                    initial_shared_version,
                    ..
                },
                None,
            ) = (input.input_object_kind, input.as_object())
            {
                coin_types.extend(reader.read_shared_coin_type(id, initial_shared_version)?);
            }
        }
        if let Some(denial) = DenyListAtCommit::new(reader).denial(tx.sender(), coin_types)? {
            return Err(denial.into());
        }

        // Last, so a check that rejects the transaction outright is reported
        // rather than a missing verdict that invites a resubmission.
        for (account_kind, verdict) in accounts {
            if let AccountVerdict::Missing(reason) = verdict {
                return Ok(ValidationAtCommit::Missing(account_kind, reason));
            }
        }

        Ok(ValidationAtCommit::Keep(
            tx_checked_input_objects.inner().filter_owned_objects(),
        ))
    }

    /// Whether this validator's latest state records a claim of `address`:
    /// the authenticator function field the claim attached to its account
    /// (see [`CommitIndexedReader::read_claimed_address`]).
    fn claimed_in_store(&self, address: Address) -> IotaResult<bool> {
        let field_id = derive_authenticator_function_ref_v1_dynamic_field_id(address)?;
        Ok(self
            .get_object_cache_reader()
            .try_get_object(&field_id)?
            .is_some())
    }

    /// Rejects a `ClaimAccount` of an address this validator's latest state
    /// already records as claimed. Only an early answer, before consensus or
    /// in a simulation: post-consensus validation decides from what every
    /// validator shares.
    fn check_claimed_address_not_in_store(&self, tx: &Transaction) -> IotaResult {
        if !matches!(tx.kind(), TransactionKind::ClaimAccount(_)) {
            return Ok(());
        }
        let address = tx.sender();
        fp_ensure!(
            !self.claimed_in_store(address)?,
            UserInputError::AccountAlreadyExplicit { address }.into()
        );
        Ok(())
    }

    /// Rejects a transaction where an address signs with a plain signature
    /// although this validator's latest state records it as claimed. Only an
    /// early answer, before consensus: post-consensus validation decides from
    /// what every validator shares.
    fn check_plain_signed_addresses_not_in_store(
        &self,
        transaction: &SenderSignedTransaction,
        protocol_config: &ProtocolConfig,
    ) -> IotaResult {
        if !protocol_config.reject_plain_signatures_for_explicit_accounts() {
            return Ok(());
        }
        for address in plain_signed_addresses(transaction) {
            fp_ensure!(
                !self.claimed_in_store(address)?,
                UserInputError::PlainSignatureForExplicitAccount { address }.into()
            );
        }
        Ok(())
    }

    /// This is a private method and should be kept that way. It doesn't check
    /// whether the provided transaction is a system transaction, and hence
    /// can only be called internally.
    async fn handle_transaction_impl(
        &self,
        transaction: VerifiedTransaction,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<VerifiedSignedTransaction> {
        // Ensure that validator cannot reconfigure while we are signing the tx
        let _execution_lock = self.execution_lock_for_signing(epoch_store)?;

        let owned_objects = self
            .handle_transaction_validation_checks(
                &transaction,
                epoch_store,
                &self.config.transaction_deny_config,
            )
            .await?;
        // After the checks above, so a permanent local error is reported ahead
        // of the retriable "not executed yet".
        self.check_transaction_dependency_for_signing(&transaction, epoch_store)?;

        // Concurrent requests for the same transaction are signed once; the others
        // get the stored signature instead of signing and writing it again.
        let _signing_lock = epoch_store.acquire_signing_lock(transaction.digest());
        if let Some(signed_transaction) =
            epoch_store.get_signed_transaction(transaction.digest())?
        {
            self.metrics.tx_already_processed.inc();
            return Ok(signed_transaction);
        }

        let epoch = epoch_store.epoch();
        let signed_transaction =
            VerifiedSignedTransaction::new(epoch, transaction, self.name, &*self.secret);

        // Check and write locks, to signed transaction, into the database
        // The call to self.set_transaction_lock checks the lock is not conflicting,
        // and returns ConflictingTransaction error in case there is a lock on a
        // different existing transaction.
        self.get_cache_writer().try_acquire_transaction_locks(
            epoch_store,
            &owned_objects,
            signed_transaction.clone(),
        )?;

        Ok(signed_transaction)
    }

    /// Initiate a new transaction.
    #[instrument(name = "handle_transaction", level = "trace", skip_all, fields(tx_digest = ?transaction.digest(), sender = transaction.data().transaction().gas_owner().to_string()
    ))]
    pub async fn handle_transaction(
        &self,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        transaction: VerifiedTransaction,
    ) -> IotaResult<HandleTransactionResponse> {
        let tx_digest = *transaction.digest();
        debug!("handle_transaction");

        // Ensure an idempotent answer.
        if let Some(status) = self.get_transaction_status_in_epoch(&tx_digest, epoch_store)? {
            return Ok(HandleTransactionResponse { status });
        }

        let _metrics_guard = self
            .metrics
            .authority_state_handle_transaction_latency
            .start_timer();
        self.metrics.tx_orders.inc();

        let signed = self.handle_transaction_impl(transaction, epoch_store).await;
        match signed {
            Ok(s) => {
                if self.is_committee_validator(epoch_store) {
                    if let Some(validator_tx_finalizer) = &self.validator_tx_finalizer {
                        let tx = s.clone();
                        let validator_tx_finalizer = validator_tx_finalizer.clone();
                        let cache_reader = self.get_transaction_cache_reader().clone();
                        let epoch_store = epoch_store.clone();
                        spawn_monitored_task!(epoch_store.within_alive_epoch(
                            validator_tx_finalizer.track_signed_tx(cache_reader, &epoch_store, tx)
                        ));
                    }
                }
                Ok(HandleTransactionResponse {
                    status: TransactionStatus::Signed(s.into_inner().into_sig()),
                })
            }
            // It happens frequently that while we are checking the validity of the transaction, it
            // has just been executed.
            // In that case, we could still return Ok to avoid showing confusing errors.
            Err(err) => Ok(HandleTransactionResponse {
                status: self
                    .get_transaction_status_in_epoch(&tx_digest, epoch_store)?
                    .ok_or(err)?,
            }),
        }
    }

    /// Returns the status of the transaction as seen from `epoch_store`,
    /// while holding the execution lock so that the node cannot change epoch
    /// during the read.
    ///
    /// # Errors
    ///
    /// Same as [`Self::execution_lock_for_signing`], plus any error from
    /// reading the transaction status.
    fn get_transaction_status_in_epoch(
        &self,
        tx_digest: &TransactionDigest,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<Option<TransactionStatus>> {
        let _execution_lock = self.execution_lock_for_signing(epoch_store)?;
        Ok(self
            .get_transaction_status(tx_digest, epoch_store)?
            .map(|(_, status)| status))
    }

    pub fn check_system_overload_at_signing(&self) -> bool {
        self.config
            .authority_overload_config
            .check_system_overload_at_signing
    }

    pub fn check_system_overload_at_execution(&self) -> bool {
        self.config
            .authority_overload_config
            .check_system_overload_at_execution
    }

    /// Checks system overload conditions before accepting a transaction in
    /// the certificate flow: authority overload (execution latency), the
    /// execution scheduler (execution queue), consensus adapter (queue
    /// limit), and writeback cache backpressure.
    ///
    /// The P-COOL flow uses
    /// [`AuthorityState::reserve_consensus_queue_slot()`] instead, which
    /// counts the transaction in the consensus queue and then checks only
    /// the queue and the limit on attestation dry runs, since
    /// execution-based overload is handled after consensus. With validator
    /// attestation, it also runs
    /// [`AuthorityState::check_authority_overload_for_attestation()`].
    pub(crate) fn check_system_overload(
        &self,
        consensus_adapter: &Arc<ConsensusAdapter>,
        tx: &SenderSignedTransaction,
        do_authority_overload_check: bool,
    ) -> IotaResult {
        if do_authority_overload_check {
            self.check_authority_overload(tx).tap_err(|_| {
                self.update_overload_metrics("execution_queue");
            })?;
        }
        self.execution_scheduler
            .check_execution_overload(self.overload_config(), tx)
            .tap_err(|_| {
                self.update_overload_metrics("execution_pending");
            })?;
        consensus_adapter.check_consensus_overload().tap_err(|_| {
            self.update_overload_metrics("consensus");
        })?;

        let pending_tx_count = self
            .get_cache_commit()
            .approximate_pending_transaction_count();
        if pending_tx_count
            > self
                .config
                .execution_cache_config
                .writeback_cache
                .backpressure_threshold_for_rpc()
        {
            self.update_overload_metrics("writeback_cache");
            return Err(IotaError::ValidatorOverloadedRetryAfter {
                retry_after_secs: 10,
            });
        }

        Ok(())
    }

    /// Takes a P-COOL transaction's [`InflightSlot`] in the consensus queue,
    /// then runs three checks: graduated shedding against
    /// [`InflightSlot::queue_length_before()`], which also counts admissions
    /// still in progress; the permit check of
    /// [`ConsensusAdapter::check_submit_permits()`]; and the check of
    /// [`AttestationSemaphore::check_overload()`] against the limit on
    /// attestation dry runs. Returns the slot, to be passed to
    /// [`ConsensusAdapter::submit_with_slot()`]; on an error, the slot is
    /// released.
    ///
    /// # Errors
    ///
    /// [`IotaError::ValidatorOverloadedRetryAfter`] when graduated shedding
    /// rejects the transaction between the soft and hard limits, or when every
    /// attestation dry run is taken and the queue for them is full or the
    /// expected wait for one too long, and
    /// [`IotaError::TooManyTransactionsPendingConsensus`] when the consensus
    /// queue has reached `max_pending_transactions` or `submit_semaphore` has
    /// no permits left.
    pub(crate) fn reserve_consensus_queue_slot(
        &self,
        consensus_adapter: &Arc<ConsensusAdapter>,
        tx: &SenderSignedTransaction,
    ) -> IotaResult<InflightSlot> {
        let slot = consensus_adapter.reserve_inflight_slot();

        // Graduated shedding: 0% to 100% as the consensus queue fills from the
        // soft to the hard limit.
        self.check_consensus_queue_graduated_limits(
            consensus_adapter,
            tx,
            slot.queue_length_before() as usize,
        )
        .tap_err(|_| {
            self.update_overload_metrics("consensus");
        })?;

        // Graduated shedding at 100% already rejects everything at or above
        // `max_pending_transactions`, judged by the queue before this slot.
        // `check_consensus_overload()` would count the queue as it is now,
        // including slots taken after this one, and reject transactions that
        // had room, so only the `submit_semaphore` permits are checked: a
        // separate concurrency limit that graduated shedding does not cover.
        consensus_adapter.check_submit_permits().tap_err(|_| {
            self.update_overload_metrics("consensus");
        })?;

        self.attestation_semaphore.check_overload().tap_err(|_| {
            self.update_overload_metrics("attestation");
        })?;

        Ok(slot)
    }

    /// Returns a permit for one attestation dry run, waiting for a free one
    /// within the limits of
    /// [`AuthorityOverloadConfig::max_concurrent_attestations`],
    /// [`AuthorityOverloadConfig::max_queued_attestations`] and
    /// [`AuthorityOverloadConfig::max_attestation_wait`]. The permit must be
    /// held until the dry run has ended and the transaction's soft locks are
    /// taken.
    ///
    /// # Errors
    ///
    /// [`IotaError::ValidatorOverloadedRetryAfter`] when every dry run is
    /// taken and the queue for them is full, or when none frees within
    /// [`AuthorityOverloadConfig::max_attestation_wait`].
    pub(crate) async fn acquire_attestation_permit(&self) -> IotaResult<AttestationPermit> {
        self.attestation_semaphore.acquire().await.tap_err(|_| {
            self.update_overload_metrics("attestation");
        })
    }

    /// Rejects `tx` via graduated shedding at `queue_length`, the number of
    /// other transactions in the consensus queue. Scales from 0% at the soft
    /// limit to 100% at `max_pending_transactions`. Returns
    /// [`IotaError::ValidatorOverloadedRetryAfter`] for probabilistic
    /// rejection (shedding percentage < 100%, via
    /// [`overload_monitor_accept_tx()`]) or
    /// [`IotaError::TooManyTransactionsPendingConsensus`] for unconditional
    /// rejection (shedding percentage >= 100%). Updates the
    /// `consensus_queue_load_shedding_percentage` metric.
    fn check_consensus_queue_graduated_limits(
        &self,
        consensus_adapter: &Arc<ConsensusAdapter>,
        tx: &SenderSignedTransaction,
        queue_length: usize,
    ) -> IotaResult {
        let shedding_pct = compute_graduated_load_shedding_percentage(
            queue_length,
            consensus_adapter.max_pending_transactions(),
            consensus_adapter.graduated_load_shedding_soft_limit_pct(),
        );

        self.metrics
            .consensus_queue_load_shedding_percentage
            .set(shedding_pct as i64);

        if shedding_pct == 0 {
            return Ok(());
        }

        // At/above the hard limit, rejection is unconditional (not
        // probabilistic), so the seed-rotation retry hint of
        // `ValidatorOverloadedRetryAfter` doesn't apply - return the
        // capacity-bound error instead.
        if shedding_pct >= 100 {
            return Err(IotaError::TooManyTransactionsPendingConsensus);
        }

        overload_monitor_accept_tx(shedding_pct, tx.digest())
    }

    fn check_authority_overload(&self, tx: &SenderSignedTransaction) -> IotaResult {
        if !self.overload_info.is_overload.load(Ordering::Relaxed) {
            return Ok(());
        }

        let load_shedding_percentage = self
            .overload_info
            .local_load_shedding_percentage
            .load(Ordering::Relaxed);
        overload_monitor_accept_tx(load_shedding_percentage, tx.digest())
    }

    /// Sheds `tx` at this validator's local load shedding percentage, by its
    /// digest, when `check_system_overload_at_signing` is set.
    ///
    /// # Errors
    ///
    /// [`IotaError::ValidatorOverloadedRetryAfter`], so that the client
    /// submits through another validator.
    pub(crate) fn check_authority_overload_for_attestation(
        &self,
        tx: &SenderSignedTransaction,
    ) -> IotaResult {
        if !self.check_system_overload_at_signing() {
            return Ok(());
        }

        self.check_authority_overload(tx).tap_err(|_| {
            self.update_overload_metrics("execution_queue");
        })
    }

    fn update_overload_metrics(&self, source: &str) {
        self.metrics
            .transaction_overload_sources
            .with_label_values(&[source])
            .inc();
    }

    /// Wait for a certificate to be executed.
    /// For consensus transactions, it needs to be sequenced by the consensus.
    /// For owned object transactions, this function will enqueue the
    /// transaction for execution.
    #[instrument(level = "trace", skip_all)]
    pub async fn wait_for_certificate_execution(
        &self,
        certificate: &VerifiedCertificate,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<TransactionEffects> {
        let _metrics_guard = if certificate.contains_shared_object() {
            self.metrics
                .execute_certificate_latency_shared_object
                .start_timer()
        } else {
            self.metrics
                .execute_certificate_latency_single_writer
                .start_timer()
        };
        trace!("wait_for_certificate_execution");

        self.metrics.total_cert_attempts.inc();

        if !certificate.contains_shared_object() {
            // Shared object transactions need to be sequenced by the consensus before
            // enqueueing for execution, done in
            // AuthorityPerEpochStore::handle_consensus_transaction(). For owned
            // object transactions, they can be enqueued for execution immediately.
            self.execution_scheduler.enqueue(
                vec![(
                    Schedulable::Transaction(VerifiedExecutableTransaction::new_from_certificate(
                        certificate.clone(),
                    )),
                    ExecutionEnv::new(),
                )],
                epoch_store,
            );
        }

        // tx could be reverted when epoch ends, so we must be careful not to return a
        // result here after the epoch ends.
        epoch_store
            .within_alive_epoch(self.notify_read_effects(
                "AuthorityState::wait_for_certificate_execution",
                certificate,
            ))
            .await
            .and_then(|r| r)
    }

    /// Internal logic to execute a transaction.
    ///
    /// Guarantees that
    /// - If input objects are available, return no permanent failure.
    /// - Execution and output commit are atomic. i.e. outputs are only written to storage,
    /// on successful execution; crashed execution has no observable effect and
    /// can be retried.
    ///
    /// It is caller's responsibility to ensure input objects are available,
    /// the transaction named by the transaction dependency input has executed
    /// unless this one was cancelled at sequencing, and locks are set. If this
    /// cannot be satisfied by the caller, `wait_for_certificate_execution()`
    /// should be called instead.
    ///
    /// Should only be called within iota-core.
    ///
    /// # Panics
    ///
    /// If an input object or the effects of that dependency are absent.
    #[instrument(level = "trace", skip_all, fields(tx_digest = ?transaction.digest()))]
    pub fn try_execute_immediately(
        &self,
        transaction: &VerifiedExecutableTransaction,
        execution_env: ExecutionEnv,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<(TransactionEffects, Option<ExecutionError>)> {
        let _scope = monitored_scope("Execution::try_execute_immediately");
        let _metrics_guard = self.metrics.internal_execution_latency.start_timer();

        let tx_digest = transaction.digest();

        // Acquire a lock to prevent concurrent executions of the same transaction.
        let tx_guard = epoch_store.acquire_tx_guard(transaction)?;

        // The transaction could have been processed by a concurrent attempt of the
        // same transaction, so check if the effects have already been written.
        if let Some(effects) = self
            .get_transaction_cache_reader()
            .try_get_executed_effects(tx_digest)?
        {
            if let Some(expected_effects_digest_inner) = execution_env.expected_effects_digest {
                assert_eq!(
                    effects.digest(),
                    expected_effects_digest_inner,
                    "Unexpected effects digest for transaction {tx_digest}"
                );
            }
            tx_guard.release();
            return Ok((effects, None));
        }

        let (tx_input_objects, per_authenticator_inputs) = self.read_objects_for_execution(
            tx_guard.as_lock_guard(),
            transaction,
            execution_env.assigned_versions,
            epoch_store,
        )?;

        self.process_transaction(
            tx_guard,
            transaction,
            tx_input_objects,
            per_authenticator_inputs,
            execution_env.expected_effects_digest,
            &execution_env.attestation,
            epoch_store,
        )
        .tap_err(|e| info!(?tx_digest, "process_transaction failed: {e}"))
        .tap_ok(
            |(fx, _)| debug!(?tx_digest, fx_digest=?fx.digest(), "process_transaction succeeded"),
        )
    }

    /// Reads the input objects of `transaction` at the versions in
    /// `assigned_shared_object_versions`, together with the outcome of the
    /// transaction named by its transaction dependency input unless
    /// `transaction` was cancelled at sequencing.
    ///
    /// # Panics
    ///
    /// If an input object or the effects of that dependency are absent. The
    /// execution scheduler releases a transaction only once both are
    /// available; other callers must make sure of it themselves.
    pub fn read_objects_for_execution(
        &self,
        tx_lock: &TxLockGuard,
        transaction: &VerifiedExecutableTransaction,
        assigned_shared_object_versions: AssignedVersions,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<(InputObjects, Vec<(InputObjects, ObjectReadResult)>)> {
        let _scope = monitored_scope("Execution::load_input_objects");
        let _metrics_guard = self
            .metrics
            .execution_load_input_objects_latency
            .start_timer();

        let input_objects = transaction.collect_all_input_object_kind_for_reading(
            epoch_store
                .protocol_config()
                .move_authenticator_type_arg_packages_as_inputs(),
        )?;

        let mut input_objects = self.input_loader.read_objects_for_execution(
            &transaction.key(),
            tx_lock,
            &input_objects,
            &assigned_shared_object_versions,
            epoch_store.epoch(),
        )?;

        // Read exactly when the scheduler waited for it, so that its effects
        // are present here.
        if let Some(InputKey::ExecutedTransaction { digest: dependency }) =
            transaction_dependency_input_key(transaction, &assigned_shared_object_versions)
        {
            let effects = self
                .get_transaction_cache_reader()
                .get_executed_effects(&dependency)
                .unwrap_or_else(|| {
                    panic!(
                        "transaction {:?} depends on transaction {dependency}, whose effects \
                         are absent although the scheduler released the dependent",
                        transaction.digest()
                    )
                });
            input_objects.set_transaction_dependency(TransactionDependencyReadResult {
                digest: dependency,
                succeeded: effects.status().is_success(),
            });
        }

        transaction.split_input_objects_into_groups_for_reading(input_objects)
    }

    /// Checks the outcome of the transaction named by `transaction`'s
    /// dependency input, when this node knows one: an error if the dependency
    /// failed, was cancelled, or executed in an earlier epoch. Returns the
    /// dependency's digest when it has not executed here yet, `None` when it
    /// has or `transaction` has no dependency input.
    pub fn check_transaction_dependency_known_outcome(
        &self,
        transaction: &Transaction,
        current_epoch: EpochId,
    ) -> IotaResult<Option<TransactionDigest>> {
        let Some(digest) = transaction.transaction_dependency() else {
            return Ok(None);
        };
        let Some(effects) = self
            .get_transaction_cache_reader()
            .try_get_executed_effects(&digest)?
        else {
            return Ok(Some(digest));
        };
        if !effects.status().is_success() {
            return Err(UserInputError::TransactionDependencyFailed { digest }.into());
        }
        if effects.epoch() < current_epoch {
            return Err(UserInputError::TransactionDependencyNotInCurrentEpoch {
                digest,
                executed_epoch: effects.epoch(),
            }
            .into());
        }
        Ok(None)
    }

    /// The error to report when `transaction`'s Move authentication failed at
    /// admission with `error`: the error of
    /// [`Self::check_transaction_dependency_known_outcome`] if it returns one;
    /// the retriable `TransactionDependencyNotFound` while the dependency has
    /// not executed here, since the authenticators ran without its writes;
    /// `error` otherwise.
    fn authentication_failure(
        &self,
        transaction: &Transaction,
        current_epoch: EpochId,
        error: IotaError,
    ) -> IotaError {
        match self.check_transaction_dependency_known_outcome(transaction, current_epoch) {
            Ok(Some(digest)) => UserInputError::TransactionDependencyNotFound { digest }.into(),
            Ok(None) => error,
            Err(dependency_error) => dependency_error,
        }
    }

    /// Checks the transaction named by `transaction`'s dependency input before
    /// signing it in the certificate flow: it must have executed successfully
    /// in the current epoch on this validator. Not executed here yet is
    /// reported with a retriable error, so the client's driver retries once it
    /// has.
    fn check_transaction_dependency_for_signing(
        &self,
        transaction: &VerifiedTransaction,
        epoch_store: &AuthorityPerEpochStore,
    ) -> IotaResult<()> {
        if let Some(digest) = self.check_transaction_dependency_known_outcome(
            transaction.data().transaction(),
            epoch_store.epoch(),
        )? {
            return Err(UserInputError::TransactionDependencyNotFound { digest }.into());
        }
        Ok(())
    }

    /// Test only wrapper for `try_execute_immediately()` above, useful for
    /// checking errors if the pre-conditions are not satisfied, and
    /// executing change epoch transactions. With the P-COOL flow, a committee
    /// validator executes only transactions of commits its consensus handler
    /// assigned, so a transaction the handler has not assigned is assigned to
    /// a new commit first.
    pub fn try_execute_for_test(
        &self,
        certificate: &VerifiedCertificate,
        execution_env: ExecutionEnv,
    ) -> IotaResult<(VerifiedSignedTransactionEffects, Option<ExecutionError>)> {
        let epoch_store = self.epoch_store_for_testing();
        epoch_store.assign_to_a_new_commit_for_testing(&[certificate.key()]);
        let (effects, execution_error_opt) = self.try_execute_immediately(
            &VerifiedExecutableTransaction::new_from_certificate(certificate.clone()),
            execution_env,
            &epoch_store,
        )?;
        let signed_effects = self.sign_effects(effects, &epoch_store)?;
        Ok((signed_effects, execution_error_opt))
    }

    /// Non-fallible version of `try_execute_for_test()`.
    pub fn execute_for_test(
        &self,
        certificate: &VerifiedCertificate,
        execution_env: ExecutionEnv,
    ) -> (VerifiedSignedTransactionEffects, Option<ExecutionError>) {
        self.try_execute_for_test(certificate, execution_env)
            .expect("try_execute_for_test should not fail")
    }

    pub async fn notify_read_effects(
        &self,
        task_name: &'static str,
        certificate: &VerifiedCertificate,
    ) -> IotaResult<TransactionEffects> {
        self.get_transaction_cache_reader()
            .try_notify_read_executed_effects(task_name, &[*certificate.digest()])
            .await
            .map(|mut r| r.pop().expect("must return correct number of effects"))
    }

    fn check_owned_locks(&self, owned_object_refs: &[ObjectReference]) -> IotaResult {
        self.get_object_cache_reader()
            .try_check_owned_objects_are_live(owned_object_refs)
    }

    /// This function captures the required state to debug a forked transaction.
    /// The dump is written to a file in dir `path`, with name prefixed by the
    /// transaction digest. NOTE: Since this info escapes the validator
    /// context, make sure not to leak any private info here
    pub(crate) fn debug_dump_transaction_state(
        &self,
        tx_digest: &TransactionDigest,
        effects: &TransactionEffects,
        expected_effects_digest: TransactionEffectsDigest,
        inner_temporary_store: &InnerTemporaryStore,
        transaction: &VerifiedExecutableTransaction,
        transaction_dependency: Option<TransactionDependencyReadResult>,
        debug_dump_config: &StateDebugDumpConfig,
    ) -> IotaResult<PathBuf> {
        // Fall back to the OS temp directory if no dump directory is configured.
        // This is safe: dump files are named by transaction digest, so no collisions.
        let dump_dir = debug_dump_config
            .dump_file_directory
            .as_ref()
            .cloned()
            .unwrap_or(std::env::temp_dir());
        let epoch_store = self.load_epoch_store_one_call_per_task();

        NodeStateDump::new(
            tx_digest,
            effects,
            expected_effects_digest,
            self.get_object_store().as_ref(),
            &epoch_store,
            inner_temporary_store,
            transaction,
            transaction_dependency,
        )?
        .write_to_file(&dump_dir)
        .map_err(|e| IotaError::FileIO(e.to_string()))
    }

    #[instrument(name = "process_certificate", level = "trace", skip_all, fields(tx_digest = ?transaction.digest(), sender = ?transaction.data().transaction().gas_owner().to_string()))]
    pub(crate) fn process_transaction(
        &self,
        tx_guard: TxGuard,
        transaction: &VerifiedExecutableTransaction,
        tx_input_objects: InputObjects,
        per_authenticator_inputs: Vec<(InputObjects, ObjectReadResult)>,
        expected_effects_digest: Option<TransactionEffectsDigest>,
        attestation: &AttestationSource,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<(TransactionEffects, Option<ExecutionError>)> {
        let process_transaction_start_time = tokio::time::Instant::now();
        let digest = *transaction.digest();

        let _scope = monitored_scope("Execution::process_certificate");

        fail_point_if!("correlated-crash-process-transaction", || {
            if iota_simulator::random::deterministic_probability_once(digest, 0.01) {
                iota_simulator::task::kill_current_node(None);
            }
        });

        let execution_guard = self.execution_lock_for_executable_transaction(transaction);
        // Any caller that verifies the signatures on the transaction will have already
        // checked the epoch. But paths that don't verify sigs (e.g. execution
        // from checkpoint, reading from db) present the possibility of an epoch
        // mismatch. If this transaction is not finalized in previous epoch, then it's
        // invalid.
        let execution_guard = match execution_guard {
            Ok(execution_guard) => execution_guard,
            Err(err) => {
                tx_guard.release();
                return Err(err);
            }
        };
        // Since we obtain a reference to the epoch store before taking the execution
        // lock, it's possible that reconfiguration has happened and they no
        // longer match.
        if *execution_guard != epoch_store.epoch() {
            tx_guard.release();
            info!("The epoch of the execution_guard doesn't match the epoch store");
            return Err(IotaError::WrongEpoch {
                expected_epoch: epoch_store.epoch(),
                actual_epoch: *execution_guard,
            });
        }

        // Errors originating from `execute_transaction` may be transient (failure to
        // read locks) or non-transient (transaction input is invalid, move vm
        // errors). However, all errors from this function occur before we have
        // written anything to the db, so we commit the tx guard and rely on the
        // client to retry the tx (if it was transient).
        let transaction_dependency = tx_input_objects.transaction_dependency();
        let (inner_temporary_store, effects, execution_error_opt, read_objects, attestation_record) =
            match self.execute_transaction(
                &execution_guard,
                transaction,
                tx_input_objects,
                per_authenticator_inputs,
                attestation,
                epoch_store,
            ) {
                Err(e) => {
                    info!(name = ?self.name, ?digest, "Error preparing transaction: {e}");
                    tx_guard.release();
                    return Err(e);
                }
                Ok(res) => res,
            };

        if let Some(expected_effects_digest) = expected_effects_digest {
            if effects.digest() != expected_effects_digest {
                // We dont want to mask the original error, so we log it and continue.
                match self.debug_dump_transaction_state(
                    &digest,
                    &effects,
                    expected_effects_digest,
                    &inner_temporary_store,
                    transaction,
                    transaction_dependency,
                    &self.config.state_debug_dump_config,
                ) {
                    Ok(out_path) => {
                        info!(
                            "Dumped node state for transaction {} to {}",
                            digest,
                            out_path.as_path().display().to_string()
                        );
                    }
                    Err(e) => {
                        error!("Error dumping state for transaction {}: {e}", digest);
                    }
                }
                error!(
                    tx_digest = ?digest,
                    ?expected_effects_digest,
                    actual_effects = ?effects,
                    "fork detected!"
                );
                panic!(
                    "Transaction {} is expected to have effects digest {}, but got {}!",
                    digest,
                    expected_effects_digest,
                    effects.digest(),
                );
            }
        }

        fail_point!("crash");

        self.commit_transaction(
            transaction,
            inner_temporary_store,
            &effects,
            read_objects,
            attestation_record,
            tx_guard,
            execution_guard,
            expected_effects_digest,
            epoch_store,
        )?;

        let elapsed = process_transaction_start_time.elapsed().as_micros() as f64;
        if elapsed > 0.0 {
            self.metrics
                .execution_gas_latency_ratio
                .observe(effects.gas_cost_summary().computation_cost as f64 / elapsed);
        };
        Ok((effects, execution_error_opt))
    }

    pub async fn reconfigure_traffic_control(
        &self,
        params: TrafficControlReconfigParams,
    ) -> Result<TrafficControlReconfigParams, IotaError> {
        if let Some(traffic_controller) = self.traffic_controller.as_ref() {
            traffic_controller.admin_reconfigure(params)
        } else {
            Err(IotaError::InvalidAdminRequest(
                "Traffic controller is not configured on this node".to_string(),
            ))
        }
    }

    #[instrument(level = "trace", skip_all)]
    fn commit_transaction(
        &self,
        transaction: &VerifiedExecutableTransaction,
        inner_temporary_store: InnerTemporaryStore,
        effects: &TransactionEffects,
        read_objects: ObjectSet,
        attestation_record: Option<AttestationRecord>,
        tx_guard: TxGuard,
        _execution_guard: ExecutionLockReadGuard<'_>,
        expected_effects_digest: Option<TransactionEffectsDigest>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult {
        let _scope: Option<iota_metrics::MonitoredScopeGuard> =
            monitored_scope("Execution::commit_certificate");
        let _metrics_guard = self.metrics.commit_certificate_latency.start_timer();

        let tx_digest = transaction.digest();
        if let (Some(record), Some(reason)) = (
            &attestation_record,
            cancellation_metric_label(effects.status()),
        ) {
            // The attestor is an authority index, which does not name the same
            // validator across epochs.
            let hostname = epoch_store.hostname_by_authority_index(u32::from(record.attestor));
            let charged = effects.gas_cost_summary().gas_used() > 0;
            if let Some(hostname) = hostname {
                self.metrics
                    .cancelled_attested_transactions
                    .with_label_values(&[hostname, &charged.to_string(), reason])
                    .inc();
            }
            debug!(
                ?tx_digest,
                attestor = record.attestor,
                ?hostname,
                charged,
                reason,
                "attested transaction cancelled at sequencing"
            );
        }
        let input_object_count = inner_temporary_store.input_objects.len();
        let shared_object_count = effects.input_shared_objects().len();

        let output_keys = inner_temporary_store.get_output_keys(effects);

        // The insertion to epoch_store is not atomic with the insertion to the
        // perpetual store. This is OK because we insert to the epoch store
        // first. And during lookups we always look up in the perpetual store first.
        epoch_store.insert_executed_in_epoch(tx_digest);

        let key = transaction.key();
        if !matches!(key, TransactionKey::Digest(_)) {
            epoch_store.insert_tx_key(key, *tx_digest)?;
        }

        // Genesis and the change-epoch transaction are roots of no consensus
        // commit, so the handler never assigns them one and recording them
        // would stop the node. Without rows, the reader takes what they wrote
        // as epoch-start state: genesis writes the first epoch's, the
        // change-epoch transaction the next epoch's. The migration transactions
        // executed at epoch 0 are genesis transactions too: node startup first
        // re-executes each one through `execute_genesis_transaction`, which
        // asserts its kind, to collect the genesis objects.
        if epoch_store.pcool_bookkeeping_enabled()
            && !transaction.transaction().is_genesis_tx()
            && !transaction.transaction().is_end_of_epoch_tx()
        {
            epoch_store.record_executed_transaction(&key, effects);
        }

        // Allow testing what happens if we crash here.
        fail_point!("crash");

        let transaction_outputs = TransactionOutputs::build_transaction_outputs(
            transaction.clone().into_unsigned(),
            effects.clone(),
            inner_temporary_store,
            read_objects,
            &self.metrics,
            attestation_record,
        );
        self.get_cache_writer()
            .try_write_transaction_outputs(epoch_store.epoch(), transaction_outputs.into())?;

        self.report_failed_deny_rule_update_execution(
            transaction,
            effects,
            expected_effects_digest,
            epoch_store,
        );

        if transaction.transaction().is_end_of_epoch_tx() {
            // At the end of epoch, since system packages may have been upgraded, force
            // reload them in the cache.
            self.get_object_cache_reader()
                .force_reload_system_packages(&BuiltInFramework::all_package_ids());
        }

        // `commit_transaction()` finished, the tx is fully committed to the store.
        tx_guard.commit_tx();

        match self.execution_scheduler.as_ref() {
            ExecutionSchedulerWrapper::ExecutionScheduler(_) => {}
            ExecutionSchedulerWrapper::TransactionManager(tm) => {
                // Notifies transaction manager about transaction and output objects committed.
                // This provides necessary information to transaction manager to start executing
                // additional ready transactions.
                tm.notify_commit(tx_digest, output_keys, epoch_store);
                // A transaction with a non-digest key can execute from a synced
                // checkpoint, in which case local randomness generation — the only
                // other caller of `notify_transaction_key` — never runs for that
                // round and would leave the env parked under its key forever. The
                // enqueue this triggers is filtered out as already executed.
                if let Some(key) = transaction.non_digest_key() {
                    tm.notify_transaction_key(epoch_store, key, *tx_digest);
                }
            }
        }

        self.update_metrics(transaction, input_object_count, shared_object_count);
        if let Some(record) = &attestation_record {
            self.count_attestation_verdict(record, epoch_store);
        }

        Ok(())
    }

    /// Counts the verdict of `record` in `attestation_verdicts_total` and, for
    /// a `Refuted` verdict, its units in `attestation_refuted_units`.
    fn count_attestation_verdict(
        &self,
        record: &AttestationRecord,
        epoch_store: &AuthorityPerEpochStore,
    ) {
        // The attestor is an authority index, which does not name the same
        // validator across epochs.
        let Some(hostname) = epoch_store.hostname_by_authority_index(u32::from(record.attestor))
        else {
            return;
        };
        let verdict = match record.verdict {
            AttestationVerdict::Valid => "valid",
            AttestationVerdict::Inaccurate => "inaccurate",
            AttestationVerdict::Refuted { .. } => "refuted",
            AttestationVerdict::Undecided => "undecided",
            AttestationVerdict::ValidAfterRerun { .. } => "valid_after_rerun",
        };
        self.metrics
            .attestation_verdicts_total
            .with_label_values(&[hostname, verdict])
            .inc();
        if let AttestationVerdict::Refuted { units } = record.verdict {
            self.metrics
                .attestation_refuted_units
                .with_label_values(&[hostname])
                .inc_by(units);
        }
    }

    fn update_metrics(
        &self,
        transaction: &VerifiedExecutableTransaction,
        input_object_count: usize,
        shared_object_count: usize,
    ) {
        // count signature by scheme, for multisig
        if transaction.has_multisig() {
            self.metrics.multisig_sig_count.inc();
        }

        self.metrics.total_effects.inc();
        self.metrics.total_certs.inc();

        if shared_object_count > 0 {
            self.metrics.shared_obj_tx.inc();
        }

        if transaction.is_sponsored_tx() {
            self.metrics.sponsored_tx.inc();
        }

        self.metrics
            .num_input_objs
            .observe(input_object_count as f64);
        self.metrics
            .num_shared_objects
            .observe(shared_object_count as f64);
        self.metrics
            .batch_size
            .observe(transaction.data().transaction().kind().num_commands() as f64);
    }

    /// `execute_transaction()` validates the transaction input, and executes
    /// the transaction, returning effects, output objects, events, etc.
    ///
    /// It reads state from the db (both owned and shared locks), but it has no
    /// side effects.
    ///
    /// It can be generally understood that a failure of `execute_transaction`
    /// indicates a non-transient error, e.g. the transaction input is
    /// somehow invalid, the correct locks are not held, etc. However, this
    /// is not entirely true, as a transient db read error may also cause
    /// this function to fail.
    #[instrument(level = "trace", skip_all)]
    fn execute_transaction(
        &self,
        _execution_guard: &ExecutionLockReadGuard<'_>,
        transaction: &VerifiedExecutableTransaction,
        tx_input_objects: InputObjects,
        per_authenticator_inputs: Vec<(InputObjects, ObjectReadResult)>,
        attestation: &AttestationSource,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<TransactionExecutionResult> {
        let _scope = monitored_scope("Execution::execute_certificate");
        let _metrics_guard = self.metrics.prepare_certificate_latency.start_timer();
        let prepare_transaction_start_time = tokio::time::Instant::now();

        let protocol_config = epoch_store.protocol_config();

        let reference_gas_price = epoch_store.reference_gas_price();

        let epoch_id = epoch_store.epoch_start_config().epoch_data().epoch_id();
        let epoch_start_timestamp = epoch_store
            .epoch_start_config()
            .epoch_data()
            .epoch_start_timestamp();

        let tracking_store = TrackingBackingStore::new(self.get_backing_store().as_ref());
        let backing_store = &tracking_store;

        let tx_digest = *transaction.digest();

        // TODO: We need to move this to a more appropriate place to avoid redundant
        // checks.
        let tx = transaction.data().transaction();
        tx.validity_check(protocol_config)?;

        // The user signature of an attested transaction is verified pre-consensus
        // in the block verifier (`IotaTxValidator::validate_transactions`), exactly
        // as for an unattested one, and is not re-checked here.

        // Read before execution, judged after it together with the claim's
        // effects (see `claim_execution_fault`).
        let claimed_before_execution = matches!(tx.kind(), TransactionKind::ClaimAccount(_))
            .then(|| self.claimed_in_store(tx.sender()))
            .transpose()?;

        let (kind, signer, gas_data) = tx.execution_parts();

        let move_authenticators = transaction.move_authenticators();

        #[cfg_attr(not(any(msim, fail_points)), expect(unused_mut))]
        let (inner_temp_store, mut effects, execution_error, outcome) = if move_authenticators
            .is_empty()
        {
            // No Move authentication required, proceed to execute the transaction directly.

            // The cost of partially re-auditing a transaction before execution is
            // tolerated.
            let (tx_gas_status, tx_checked_input_objects) =
                iota_transaction_checks::check_certificate_input(
                    transaction,
                    tx_input_objects,
                    protocol_config,
                    reference_gas_price,
                )?;

            let owned_object_refs = tx_checked_input_objects.inner().filter_owned_objects();
            self.check_owned_locks(&owned_object_refs)?;
            let (inner_temp_store, _gas_status, effects, _timings, execution_error_opt) =
                epoch_store.executor().execute_transaction_to_effects(
                    backing_store,
                    protocol_config,
                    self.metrics.limits_metrics.clone(),
                    // TODO: would be nice to pass the whole NodeConfig here, but it creates a
                    // cyclic dependency w/ iota-adapter
                    self.config
                        .expensive_safety_check_config
                        .enable_deep_per_tx_iota_conservation_check(),
                    self.config.certificate_deny_config.certificate_deny_set(),
                    epoch_store.get_chain_identifier(),
                    &epoch_id,
                    epoch_start_timestamp,
                    tx_checked_input_objects,
                    gas_data,
                    tx_gas_status,
                    kind,
                    signer,
                    tx_digest,
                    &mut None,
                );
            // Without Move authentication there is nothing to judge.
            let outcome = attestation_verdict::ExecutionOutcome {
                blame: None,
                consumed_units: 0,
                body_ran: attestation_verdict::body_ran(false, execution_error_opt.as_ref().err()),
            };
            (inner_temp_store, effects, execution_error_opt, outcome)
        } else {
            // One or more `MoveAuthenticator` signatures present — authenticate each and
            // then execute the transaction.
            // It is supposed that `MoveAuthenticator` availability is checked in
            // `SenderSignedTransaction::validity_check`.

            debug_assert_eq!(
                move_authenticators.len(),
                per_authenticator_inputs.len(),
                "Move authenticators amount must match the number of authenticator inputs"
            );

            // The first account that cannot be resolved fails the transaction. The
            // remaining inputs are still collected, since the failure effects need
            // them whether or not anyone is charged gas.
            let mut per_authenticator_input_objects = Vec::with_capacity(move_authenticators.len());
            let mut resolutions = Vec::with_capacity(move_authenticators.len());
            for (move_authenticator, (authenticator_input_objects, account_object)) in
                move_authenticators.iter().zip(per_authenticator_inputs)
            {
                // The shape of the object to authenticate is decided by the
                // transaction bytes, and `validity_check` settles it in the
                // consensus handler, so it cannot be wrong here.
                let (account_object_id, account_object_version, account_object_digest) =
                    move_authenticator
                        .object_to_authenticate_components()
                        .expect(
                            "the object to authenticate is validated before consensus and cannot \
                                be invalid during execution",
                        );

                // Unlike the shape above, resolving the account depends on state,
                // so post-consensus validation cannot keep this check. Here, an
                // account that fails it produces failure effects instead of a
                // panic.
                resolutions.push(self.check_move_account_for_execution(
                    account_object_id,
                    account_object_version,
                    account_object_digest,
                    account_object,
                    &move_authenticator.address(),
                    protocol_config,
                ));

                per_authenticator_input_objects.push(authenticator_input_objects);
            }

            // Serialize the Transaction for the auth context.
            let tx_bytes = bcs::to_bytes(tx).expect("Transaction serialization cannot fail");

            let (sender_auth_digest, sponsor_auth_digest) =
                transaction.data().compute_auth_digests()?;

            // Check the `MoveAuthenticator` input objects. These are needed to build the
            // effect whether or not authentication ultimately runs.
            // The `MoveAuthenticator` receiving objects are checked on the signing step.
            // `max_auth_gas` is used here as a Move authenticator gas budget until it is
            // not a part of the transaction data.
            let authenticator_gas_budget = protocol_config.max_auth_gas();
            let (
                gas_status,
                per_authenticator_checked_input_objects,
                authenticator_and_tx_checked_input_objects,
            ) = iota_transaction_checks::check_certificate_and_move_authenticator_input(
                tx,
                tx_input_objects,
                per_authenticator_input_objects,
                None,
                authenticator_gas_budget,
                protocol_config,
                reference_gas_price,
            )?;

            let owned_object_refs = authenticator_and_tx_checked_input_objects
                .inner()
                .filter_owned_objects();
            self.check_owned_locks(&owned_object_refs)?;

            // Only attested transactions can have their Move-authentication
            // failure attributed, and only they carry recorded versions to judge.
            let attestation_verdict_context = match attestation {
                AttestationSource::Attestation {
                    attestation,
                    sequenced_at,
                } => Some(attestation_verdict::AttestationVerdictContext {
                    attestation,
                    attested_versions: attestation_verdict::AttestedObjectVersions {
                        object_cache: self.get_object_cache_reader().as_ref(),
                        transaction_cache: self.get_transaction_cache_reader().as_ref(),
                        epoch_store,
                        sequenced_at: *sequenced_at,
                        window: protocol_config.attestation_freshness_window_commits_as_option(),
                    },
                    store: backing_store,
                    executor: epoch_store.executor().as_ref(),
                    protocol_config,
                    metrics: self.metrics.limits_metrics.clone(),
                    chain_identifier: epoch_store.get_chain_identifier(),
                    epoch_id,
                    epoch_timestamp_ms: epoch_start_timestamp,
                    reference_gas_price,
                    gas_data: gas_data.clone(),
                    authenticators: attestation_verdict::authenticator_inputs(
                        &move_authenticators,
                        &per_authenticator_checked_input_objects,
                    ),
                    executed_versions: attestation_verdict::executed_versions(
                        &per_authenticator_checked_input_objects,
                        &resolutions,
                    ),
                    transaction: transaction.data(),
                    transaction_signer: signer,
                    transaction_digest: tx_digest,
                    sender_auth_digest,
                    sponsor_auth_digest,
                }),
                AttestationSource::Unattested | AttestationSource::Certified(_) => None,
            };

            // The function refs of the accounts that resolved, so an
            // authenticator that runs after another account failed to resolve
            // still finds its own.
            let (sender_authenticator_function_ref, sponsor_authenticator_function_ref) =
                extract_auth_fun_refs(signer, gas_data.owner, |address| {
                    move_authenticators
                        .iter()
                        .zip(&resolutions)
                        .find(|(move_authenticator, _)| move_authenticator.address() == address)
                        .and_then(|(_, resolution)| resolution.as_ref().ok())
                        .map(|function_ref| function_ref.authenticator_function_ref.clone())
                });

            let accounts = move_authenticators
                .iter()
                .map(|move_authenticator| move_authenticator.address())
                .collect::<Vec<_>>();
            debug_assert_eq!(
                move_authenticators.len(),
                per_authenticator_checked_input_objects.len(),
                "Move authenticators amount must match the number of checked authenticator inputs"
            );
            // Under the P-COOL flow, a gas owner that cannot be resolved did
            // not authorize the transaction, so `gas_owner_pays` decides who
            // pays; its own failure is then the one reported.
            let pcool_flow = protocol_config.enable_pcool_flow();
            let mut first_resolution_error = None;
            let mut gas_owner_resolution_error = None;
            let mut resolved_authenticators = Vec::with_capacity(move_authenticators.len());
            for ((move_authenticator, resolution), authenticator_checked_input_objects) in
                move_authenticators
                    .into_iter()
                    .zip(resolutions)
                    .zip(per_authenticator_checked_input_objects)
            {
                match resolution {
                    Ok(function_ref) => {
                        resolved_authenticators.push(MoveAuthenticatorForExecution {
                            authenticator: move_authenticator.to_owned(),
                            function_ref,
                            input_objects: authenticator_checked_input_objects,
                        })
                    }
                    Err(error) if pcool_flow && move_authenticator.address() == gas_data.owner => {
                        gas_owner_resolution_error = Some(error);
                    }
                    Err(error) => {
                        first_resolution_error.get_or_insert(error);
                    }
                }
            }

            let auth_context_data = AuthContextData {
                transaction_data_bytes: tx_bytes,
                sender_auth_digest,
                sponsor_auth_digest,
                sender_authenticator_function_ref,
                sponsor_authenticator_function_ref,
            };

            // With a resolution failure, the executor gets the failure in place
            // of the list, with the accounts the authenticators would have
            // authenticated and, under the P-COOL flow, the gas owner's
            // authenticator if its account resolved, so it can decide who pays.
            let authenticators = match gas_owner_resolution_error.or(first_resolution_error) {
                Some(error) => MoveAuthenticatorsForExecution::ResolutionFailed {
                    error,
                    accounts,
                    gas_owner: if pcool_flow {
                        resolved_authenticators
                            .into_iter()
                            .find(|resolved| resolved.authenticator.address() == gas_data.owner)
                            .map(Box::new)
                    } else {
                        None
                    },
                },
                None => MoveAuthenticatorsForExecution::Resolved(resolved_authenticators),
            };

            // Whether the gas owner pays for a failed authentication: the judge
            // answers for an attested transaction, the certified record when
            // executing from a checkpoint, and the engine decides otherwise.
            // The judge's answer is kept for the record.
            let blame = Cell::new(None);
            let judge_decides;
            let record_decides;
            let gas_owner_pays: Option<&GasOwnerPays<'_>> =
                match (attestation, &attestation_verdict_context) {
                    (AttestationSource::Attestation { .. }, Some(context)) => {
                        judge_decides = |kind: &ExecutionErrorKind| {
                            let answer = context.decide_authentication_failure_blame(kind);
                            blame.set(Some(answer));

                            match answer {
                                attestation_verdict::AuthenticationFailureBlame::Account {
                                    rerun_computation_units,
                                } => Some(rerun_computation_units),
                                attestation_verdict::AuthenticationFailureBlame::Attestor {
                                    ..
                                }
                                | attestation_verdict::AuthenticationFailureBlame::Undecided
                                | attestation_verdict::AuthenticationFailureBlame::Nobody => None,
                            }
                        };
                        Some(&judge_decides)
                    }
                    (AttestationSource::Certified(record), _)
                        if protocol_config.enable_validator_attestation() =>
                    {
                        // Only the records other than `Valid` are certified, and
                        // consensus requires an attestation on every user
                        // transaction while the flag is on, so no record means
                        // the attestation was valid. The gas owner pays unless
                        // the judge blamed the attestor or could not decide,
                        // and pays for the judge's re-run when the record
                        // certifies one that passed.
                        let pays = match record.map(|record| record.verdict) {
                            Some(
                                AttestationVerdict::Refuted { .. } | AttestationVerdict::Undecided,
                            ) => None,
                            Some(AttestationVerdict::ValidAfterRerun { units }) => Some(units),
                            Some(AttestationVerdict::Valid | AttestationVerdict::Inaccurate)
                            | None => Some(0),
                        };
                        record_decides = move |_: &ExecutionErrorKind| pays;
                        Some(&record_decides)
                    }
                    _ => None,
                };

            let (
                inner_temp_store,
                gas_status,
                effects,
                _timings,
                execution_error_opt,
                authentication_error,
            ) = epoch_store
                .executor()
                .authenticate_then_execute_transaction_to_effects(
                    backing_store,
                    protocol_config,
                    self.metrics.limits_metrics.clone(),
                    self.config
                        .expensive_safety_check_config
                        .enable_deep_per_tx_iota_conservation_check(),
                    self.config.certificate_deny_config.certificate_deny_set(),
                    epoch_store.get_chain_identifier(),
                    &epoch_id,
                    epoch_start_timestamp,
                    gas_data,
                    gas_status,
                    authenticators,
                    authenticator_and_tx_checked_input_objects,
                    gas_owner_pays,
                    kind,
                    signer,
                    tx_digest,
                    auth_context_data,
                    &mut None,
                );
            // Only an attested transaction whose authentication failed is
            // judged, on the authentication error itself: the body's own
            // checks may have replaced it in the effects. A failure the engine
            // did not ask the judge about is judged here, for the record.
            let blame = blame.get().or_else(|| {
                match (&attestation_verdict_context, &authentication_error) {
                    (Some(context), Some(kind)) => {
                        Some(context.decide_authentication_failure_blame(kind))
                    }
                    _ => None,
                }
            });
            let outcome = attestation_verdict::ExecutionOutcome {
                blame,
                consumed_units: attestation_verdict::consumed_units(gas_status),
                body_ran: attestation_verdict::body_ran(
                    authentication_error.is_some(),
                    execution_error_opt.as_ref().err(),
                ),
            };

            (inner_temp_store, effects, execution_error_opt, outcome)
        };

        if let Some(fault) = claimed_before_execution.and_then(|claimed_before| {
            claim_execution_fault(
                claimed_before,
                effects.status(),
                protocol_config.allow_claim_account_after_failed_claim(),
            )
        }) {
            debug_fatal!(
                "ClaimAccount {tx_digest} of {} {fault} (status: {:?})",
                tx.sender(),
                effects.status()
            );
        }

        // Judged before the fork-injecting fail point below, so that only the
        // effects diverge under it.
        let attestation_record = attestation_record(
            attestation,
            &outcome,
            &effects,
            tx.gas_price(),
            protocol_config,
        );

        fail_point_if!("cp_execution_nondeterminism", || {
            #[cfg(msim)]
            self.create_fail_state(transaction, epoch_store, &mut effects);
        });

        let elapsed = prepare_transaction_start_time.elapsed().as_micros() as f64;
        if elapsed > 0.0 {
            self.metrics
                .prepare_cert_gas_latency_ratio
                .observe(effects.gas_cost_summary().computation_cost as f64 / elapsed);
        }

        let read_objects = tracking_store.into_read_objects();

        Ok((
            inner_temp_store,
            effects,
            execution_error.err(),
            read_objects,
            attestation_record,
        ))
    }

    pub fn prepare_transaction_for_benchmark(
        &self,
        transaction: &VerifiedExecutableTransaction,
        input_objects: InputObjects,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<(
        InnerTemporaryStore,
        TransactionEffects,
        Option<ExecutionError>,
    )> {
        let lock = RwLock::new(epoch_store.epoch());
        let execution_guard = lock.try_read().unwrap();

        self.execute_transaction(
            &execution_guard,
            transaction,
            input_objects,
            vec![],
            &AttestationSource::Unattested,
            epoch_store,
        )
        .map(|(inner_temp_store, effects, execution_error, _, _)| {
            (inner_temp_store, effects, execution_error)
        })
    }

    /// Simulate a transaction without committing it.
    ///
    /// `checks` selects the Move VM semantics: `VmChecks::Enabled` runs the
    /// transaction as it would run on chain (a dry run), while
    /// `VmChecks::Disabled` relaxes the checks around entry functions and
    /// argument values (a dev inspect). Both report the per-command return
    /// values in [`SimulateTransactionResult::execution_result`].
    ///
    /// A dry run also checks the sender against the coin deny list, as
    /// admission does, and rejects the transaction with
    /// [`UserInputError::AddressDeniedForCoin`] or
    /// [`UserInputError::CoinTypeGlobalPause`]; a dev inspect skips that check.
    ///
    /// Under either `checks`, the simulation fills in whatever gas the
    /// transaction leaves unset, so that a caller with no gas to declare can
    /// leave all of it out: no gas payment mints a mock gas coin, whose ID is
    /// reported back in [`SimulateTransactionResult::mock_gas_id`]; a zero gas
    /// price becomes the epoch's reference gas price; and a zero gas budget
    /// becomes as much as the gas coins can back, up to
    /// [`max_tx_gas`](iota_protocol_config::ProtocolConfig::max_tx_gas).
    /// Anything the transaction does declare is metered as given, so a dry run
    /// still rejects the gas a validator would.
    ///
    /// Under either `checks`, the packages the transaction publishes are run
    /// through the bytecode verifier with this node's signing-time limits, so a
    /// package that signing would reject with
    /// [`UserInputError::PackageVerificationTimedout`] is rejected here too.
    ///
    /// Whatever the budget resolves to, the gas coins have to cover it, since
    /// execution reserves the whole budget from them before running any command
    /// and refunds it afterwards. A caller leaving the budget at zero to have
    /// the cost estimated therefore gets an estimate whatever its coins hold,
    /// but the reserved budget is off limits for the duration of the
    /// programmable transaction: a transaction that also pays out of its gas
    /// coin has to declare a budget leaving room for that, exactly as it would
    /// on chain. A balance too small to declare the minimum budget at all is
    /// rejected with [`UserInputError::GasBalanceTooLow`].
    pub fn simulate_transaction(
        &self,
        transaction: Transaction,
        checks: VmChecks,
    ) -> IotaResult<SimulateTransactionResult> {
        let epoch_store = self.load_epoch_store_one_call_per_task();
        self.simulate_transaction_in_epoch(&epoch_store, transaction, checks)
    }

    /// Same as [`AuthorityState::simulate_transaction`], for callers that
    /// already hold an epoch store.
    ///
    /// Callers that derive gas parameters from an epoch, or resolve types
    /// against its executor once the simulation returns, should pass that same
    /// epoch store here so the whole operation observes one epoch.
    ///
    /// Nothing here checks that `epoch_store` is the current one — pinning a
    /// superseded epoch is the point, and is what
    /// [`AuthorityState::simulate_transaction`] does for the span of its own
    /// call. Keeping one across an unbounded period is the caller's problem:
    /// the simulation would run against that epoch's protocol config,
    /// executor, and reference gas price.
    #[instrument("simulate_tx", level = "trace", skip_all)]
    pub fn simulate_transaction_in_epoch(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        transaction: Transaction,
        checks: VmChecks,
    ) -> IotaResult<SimulateTransactionResult> {
        if !self.is_fullnode(epoch_store) {
            return Err(IotaError::UnsupportedFeature {
                error: "simulate is only supported on fullnodes".to_string(),
            });
        }

        self.simulate_transaction_inner(epoch_store, transaction, checks)
    }

    /// Same as [`AuthorityState::simulate_transaction`], but runs on a
    /// validator too. Only the single-node benchmark, which has no fullnode
    /// to run against, needs this.
    pub fn simulate_transaction_for_benchmark(
        &self,
        transaction: Transaction,
        checks: VmChecks,
    ) -> IotaResult<SimulateTransactionResult> {
        let epoch_store = self.load_epoch_store_one_call_per_task();
        self.simulate_transaction_inner(&epoch_store, transaction, checks)
    }

    #[instrument(level = "trace", skip_all)]
    fn simulate_transaction_inner(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        mut transaction: Transaction,
        checks: VmChecks,
    ) -> IotaResult<SimulateTransactionResult> {
        // A missing gas payment is allowed here, since we may create a mock gas
        // object below.
        iota_transaction_checks::check_user_transaction_validity(
            &transaction,
            epoch_store.protocol_config(),
        )?;

        let input_object_kinds = transaction.input_objects()?;
        let receiving_object_refs = transaction.receiving_objects();

        // Since we need to simulate a validator signing the transaction, the first step
        // is to check if some transaction elements are denied.
        iota_transaction_checks::deny::check_transaction_for_validation(
            &transaction,
            &[],
            &input_object_kinds,
            &receiving_object_refs,
            &self.config.transaction_deny_config,
            self.get_backing_package_store().as_ref(),
        )?;
        self.check_claimed_address_not_in_store(&transaction)?;

        // Load input and receiving objects
        let (mut input_objects, receiving_objects) = self.input_loader.read_objects_for_signing(
            // We don't want to cache this transaction since it's a simulation.
            None,
            &input_object_kinds,
            &receiving_object_refs,
            epoch_store.epoch(),
        )?;

        // The transaction dependency is evaluated when its effects are here,
        // and assumed to have succeeded otherwise, so a dependent can be
        // simulated before its dependency executes.
        if let Some(dependency) = transaction.transaction_dependency() {
            let succeeded = self
                .get_transaction_cache_reader()
                .try_get_executed_effects(&dependency)?
                .is_none_or(|effects| effects.status().is_success());
            input_objects.set_transaction_dependency(TransactionDependencyReadResult {
                digest: dependency,
                succeeded,
            });
        }

        // Create a mock gas object if one was not provided
        let mock_gas_id = if transaction.gas().is_empty() {
            let mock_gas_object = mock_simulation_gas_coin(transaction.gas_data().owner);
            let mock_gas_object_ref = mock_gas_object.object_ref();
            transaction.gas_data_mut().objects = vec![mock_gas_object_ref];
            input_objects.push(ObjectReadResult::new_from_gas_object(&mock_gas_object));
            Some(mock_gas_object.id())
        } else {
            None
        };

        let protocol_config = epoch_store.protocol_config();

        iota_types::gas::fill_in_unset_simulation_gas(
            &mut transaction,
            &input_objects,
            epoch_store.reference_gas_price(),
            protocol_config,
        );

        // `MoveAuthenticator`s are not supported in simulation, so we set the
        // `authenticator_gas_budget` to 0.
        let authenticator_gas_budget = 0;

        let (gas_status, checked_input_objects) = iota_transaction_checks::check_transaction_input(
            protocol_config,
            epoch_store.reference_gas_price(),
            &transaction,
            input_objects,
            &receiving_objects,
            &self.metrics.bytecode_verifier_metrics,
            VerifierLimitsSource::NodeConfig(&self.config.verifier_signing_config),
            authenticator_gas_budget,
            false,
            InputCheckRules::from(checks),
        )?;

        // Admission checks the sender against the coin deny list, and execution
        // does not check the sender against the coins among the inputs, so a
        // dry run makes the same check as admission. A dev inspect skips this
        // check along with the input checks of `InputCheckRules::RELAXED_UNSAFE`.
        if checks.enabled() {
            check_coin_deny_list_v1(
                transaction.sender(),
                checked_input_objects.inner(),
                &receiving_objects,
                &Vec::new(),
                &self.get_object_store(),
            )?;
        }

        // Create a new executor for the simulation
        let executor = iota_execution::executor(
            protocol_config,
            true, // silent
            None,
        )
        .expect("Creating an executor should not fail here");

        // Execute the simulation
        let (kind, signer, gas_data) = transaction.execution_parts();
        let (inner_temp_store, _, effects, execution_result) = executor.dev_inspect_transaction(
            self.get_backing_store().as_ref(),
            protocol_config,
            self.metrics.limits_metrics.clone(),
            false, // expensive_checks
            self.config.certificate_deny_config.certificate_deny_set(),
            epoch_store.get_chain_identifier(),
            &epoch_store.epoch_start_config().epoch_data().epoch_id(),
            epoch_store
                .epoch_start_config()
                .epoch_data()
                .epoch_start_timestamp(),
            checked_input_objects,
            gas_data,
            gas_status,
            kind,
            signer,
            transaction.digest(),
            checks.disabled(),
            &mut None,
        );

        let mut input_objects = inner_temp_store.input_objects;
        iota_types::storage::extend_input_objects_with_loaded_runtime_objects(
            &mut input_objects,
            &effects,
            &inner_temp_store.loaded_runtime_objects,
            self.get_backing_store().as_object_store(),
        );

        Ok(SimulateTransactionResult {
            input_objects,
            output_objects: inner_temp_store.written,
            events: effects.events_digest().map(|_| inner_temp_store.events),
            effects,
            execution_result,
            suggested_gas_price: self
                .congestion_tracker
                .get_prediction_suggested_gas_price(&transaction),
            mock_gas_id,
            gas_data: transaction.gas_data().clone(),
        })
    }

    // Only used for testing because of how epoch store is loaded.
    pub fn reference_gas_price_for_testing(&self) -> Result<u64, anyhow::Error> {
        let epoch_store = self.epoch_store_for_testing();
        Ok(epoch_store.reference_gas_price())
    }

    #[instrument(level = "trace", skip_all)]
    pub fn try_is_tx_already_executed(&self, digest: &TransactionDigest) -> IotaResult<bool> {
        self.get_transaction_cache_reader()
            .try_is_tx_already_executed(digest)
    }

    /// Non-fallible version of `try_is_tx_already_executed`.
    pub fn is_tx_already_executed(&self, digest: &TransactionDigest) -> bool {
        self.try_is_tx_already_executed(digest)
            .expect("storage access failed")
    }

    #[cfg(msim)]
    fn create_fail_state(
        &self,
        transaction: &VerifiedExecutableTransaction,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        effects: &mut TransactionEffects,
    ) {
        use std::cell::RefCell;

        use iota_types::effects::TransactionEffectsAPIForTesting;
        thread_local! {
            static FAIL_STATE: RefCell<(u64, HashSet<AuthorityName>)> = RefCell::new((0, HashSet::new()));
        }
        if !transaction.data().transaction().is_system_tx() {
            let committee = epoch_store.committee();
            let cur_stake = (**committee).weight(&self.name);
            if cur_stake > 0 {
                FAIL_STATE.with_borrow_mut(|fail_state| {
                    // let (&mut failing_stake, &mut failing_validators) = fail_state;
                    if fail_state.0 < committee.validity_threshold() {
                        fail_state.0 += cur_stake;
                        fail_state.1.insert(self.name);
                    }

                    if fail_state.1.contains(&self.name) {
                        info!("cp_exec failing tx");
                        effects.gas_cost_summary_mut_for_testing().computation_cost += 1;
                    }
                });
            }
        }
    }

    pub fn unixtime_now_ms() -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis();
        u64::try_from(now).expect("Travelling in time machine")
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn handle_transaction_info_request(
        &self,
        request: TransactionInfoRequest,
    ) -> IotaResult<TransactionInfoResponse> {
        let epoch_store = self.load_epoch_store_one_call_per_task();
        let (transaction, status) = self
            .get_transaction_status(&request.transaction_digest, &epoch_store)?
            .ok_or(IotaError::TransactionNotFound {
                digest: request.transaction_digest,
            })?;
        Ok(TransactionInfoResponse {
            transaction,
            status,
        })
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn handle_object_info_request(
        &self,
        request: ObjectInfoRequest,
    ) -> IotaResult<ObjectInfoResponse> {
        let epoch_store = self.load_epoch_store_one_call_per_task();

        let requested_object_seq = match request.request_kind {
            ObjectInfoRequestKind::LatestObjectInfo => {
                self.try_get_object_or_tombstone(request.object_id)?
                    .ok_or_else(|| {
                        IotaError::from(UserInputError::ObjectNotFound {
                            object_id: request.object_id,
                            version: None,
                        })
                    })?
                    .version
            }
            ObjectInfoRequestKind::PastObjectInfoDebug(seq) => seq,
        };

        // A `PastObjectInfoDebug` request names an older version, which may
        // have been moved out of the live table.
        let object = self
            .get_object_with_historic_fallback(&ObjectKey(request.object_id, requested_object_seq))?
            .ok_or_else(|| {
                IotaError::from(UserInputError::ObjectNotFound {
                    object_id: request.object_id,
                    version: Some(requested_object_seq),
                })
            })?;

        let layout = if let (LayoutGenerationOption::Generate, Some(move_obj)) =
            (request.generate_layout, object.data.as_opt_struct())
        {
            Some(into_struct_layout(
                epoch_store
                    .executor()
                    .type_layout_resolver(Box::new(self.get_backing_package_store().as_ref()))
                    .get_annotated_layout(move_obj.struct_tag())?,
            )?)
        } else {
            None
        };

        let lock = if !object.is_address_owned() {
            // Only address owned objects have locks.
            None
        } else {
            self.get_transaction_lock(&object.object_ref(), &epoch_store)?
                .map(|s| s.into_inner())
        };

        Ok(ObjectInfoResponse {
            object,
            layout,
            lock_for_debugging: lock,
        })
    }

    #[instrument(level = "trace", skip_all)]
    pub fn handle_checkpoint_request(
        &self,
        request: &CheckpointRequest,
    ) -> IotaResult<CheckpointResponse> {
        let summary = if request.certified {
            let summary = match request.sequence_number {
                Some(seq) => self
                    .checkpoint_store
                    .get_checkpoint_by_sequence_number(seq)?,
                None => self.checkpoint_store.get_latest_certified_checkpoint()?,
            }
            .map(|v| v.into_inner());
            summary.map(CheckpointSummaryResponse::Certified)
        } else {
            let summary = match request.sequence_number {
                Some(seq) => self.checkpoint_store.get_locally_computed_checkpoint(seq)?,
                None => self
                    .checkpoint_store
                    .get_latest_locally_computed_checkpoint()?,
            };
            summary.map(CheckpointSummaryResponse::Pending)
        };
        let contents = match &summary {
            Some(s) => self
                .checkpoint_store
                .get_checkpoint_contents(&s.contents_digest())?,
            None => None,
        };
        Ok(CheckpointResponse {
            checkpoint: summary,
            contents,
        })
    }

    fn check_protocol_version(
        supported_protocol_versions: SupportedProtocolVersions,
        current_version: ProtocolVersion,
    ) {
        info!("current protocol version is now {:?}", current_version);
        info!("supported versions are: {:?}", supported_protocol_versions);
        if !supported_protocol_versions.is_version_supported(current_version) {
            let msg = format!(
                "Unsupported protocol version. The network is at {current_version:?}, but this IotaNode only supports: {supported_protocol_versions:?}. Shutting down.",
            );

            error!("{}", msg);
            eprintln!("{msg}");

            #[cfg(not(msim))]
            std::process::exit(1);

            #[cfg(msim)]
            iota_simulator::task::shutdown_current_node();
        }
    }

    #[expect(clippy::disallowed_methods)] // allow unbounded_channel()
    pub async fn new(
        name: AuthorityName,
        secret: StableSyncAuthoritySigner,
        supported_protocol_versions: SupportedProtocolVersions,
        store: Arc<AuthorityStore>,
        execution_cache_trait_pointers: ExecutionCacheTraitPointers,
        epoch_store: Arc<AuthorityPerEpochStore>,
        committee_store: Arc<CommitteeStore>,
        rpc_indexes_store: Option<Arc<RpcIndexesStore>>,
        checkpoint_store: Arc<CheckpointStore>,
        prometheus_registry: &Registry,
        config: NodeConfig,
        validator_tx_finalizer: Option<Arc<ValidatorTxFinalizer<NetworkAuthorityClient>>>,
        chain_identifier: ChainIdentifier,
        policy_config: Option<PolicyConfig>,
        epoch_end_db_snapshots: Option<EpochEndDbSnapshotHandle>,
    ) -> Arc<Self> {
        Self::check_protocol_version(supported_protocol_versions, epoch_store.protocol_version());

        // Read by the quarantine flush and the execution watcher; the next
        // epoch's store inherits it.
        epoch_store.set_effects_store(
            execution_cache_trait_pointers
                .transaction_cache_reader
                .clone(),
        );

        let metrics = Arc::new(AuthorityMetrics::new(prometheus_registry));
        let (tx_ready_transactions, rx_ready_transactions) = unbounded_channel();
        let execution_scheduler = Arc::new(ExecutionSchedulerWrapper::new(
            execution_cache_trait_pointers.object_cache_reader.clone(),
            execution_cache_trait_pointers
                .transaction_cache_reader
                .clone(),
            tx_ready_transactions,
            &epoch_store,
            metrics.clone(),
        ));
        let (tx_execution_shutdown, rx_execution_shutdown) = oneshot::channel();

        let authority_per_epoch_pruner = AuthorityPerEpochStorePruner::new(
            epoch_store.get_parent_path(),
            config
                .authority_store_pruning_config
                .num_latest_epoch_dbs_to_retain,
        )
        .await;
        let object_retention = Arc::new(ObjectRetention::new(
            checkpoint_store
                .get_highest_executed_checkpoint_seq_number()
                .ok()
                .flatten()
                .unwrap_or_default(),
        ));
        if let Some(indexes) = &rpc_indexes_store {
            indexes.set_object_retention(object_retention.clone());
        }
        let num_epochs_to_retain = config.authority_store_pruning_config.num_epochs_to_retain;
        if epoch_store.committee().authority_exists(&name)
            && num_epochs_to_retain > 0
            && num_epochs_to_retain < u64::MAX
        {
            warn!(
                num_epochs_to_retain,
                "this validator retains superseded object versions it does not serve, which \
                 grows its database; lowering the retention later expires every epoch they \
                 span at once, at the next start. Set 0 to retain none beyond the current epoch."
            );
        }
        if let Some(delay_days) = config
            .authority_store_pruning_config
            .periodic_compaction_threshold_days
        {
            store.perpetual_tables.spawn_periodic_compaction(delay_days);
        }
        let input_loader =
            TransactionInputLoader::new(execution_cache_trait_pointers.object_cache_reader.clone());
        let epoch = epoch_store.epoch();
        let (historic_bucket_expiry, expiry_epochs) = watch::channel(epoch);
        let rgp = epoch_store.reference_gas_price();
        let traffic_controller_metrics =
            Arc::new(TrafficControllerMetrics::new(prometheus_registry));
        let traffic_controller = policy_config.map(|policy_config| {
            Arc::new(TrafficController::init(
                policy_config,
                traffic_controller_metrics,
            ))
        });
        let attestation_semaphore =
            AttestationSemaphore::new(&config.authority_overload_config, &metrics);
        let state = Arc::new_cyclic(|this| AuthorityState {
            this: this.clone(),
            name,
            secret,
            execution_lock: RwLock::new(epoch),
            epoch_store: ArcSwap::new(epoch_store.clone()),
            input_loader,
            execution_cache_trait_pointers,
            rpc_indexes_store,
            historic_objects: store.get_historic_objects().clone(),
            historic_ledger: store.get_historic_ledger().clone(),
            checkpoint_store,
            committee_store,
            execution_scheduler,
            tx_execution_shutdown: Mutex::new(Some(tx_execution_shutdown)),
            metrics,
            authority_per_epoch_pruner,
            object_retention,
            config,
            overload_info: AuthorityOverloadInfo::default(),
            attestation_semaphore,
            validator_tx_finalizer,
            chain_identifier,
            congestion_tracker: Arc::new(CongestionTracker::new(rgp)),
            traffic_controller,
            epoch_end_db_snapshots,
            historic_bucket_expiry,
            historic_bucket_work_stopped: Arc::new(AtomicBool::new(false)),
        });
        // An expiry cut short by a crash may not have recorded what it
        // dropped.
        Self::record_pruned_checkpoints(&state.historic_ledger, &state.checkpoint_store);

        let expiry = Self::expire_historic_buckets_in_background(
            Arc::downgrade(&state),
            expiry_epochs,
            state.object_retention.released(),
        );
        spawn_monitored_task!(expiry);

        // Start a task to execute ready transactions.
        let authority_state = Arc::downgrade(&state);
        spawn_monitored_task!(execution_process(
            authority_state,
            rx_ready_transactions,
            rx_execution_shutdown,
        ));

        state
    }

    pub fn epoch_db_pruner(&self) -> &AuthorityPerEpochStorePruner {
        &self.authority_per_epoch_pruner
    }

    /// Superseded object versions, bucketed by epoch.
    pub fn get_historic_objects(&self) -> &Arc<HistoricObjects> {
        &self.historic_objects
    }

    /// Executed transactions keyed by checkpoint, bucketed by epoch.
    pub fn get_historic_ledger(&self) -> &Arc<HistoricLedger> {
        &self.historic_ledger
    }

    // TODO: Consolidate our traits to reduce the number of methods here.
    pub fn get_object_cache_reader(&self) -> &Arc<dyn ObjectCacheRead> {
        &self.execution_cache_trait_pointers.object_cache_reader
    }

    pub fn get_transaction_cache_reader(&self) -> &Arc<dyn TransactionCacheRead> {
        &self.execution_cache_trait_pointers.transaction_cache_reader
    }

    pub fn get_cache_writer(&self) -> &Arc<dyn ExecutionCacheWrite> {
        &self.execution_cache_trait_pointers.cache_writer
    }

    pub fn get_backing_store(&self) -> &Arc<dyn BackingStore + Send + Sync> {
        &self.execution_cache_trait_pointers.backing_store
    }

    pub fn get_backing_package_store(&self) -> &Arc<dyn BackingPackageStore + Send + Sync> {
        &self.execution_cache_trait_pointers.backing_package_store
    }

    pub fn get_object_store(&self) -> &Arc<dyn ObjectStore + Send + Sync> {
        &self.execution_cache_trait_pointers.object_store
    }

    pub fn get_reconfig_api(&self) -> &Arc<dyn ExecutionCacheReconfigAPI> {
        &self.execution_cache_trait_pointers.reconfig_api
    }

    pub fn get_global_state_hash_store(&self) -> &Arc<dyn GlobalStateHashStore> {
        &self.execution_cache_trait_pointers.global_state_hash_store
    }

    pub fn get_checkpoint_cache(&self) -> &Arc<dyn CheckpointCache> {
        &self.execution_cache_trait_pointers.checkpoint_cache
    }

    pub fn get_state_sync_store(&self) -> &Arc<dyn StateSyncAPI> {
        &self.execution_cache_trait_pointers.state_sync_store
    }

    pub fn get_cache_commit(&self) -> &Arc<dyn ExecutionCacheCommit> {
        &self.execution_cache_trait_pointers.cache_commit
    }

    pub fn database_for_testing(&self) -> Arc<AuthorityStore> {
        self.execution_cache_trait_pointers
            .testing_api
            .database_for_testing()
    }

    /// Drops the committed versions of `id` the execution cache holds in
    /// memory, so the next read of a committed version goes to the database.
    #[cfg(test)]
    pub fn evict_committed_object_for_testing(&self, id: &ObjectId) {
        self.execution_cache_trait_pointers
            .testing_api
            .evict_committed_object_for_testing(id)
    }

    /// Drops the execution cache's copies of committed data, so that reads
    /// issued afterwards answer from the store.
    pub fn clear_execution_caches_for_testing(&self) {
        self.execution_cache_trait_pointers
            .testing_api
            .clear_caches_for_testing()
    }

    /// The executed transactions whose outputs are not committed yet.
    #[cfg(test)]
    pub fn uncommitted_transactions_for_testing(&self) -> Vec<TransactionDigest> {
        self.execution_cache_trait_pointers
            .testing_api
            .uncommitted_transactions_for_testing()
    }

    pub fn execution_scheduler(&self) -> &Arc<ExecutionSchedulerWrapper> {
        &self.execution_scheduler
    }

    /// Whether this authority runs the `ExecutionScheduler` rather than the
    /// `TransactionManager`.
    pub fn uses_execution_scheduler(&self) -> bool {
        self.execution_scheduler.uses_execution_scheduler()
    }

    /// Attempts to acquire execution lock for an executable transaction.
    /// Returns the lock if the transaction is matching current executed epoch
    /// Returns None otherwise
    pub fn execution_lock_for_executable_transaction(
        &self,
        transaction: &VerifiedExecutableTransaction,
    ) -> IotaResult<ExecutionLockReadGuard<'_>> {
        let lock = self
            .execution_lock
            .try_read()
            .map_err(|_| IotaError::ValidatorHaltedAtEpochEnd)?;
        if *lock == transaction.auth_sig().epoch() {
            Ok(lock)
        } else {
            Err(IotaError::WrongEpoch {
                expected_epoch: *lock,
                actual_epoch: transaction.auth_sig().epoch(),
            })
        }
    }

    /// Acquires the execution lock for the duration of a transaction signing
    /// request. This prevents reconfiguration from starting until we are
    /// finished handling the signing request. Otherwise, in-memory lock
    /// state could be cleared (by `ObjectLocks::clear_cached_locks`)
    /// while we are attempting to acquire locks for the transaction.
    ///
    /// # Errors
    ///
    /// Returns `ValidatorHaltedAtEpochEnd` if the node is changing epoch, or
    /// if `epoch_store` is not the epoch the node is executing.
    pub fn execution_lock_for_signing(
        &self,
        epoch_store: &AuthorityPerEpochStore,
    ) -> IotaResult<ExecutionLockReadGuard<'_>> {
        let lock = self
            .execution_lock
            .try_read()
            .map_err(|_| IotaError::ValidatorHaltedAtEpochEnd)?;
        if *lock == epoch_store.epoch() {
            Ok(lock)
        } else {
            Err(IotaError::ValidatorHaltedAtEpochEnd)
        }
    }

    pub async fn execution_lock_for_reconfiguration(&self) -> ExecutionLockWriteGuard<'_> {
        self.execution_lock.write().await
    }

    /// Reports a mirror that diverged from the object at the epoch boundary,
    /// where the two must agree. Reporting is the remedy: reconfiguration
    /// re-seeds the mirror from the object, so failing here would only pin
    /// the node to the diverged state. A missing object is fatal instead.
    /// Objects cannot be deleted, so the local store lost it and there is
    /// nothing to re-seed from. Nodes outside the closing committee are
    /// exempt. So is an epoch this node's consensus did not close. A
    /// checkpoint catch-up leaves the mirror legitimately behind until the
    /// re-seed.
    pub(crate) fn check_transaction_deny_rules_consistency(
        &self,
        cur_epoch_store: &AuthorityPerEpochStore,
        epoch_start_configuration: &EpochStartConfiguration,
    ) {
        if self.is_fullnode(cur_epoch_store) {
            return;
        }
        let Some(walked_deny_rules) = epoch_start_configuration.transaction_deny_rules_state()
        else {
            if cur_epoch_store
                .epoch_start_config()
                .transaction_deny_rules_obj_initial_shared_version()
                .is_some()
            {
                fatal!(
                    "TransactionDenyRules object existed in epoch {} but is missing from the \
                     state walked for the next epoch — the local store is corrupted; restore or \
                     state-sync before rejoining",
                    cur_epoch_store.epoch(),
                );
            }
            return;
        };
        // RejectAllTx proves this node's consensus processed every commit of
        // the epoch, so the mirror is complete. Otherwise the tail came from
        // synced checkpoints and the mirror's lag carries no signal.
        if cur_epoch_store
            .get_reconfig_state_read_lock_guard()
            .should_accept_tx()
        {
            info!(
                "skipping the deny-rule mirror comparison: consensus did not close epoch {} on \
                 this node",
                cur_epoch_store.epoch(),
            );
            return;
        }
        let mirrored_deny_rules = cur_epoch_store.get_mirrored_transaction_deny_rules();
        if *walked_deny_rules != *mirrored_deny_rules {
            debug_fatal!(
                "TransactionDenyRules object diverged from the mirrored state at the end of \
                 epoch {}; continuing from the object (walked: {walked_deny_rules:?}, mirrored: \
                 {mirrored_deny_rules:?})",
                cur_epoch_store.epoch(),
            );
            cur_epoch_store.metrics.deny_rule_mirror_divergence.set(1);
        }
    }

    /// Reports a `TransactionDenyRulesUpdate` whose execution failed — an
    /// invariant violation, the update is built to exclude every expected
    /// failure. The object misses the delta until the epoch boundary re-seeds
    /// the mirror. Identification is by kind, so the report needs no tracking
    /// state and holds across restarts and replays.
    ///
    /// `expected_effects_digest` is `Some` when these effects were handed to
    /// this node with the transaction, which is the case while executing a
    /// certified checkpoint: the failure is then part of agreed history, so it
    /// is reported without asserting. Effects the node derived itself assert,
    /// because only then is the broken invariant its own.
    pub(crate) fn report_failed_deny_rule_update_execution(
        &self,
        transaction: &VerifiedExecutableTransaction,
        effects: &TransactionEffects,
        expected_effects_digest: Option<TransactionEffectsDigest>,
        epoch_store: &AuthorityPerEpochStore,
    ) {
        if !matches!(
            transaction.transaction().kind(),
            TransactionKind::TransactionDenyRulesUpdate(_)
        ) || effects.status().is_success()
        {
            return;
        }
        epoch_store
            .metrics
            .deny_rule_update_execution_failures
            .inc();
        if expected_effects_digest.is_some() {
            error!(
                digest = ?transaction.digest(),
                status = ?effects.status(),
                "TransactionDenyRulesUpdate failed execution; the object misses its delta until \
                 the epoch boundary re-seeds the mirror"
            );
            return;
        }
        debug_fatal!(
            "TransactionDenyRulesUpdate failed execution; the object misses its delta until the \
             epoch boundary re-seeds the mirror (digest: {:?}, status: {:?})",
            transaction.digest(),
            effects.status(),
        );
    }

    #[instrument(level = "error", skip_all)]
    pub async fn reconfigure(
        &self,
        cur_epoch_store: &AuthorityPerEpochStore,
        supported_protocol_versions: SupportedProtocolVersions,
        new_committee: Committee,
        epoch_start_configuration: EpochStartConfiguration,
        state_hasher: Arc<GlobalStateHasher>,
        expensive_safety_check_config: &ExpensiveSafetyCheckConfig,
        epoch_supply_change: i64,
        epoch_last_checkpoint: CheckpointSequenceNumber,
    ) -> IotaResult<Arc<AuthorityPerEpochStore>> {
        Self::check_protocol_version(
            supported_protocol_versions,
            epoch_start_configuration
                .epoch_start_state()
                .protocol_version(),
        );
        self.committee_store.insert_new_committee(&new_committee)?;

        // Wait until no transactions are being executed.
        let mut execution_lock = self.execution_lock_for_reconfiguration().await;
        // Not before the lock: a transaction of the old epoch counts its
        // attestation verdict while it holds the lock for reading.
        self.metrics.reset_on_reconfigure();

        // Terminate all epoch-specific tasks (those started with within_alive_epoch).
        cur_epoch_store.epoch_terminated().await;

        let highest_locally_built_checkpoint_seq = self
            .checkpoint_store
            .get_latest_locally_computed_checkpoint()?
            .map(|c| c.sequence_number())
            .unwrap_or(0);

        assert!(
            epoch_last_checkpoint >= highest_locally_built_checkpoint_seq,
            "expected {epoch_last_checkpoint} >= {highest_locally_built_checkpoint_seq}"
        );

        // Safe to reconfigure now. No transactions are being executed,
        // and no epoch-specific tasks are running.

        // TODO: revert_uncommitted_epoch_transactions will soon be unnecessary -
        // clear_state_end_of_epoch() can simply drop all uncommitted transactions
        self.revert_uncommitted_epoch_transactions(cur_epoch_store)
            .await?;
        self.get_reconfig_api()
            .clear_state_end_of_epoch(&execution_lock);
        self.check_system_consistency(
            cur_epoch_store,
            state_hasher,
            expensive_safety_check_config,
            epoch_supply_change,
        )?;
        self.check_transaction_deny_rules_consistency(cur_epoch_store, &epoch_start_configuration);

        self.get_reconfig_api()
            .try_set_epoch_start_configuration(&epoch_start_configuration)?;
        self.hand_over_epoch_end_db_snapshot(cur_epoch_store.epoch())
            .await;

        let new_epoch = new_committee.epoch;
        self.open_historic_buckets(new_epoch)?;
        let new_epoch_store = self
            .reopen_epoch_db(
                cur_epoch_store,
                new_committee,
                epoch_start_configuration,
                expensive_safety_check_config,
                epoch_last_checkpoint,
            )
            .await?;
        assert_eq!(new_epoch_store.epoch(), new_epoch);
        match self.execution_scheduler.as_ref() {
            ExecutionSchedulerWrapper::ExecutionScheduler(_) => {}
            ExecutionSchedulerWrapper::TransactionManager(tm) => {
                tm.reconfigure(new_epoch);
            }
        }
        *execution_lock = new_epoch;
        // Not before the lock reads the new epoch: `try_execute_immediately`
        // reads a receiving object's marker before it takes the lock.
        if let Err(err) = self
            .get_reconfig_api()
            .expire_epoch_markers(new_epoch, &execution_lock)
        {
            error!("Failed to expire the epoch marker buckets: {err:?}");
        }
        // The other histories expire in the background, so that execution
        // resumes without waiting for their deletions.
        self.historic_bucket_expiry.send_replace(new_epoch);
        // drop execution_lock after epoch store was updated
        // see also assert in AuthorityState::process_transaction
        // on the epoch store and execution lock epoch match
        Ok(new_epoch_store)
    }

    /// Opens `new_epoch`'s bucket in each per-epoch history, while execution
    /// is stopped.
    ///
    /// # Errors
    ///
    /// Fails if a history cannot create its bucket for `new_epoch`.
    fn open_historic_buckets(&self, new_epoch: EpochId) -> IotaResult<()> {
        self.historic_objects.ensure(new_epoch)?;
        self.historic_ledger.ensure(new_epoch)?;
        self.checkpoint_store
            .historic_checkpoints
            .ensure(new_epoch)?;
        // Not fatal: checkpoint ingest also creates this bucket on demand.
        if let Some(indexes) = &self.rpc_indexes_store {
            if let Err(err) = indexes.ensure_history_bucket_exists(new_epoch) {
                error!("Failed to open the RPC index history bucket of {new_epoch}: {err:?}");
            }
        }
        Ok(())
    }

    /// Opens `new_epoch`'s buckets and expires the ones outside their
    /// retention, as an epoch change and the expiry task that follows it do.
    #[cfg(test)]
    async fn advance_historic_buckets(&self, new_epoch: EpochId) -> IotaResult<()> {
        self.open_historic_buckets(new_epoch)?;
        self.expire_historic_buckets(new_epoch).await;
        Ok(())
    }

    /// Expires the buckets of every per-epoch history, the RPC index history
    /// included, that fell outside their configured retention as counted from
    /// `current_epoch`. A historic-object bucket from the epoch of a
    /// checkpoint a [`Self::retain_objects`] guard still holds on is kept.
    /// Returns whether such a guard kept a bucket that would otherwise have
    /// expired.
    ///
    /// Errors are logged: an unfinished expiry is retried by the next one, or
    /// at the next open.
    async fn expire_historic_buckets(&self, current_epoch: EpochId) -> bool {
        // Both count the epochs kept below the current one, as `prune` does.
        // `None` turns retention off.
        let pruning_config = &self.config.authority_store_pruning_config;
        let configured_objects_to_retain = pruning_config.num_epochs_to_retain();
        let objects_to_retain = configured_objects_to_retain.map(|epochs| {
            self.oldest_epoch_retained_for_object_reads()
                .map_or(epochs, |epoch| {
                    epochs.max(current_epoch.saturating_sub(epoch))
                })
        });
        let held_back = objects_to_retain != configured_objects_to_retain;
        let checkpoints_to_retain = pruning_config.num_epochs_to_retain_for_checkpoints();

        // Blocks for as long as the deletes and drops take.
        let historic_objects = self.historic_objects.clone();
        let historic_ledger = self.historic_ledger.clone();
        let checkpoint_store = self.checkpoint_store.clone();
        let rpc_indexes_store = self.rpc_indexes_store.clone();
        let stopped = self.historic_bucket_work_stopped.clone();
        let metrics = self.metrics.clone();
        let expired = tokio::task::spawn_blocking(move || {
            // The index first, so it never names a transaction the ledger has
            // dropped, and the checkpoints before the ledger, so a checkpoint
            // is never served without its transactions.
            // Only runs that dropped a bucket: the ones that drop nothing, as at
            // every start, would bury the durations of the ones that do.
            let expire =
                |store: &str, prune: &dyn Fn() -> Result<Option<PrunedBuckets>, String>| {
                    if stopped.load(Ordering::Acquire) {
                        return;
                    }
                    let started = Instant::now();
                    match prune() {
                        Ok(Some(pruned)) => {
                            if pruned.dropped > 0 {
                                metrics
                                    .historic_bucket_expiry_duration
                                    .with_label_values(&[store])
                                    .observe(started.elapsed().as_secs_f64());
                            }
                            metrics
                                .historic_bucket_earliest_retained_epoch
                                .with_label_values(&[store])
                                .set(pruned.earliest_retained as i64);
                        }
                        Ok(None) => {}
                        Err(err) if stopped.load(Ordering::Acquire) => {
                            info!(
                                store,
                                "Stopped expiring historic buckets for a shutdown: {err}"
                            )
                        }
                        Err(err) => error!(store, "Failed to expire historic buckets: {err}"),
                    }
                };
            if let Some(indexes) = &rpc_indexes_store {
                expire("indexes", &|| {
                    indexes.prune(current_epoch).map_err(|e| format!("{e:?}"))
                });
            }
            if let Some(epochs_to_retain) = checkpoints_to_retain {
                // Before each drop, so that no reader is told a checkpoint is
                // available after its contents or transactions are gone.
                let record =
                    || Self::record_pruned_checkpoints(&historic_ledger, &checkpoint_store);
                expire("checkpoints", &|| {
                    checkpoint_store
                        .historic_checkpoints
                        .prune(current_epoch, epochs_to_retain, &record)
                        .map_err(|e| format!("{e:?}"))
                });
                expire("ledger", &|| {
                    historic_ledger
                        .prune(current_epoch, epochs_to_retain, &record)
                        .map_err(|e| format!("{e:?}"))
                });
                // Also when nothing was dropped, after a floor moved without a
                // drop, as after a crash between the two.
                record();
            }
            if let Some(epochs_to_retain) = objects_to_retain {
                expire("objects", &|| {
                    historic_objects
                        .prune(current_epoch, epochs_to_retain)
                        .map_err(|e| format!("{e:?}"))
                });
            }
        })
        .await;
        if let Err(err) = expired {
            error!("The historic bucket expiry task failed: {err:?}");
        }
        held_back
    }

    /// Stops the background expiry and compaction of historic buckets, for a
    /// shutdown: an expiry stops before its next store or its next batch of
    /// tombstones, and a compaction before its next bucket, as the blocking
    /// task holds up the runtime's shutdown. A bucket already being compacted
    /// is finished first, which for a large one can take minutes. What is cut
    /// short is finished at the next start.
    pub fn stop_historic_bucket_work(&self) {
        self.historic_bucket_work_stopped
            .store(true, Ordering::Release);
        self.historic_objects.stop();
    }

    /// How far this node's newest executed checkpoint is behind the local
    /// clock, `None` when nothing is executed yet.
    ///
    /// # Errors
    ///
    /// When the checkpoint store cannot be read.
    fn execution_lag(&self) -> Result<Option<Duration>, TypedStoreError> {
        let Some(executed) = self.checkpoint_store.get_highest_executed_checkpoint()? else {
            return Ok(None);
        };
        let executed_at = UNIX_EPOCH + Duration::from_millis(executed.timestamp_ms);
        Ok(Some(
            SystemTime::now()
                .duration_since(executed_at)
                .unwrap_or_default(),
        ))
    }

    /// Whether this node is still catching up with the network: nothing is
    /// executed yet, or its newest executed checkpoint is more than
    /// [`CATCH_UP_LAG`] old.
    fn is_catching_up(&self) -> bool {
        self.execution_lag()
            .ok()
            .flatten()
            .is_none_or(|lag| lag > CATCH_UP_LAG)
    }

    /// Refuses a submission while this validator's newest executed checkpoint
    /// is more than [`ATTESTATION_MAX_EXECUTION_LAG`] old: its dry run would
    /// read object versions the network has replaced. A validator that has
    /// executed no checkpoint yet is not refused, one that cannot read its
    /// checkpoint store is.
    ///
    /// # Errors
    ///
    /// [`IotaError::ValidatorOverloadedRetryAfter`], so that the client
    /// submits through another validator.
    pub(crate) fn check_execution_lag_for_attestation(&self) -> IotaResult {
        let refuse = match self.execution_lag() {
            Ok(lag) => lag.is_some_and(|lag| lag > ATTESTATION_MAX_EXECUTION_LAG),
            Err(err) => {
                error!(
                    "Failed to read the newest executed checkpoint, refusing the submission: \
                     {err:?}"
                );
                true
            }
        };
        if refuse {
            self.update_overload_metrics("catching_up");
            return Err(IotaError::ValidatorOverloadedRetryAfter {
                retry_after_secs: 10,
            });
        }

        Ok(())
    }

    /// Compacts the buckets of every store's closed epochs that are not
    /// compacted yet, so a lookup that walks the buckets probes each of them
    /// once. Stops before the next bucket once `epochs` announces a new epoch
    /// or its sender is dropped, or `stopped` is set, which leaves the rest
    /// for the next call.
    async fn compact_closed_buckets(
        current_epoch: EpochId,
        historic_objects: Arc<HistoricObjects>,
        historic_ledger: Arc<HistoricLedger>,
        checkpoint_store: Arc<CheckpointStore>,
        rpc_indexes_store: Option<Arc<RpcIndexesStore>>,
        epochs: watch::Receiver<EpochId>,
        stopped: Arc<AtomicBool>,
    ) {
        let compacted = tokio::task::spawn_blocking(move || {
            let stop =
                || stopped.load(Ordering::Acquire) || !matches!(epochs.has_changed(), Ok(false));
            if let Some(indexes) = &rpc_indexes_store {
                // The history backfill writes closed epochs' buckets until it
                // is done; the next pass compacts them.
                if indexes.is_history_backfill_running() {
                    info!("Not compacting the RPC index history while its backfill runs");
                } else if let Err(err) = indexes.compact_closed_buckets(current_epoch, &stop) {
                    error!("Failed to compact the RPC index history: {err:?}");
                }
            }
            if let Err(err) = checkpoint_store
                .historic_checkpoints
                .compact_closed_buckets(current_epoch, &stop)
            {
                error!("Failed to compact historic checkpoint buckets: {err:?}");
            }
            if let Err(err) = historic_ledger.compact_closed_buckets(current_epoch, &stop) {
                error!("Failed to compact historic ledger buckets: {err:?}");
            }
            if let Err(err) = historic_objects.compact_closed_buckets(current_epoch, &stop) {
                error!("Failed to compact historic object buckets: {err:?}");
            }
        })
        .await;
        if let Err(err) = compacted {
            error!("The closed bucket compaction task failed: {err:?}");
        }
    }

    /// Expires the historic buckets for each epoch `epochs` announces,
    /// starting with the one it holds, and again once a retention guard is
    /// dropped after one kept a bucket; then compacts the closed buckets.
    /// Returns once `state` is dropped.
    ///
    /// Compaction waits while a guard keeps a bucket, which may expire at the
    /// next run, and while the node catches up: epochs then close one after
    /// another, the oldest expire soon after, and nothing on the catch-up path
    /// walks the closed buckets. It is retried every
    /// [`COMPACTION_RECHECK_INTERVAL`] until the node has caught up.
    async fn expire_historic_buckets_in_background(
        state: Weak<AuthorityState>,
        mut epochs: watch::Receiver<EpochId>,
        released: Arc<Notify>,
    ) {
        // Logged when it changes, so an operator can see why closed buckets
        // are not compacted.
        let mut compaction_held_back = None;
        loop {
            let epoch = *epochs.borrow_and_update();
            let Some(this) = state.upgrade() else {
                return;
            };
            if this.historic_bucket_work_stopped.load(Ordering::Acquire) {
                return;
            }
            let held_back = this.expire_historic_buckets(epoch).await;
            let catching_up = this.is_catching_up();
            let state = (held_back, catching_up);
            if compaction_held_back != Some(state) {
                match state {
                    (false, false) => info!("Compacting the buckets of closed epochs"),
                    (true, _) => info!(
                        "Not compacting the buckets of closed epochs while a read holds back the \
                         expiry of historic objects"
                    ),
                    (false, true) => info!(
                        lag_s = this.execution_lag().ok().flatten().map(|lag| lag.as_secs()),
                        "Not compacting the buckets of closed epochs while the node catches up: \
                         its newest executed checkpoint is more than {} minutes old",
                        CATCH_UP_LAG.as_secs() / 60
                    ),
                }
                compaction_held_back = Some(state);
            }
            let compaction = (!held_back && !catching_up).then(|| {
                (
                    this.historic_objects.clone(),
                    this.historic_ledger.clone(),
                    this.checkpoint_store.clone(),
                    this.rpc_indexes_store.clone(),
                    this.historic_bucket_work_stopped.clone(),
                )
            });
            drop(this);
            if let Some((
                historic_objects,
                historic_ledger,
                checkpoint_store,
                rpc_indexes_store,
                stopped,
            )) = compaction
            {
                Self::compact_closed_buckets(
                    epoch,
                    historic_objects,
                    historic_ledger,
                    checkpoint_store,
                    rpc_indexes_store,
                    epochs.clone(),
                    stopped,
                )
                .await;
            }
            tokio::select! {
                changed = epochs.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = released.notified(), if held_back => {
                    // Guards come and go with requests, so one expiry per
                    // interval rather than one per dropped guard.
                    tokio::time::sleep(HELD_BACK_EXPIRY_INTERVAL).await;
                }
                () = tokio::time::sleep(COMPACTION_RECHECK_INTERVAL), if catching_up && !held_back => {}
            }
        }
    }

    /// Moves `HighestPruned` up to the last checkpoint below the epochs both
    /// the ledger and the checkpoint history still retain: a checkpoint whose
    /// contents or transactions are gone can no longer be served to state-sync
    /// peers or RPC clients. Either expiry can fail or be cut short without the
    /// other, so this takes whichever floor is higher.
    fn record_pruned_checkpoints(
        historic_ledger: &HistoricLedger,
        checkpoint_store: &CheckpointStore,
    ) {
        let floor = historic_ledger.earliest_retained_epoch().max(
            checkpoint_store
                .historic_checkpoints
                .earliest_retained_epoch(),
        );
        if let Err(err) = checkpoint_store.advance_highest_pruned_checkpoint(floor) {
            error!("Failed to record the pruned checkpoint range: {err:?}");
        }
    }

    /// The oldest epoch whose historic-object bucket a [`Self::retain_objects`]
    /// guard may still read from, `None` when no guard is held.
    fn oldest_epoch_retained_for_object_reads(&self) -> Option<EpochId> {
        let retained = self.object_retention.lowest_retained()?;
        // A retained checkpoint was executed, so its summary is here; without
        // it, nothing is known to be safe to drop.
        match self
            .checkpoint_store
            .get_checkpoint_by_sequence_number(retained)
        {
            Ok(checkpoint) => Some(checkpoint.map_or(0, |checkpoint| checkpoint.epoch())),
            Err(err) => {
                error!(
                    "Failed to read the epoch of retained checkpoint {retained}, keeping \
                     every historic object bucket: {err:?}"
                );
                Some(0)
            }
        }
    }

    /// Advance the epoch store to the next epoch for testing only.
    /// This only manually sets all the places where we have the epoch number.
    /// It doesn't properly reconfigure the node, hence should be only used for
    /// testing.
    pub async fn reconfigure_for_testing(&self) {
        self.reconfigure_for_testing_impl(None).await;
    }

    /// Like [`Self::reconfigure_for_testing`], but the next epoch uses the
    /// given protocol config.
    pub async fn reconfigure_for_testing_with_protocol_config(
        &self,
        protocol_config: ProtocolConfig,
    ) {
        self.reconfigure_for_testing_impl(Some(protocol_config))
            .await;
    }

    async fn reconfigure_for_testing_impl(&self, protocol_config: Option<ProtocolConfig>) {
        let mut execution_lock = self.execution_lock_for_reconfiguration().await;
        let epoch_store = self.epoch_store_for_testing().clone();
        // Default to the epoch store's config, whose override guard may have
        // been dropped. Read it under the lock so config and epoch store are
        // one snapshot.
        let protocol_config =
            protocol_config.unwrap_or_else(|| epoch_store.protocol_config().clone());
        let _guard =
            ProtocolConfig::apply_overrides_for_testing(move |_, _| protocol_config.clone());
        let new_epoch_store = epoch_store.new_at_next_epoch_for_testing(
            self.get_backing_package_store().clone(),
            &self.config.expensive_safety_check_config,
            self.checkpoint_store
                .get_epoch_last_checkpoint(epoch_store.epoch())
                .unwrap()
                .map(|c| c.sequence_number())
                .unwrap_or_default(),
        );
        let new_epoch = new_epoch_store.epoch();
        match self.execution_scheduler.as_ref() {
            ExecutionSchedulerWrapper::ExecutionScheduler(_) => {}
            ExecutionSchedulerWrapper::TransactionManager(tm) => {
                tm.reconfigure(new_epoch);
            }
        }
        self.epoch_store.store(new_epoch_store);
        epoch_store.epoch_terminated().await;
        *execution_lock = new_epoch;
    }

    #[instrument(level = "error", skip_all)]
    fn check_system_consistency(
        &self,
        cur_epoch_store: &AuthorityPerEpochStore,
        state_hasher: Arc<GlobalStateHasher>,
        expensive_safety_check_config: &ExpensiveSafetyCheckConfig,
        epoch_supply_change: i64,
    ) -> IotaResult<()> {
        info!(
            "Performing iota conservation consistency check for epoch {}",
            cur_epoch_store.epoch()
        );

        if cfg!(debug_assertions) {
            cur_epoch_store.check_all_executed_transactions_in_checkpoint();
        }

        self.get_reconfig_api()
            .try_expensive_check_iota_conservation(cur_epoch_store, Some(epoch_supply_change))?;

        // check for root state hash consistency with live object set
        if expensive_safety_check_config.enable_state_consistency_check() {
            info!(
                "Performing state consistency check for epoch {}",
                cur_epoch_store.epoch()
            );
            self.expensive_check_is_consistent_state(state_hasher, cur_epoch_store);
        }

        Ok(())
    }

    fn expensive_check_is_consistent_state(
        &self,
        state_hasher: Arc<GlobalStateHasher>,
        cur_epoch_store: &AuthorityPerEpochStore,
    ) {
        let live_object_set_hash = state_hasher
            .digest_live_object_set()
            .expect("Reading the live object set cannot fail");

        let root_state_hash: ECMHLiveObjectSetDigest = self
            .get_global_state_hash_store()
            .get_root_state_hash_for_epoch(cur_epoch_store.epoch())
            .expect("Retrieving root state hash cannot fail")
            .expect("Root state hash for epoch must exist")
            .1
            .digest()
            .into();

        let is_inconsistent = root_state_hash != live_object_set_hash;
        if is_inconsistent {
            debug_fatal!(
                "Inconsistent state detected: root state hash: {:?}, live object set hash: {:?}",
                root_state_hash,
                live_object_set_hash
            );
        } else {
            info!("State consistency check passed");
        }

        state_hasher.set_inconsistent_state(is_inconsistent);
    }

    pub fn current_epoch_for_testing(&self) -> EpochId {
        self.epoch_store_for_testing().epoch()
    }

    /// Lets the consumer take its database snapshot of the perpetual store as
    /// the epoch ends, when there is one. See
    /// [`EpochEndDbSnapshotHandle::hand_over`].
    #[instrument(level = "error", skip_all)]
    async fn hand_over_epoch_end_db_snapshot(&self, epoch: EpochId) {
        let Some(handle) = &self.epoch_end_db_snapshots else {
            return;
        };
        let _metrics_guard = self
            .metrics
            .epoch_end_db_snapshot_handover_latency
            .start_timer();
        if handle.hand_over(epoch).await == HandOver::Skipped {
            self.metrics.epoch_end_db_snapshots_skipped.inc();
        }
    }

    /// Load the current epoch store. This can change during reconfiguration. To
    /// ensure that we never end up accessing different epoch stores in a
    /// single task, we need to make sure that this is called once per task.
    /// Each call needs to be carefully audited to ensure it is
    /// the case. This also means we should minimize the number of call-sites.
    /// Only call it when there is no way to obtain it from somewhere else.
    pub fn load_epoch_store_one_call_per_task(&self) -> Guard<Arc<AuthorityPerEpochStore>> {
        self.epoch_store.load()
    }

    // Load the epoch store, should be used in tests only.
    pub fn epoch_store_for_testing(&self) -> Guard<Arc<AuthorityPerEpochStore>> {
        self.load_epoch_store_one_call_per_task()
    }

    pub fn clone_committee_for_testing(&self) -> Committee {
        Committee::clone(self.epoch_store_for_testing().committee())
    }

    #[instrument(level = "trace", skip_all)]
    pub fn try_get_object(&self, object_id: &ObjectId) -> IotaResult<Option<Object>> {
        self.get_object_store()
            .try_get_object(object_id)
            .map_err(Into::into)
    }

    /// Non-fallible version of `try_get_object`.
    pub fn get_object(&self, object_id: &ObjectId) -> Option<Object> {
        self.try_get_object(object_id)
            .expect("storage access failed")
    }

    pub fn get_iota_system_package_object_ref(&self) -> IotaResult<ObjectReference> {
        Ok(self
            .try_get_object(&ObjectId::SYSTEM)?
            .expect("system package should always exist")
            .object_ref())
    }

    // This function is only used for testing.
    pub fn get_iota_system_state_object_for_testing(&self) -> IotaResult<IotaSystemState> {
        self.get_object_cache_reader()
            .try_get_iota_system_state_object_unsafe()
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> IotaResult<Option<VerifiedCheckpoint>> {
        Ok(self
            .checkpoint_store
            .get_checkpoint_by_sequence_number(sequence_number)?)
    }

    /// Wait until the given transactions are in a checkpoint and the RPC
    /// indexes include that checkpoint.
    ///
    /// Returns a mapping from transaction digest to
    /// `(checkpoint_sequence_number, checkpoint_timestamp_ms)`.
    /// On timeout, returns partial results for any transactions that were
    /// already checkpointed.
    ///
    /// If the timeout runs out before the indexes include a checkpointed
    /// transaction, the transaction is returned all the same, as it is final,
    /// and the wait is counted in `checkpoint_inclusion_index_wait_timeouts`.
    /// A caller that promises a read right after to see the transaction checks
    /// [`Self::is_checkpoint_indexed`] for it.
    ///
    /// The wait survives epoch boundaries: a transaction in flight at a
    /// boundary may only be checkpointed in the next epoch, and still resolves
    /// here under the original deadline.
    pub async fn wait_for_checkpoint_inclusion(
        &self,
        digests: &[TransactionDigest],
        timeout: Duration,
    ) -> IotaResult<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>> {
        let deadline = tokio::time::Instant::now() + timeout;
        let results = self.wait_for_checkpoint_mapping(digests, deadline).await?;

        // The index commit precedes the `highest_executed_checkpoint` bump,
        // in checkpoint order, so the bump means "indexed through this
        // checkpoint". Nodes without indexes bump too, so this cannot hang.
        if let Some(max_seq) = results.values().map(|(seq, _)| *seq).max() {
            let indexed = self
                .checkpoint_store
                .notify_read_executed_checkpoint(max_seq);
            let all_checkpointed = digests.iter().all(|digest| results.contains_key(digest));
            // A partial result already reports a timeout to the caller.
            if tokio::time::timeout_at(deadline, indexed).await.is_err() && all_checkpointed {
                self.metrics.checkpoint_inclusion_index_wait_timeouts.inc();
                warn!(
                    checkpoint_seq = max_seq,
                    "transactions are checkpointed but the RPC indexes have not caught up \
                     within the timeout; reporting them without the read-after-write guarantee"
                );
            }
        }

        Ok(results)
    }

    /// Whether the RPC indexes include checkpoint `seq`, so that a read sent
    /// now sees its transactions.
    pub fn is_checkpoint_indexed(&self, seq: CheckpointSequenceNumber) -> IotaResult<bool> {
        Ok(self
            .checkpoint_store
            .get_highest_executed_checkpoint_seq_number()?
            .is_some_and(|indexed| seq <= indexed))
    }

    /// Wait until each of `digests` is in a checkpoint, or until `deadline`
    /// passes. Maps each found digest to `(checkpoint_sequence_number,
    /// checkpoint_timestamp_ms)`. Unlike `wait_for_checkpoint_inclusion`, this
    /// does not wait until the checkpoint is indexed.
    pub(crate) async fn wait_for_checkpoint_mapping(
        &self,
        digests: &[TransactionDigest],
        deadline: tokio::time::Instant,
    ) -> IotaResult<BTreeMap<TransactionDigest, (CheckpointSequenceNumber, u64)>> {
        let mut checkpoint_timestamp_cache = HashMap::<CheckpointSequenceNumber, u64>::new();
        let mut results = BTreeMap::new();
        let mut remaining = digests.to_vec();
        let mut epoch_store = self.load_epoch_store_one_call_per_task().clone();

        loop {
            let wait = epoch_store.wait_for_transactions_in_checkpoint_with_timeout(
                &remaining,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                |seq| self.checkpoint_timestamp_ms_cached(seq, &mut checkpoint_timestamp_cache),
            );
            tokio::select! {
                wait_results = wait => {
                    for (digest, seq_and_ts) in remaining.iter().zip(wait_results?) {
                        if let Some(seq_and_ts) = seq_and_ts {
                            results.insert(*digest, seq_and_ts);
                        }
                    }
                    return Ok(results);
                }
                _ = epoch_store.wait_epoch_terminated() => {}
            }

            // The epoch ended mid-wait, and this epoch store's notifications
            // can no longer fire: whatever is still uncheckpointed here is
            // checkpointed in the next epoch, on the next store. Cancelling
            // the wait may also have dropped notifications it had already
            // received, but the table write precedes each notification, so
            // re-reading the table recovers them.
            let found = match epoch_store.multi_get_transaction_checkpoint(&remaining) {
                Ok(found) => found,
                // The table handles were already released. They are released
                // long after the epoch's checkpoints are executed, so nothing
                // waited on here can still be checkpointed in the old epoch;
                // move on to the next store.
                Err(IotaError::EpochEnded(_)) => vec![None; remaining.len()],
                Err(err) => return Err(err),
            };
            let mut still_uncheckpointed = Vec::new();
            for (digest, found_seq) in remaining.iter().zip(found) {
                match found_seq {
                    Some(seq) => {
                        let ts = self
                            .checkpoint_timestamp_ms_cached(seq, &mut checkpoint_timestamp_cache);
                        results.insert(*digest, (seq, ts));
                    }
                    None => still_uncheckpointed.push(*digest),
                }
            }
            remaining = still_uncheckpointed;
            if remaining.is_empty() {
                return Ok(results);
            }

            match self
                .wait_for_next_epoch_store(epoch_store.epoch(), deadline)
                .await
            {
                Some(next) => epoch_store = next,
                None => return Ok(results),
            }
        }
    }

    /// Wait for the epoch store to be swapped to an epoch later than
    /// `prev_epoch`, returning `None` if `deadline` passes first.
    async fn wait_for_next_epoch_store(
        &self,
        prev_epoch: EpochId,
        deadline: tokio::time::Instant,
    ) -> Option<Arc<AuthorityPerEpochStore>> {
        // There is no notification for the epoch-store swap, and termination
        // and swap can come in either order (`reconfigure` terminates the old
        // epoch first, `reconfigure_for_testing` swaps first), so the swap is
        // polled at this interval.
        const EPOCH_STORE_SWAP_POLL_INTERVAL: Duration = Duration::from_millis(100);

        loop {
            // Deliberately re-loaded on each poll; the one-call-per-task rule
            // guards against *unaware* mixing of epoch stores within a task.
            let current = self.load_epoch_store_one_call_per_task().clone();
            if current.epoch() > prev_epoch {
                return Some(current);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(EPOCH_STORE_SWAP_POLL_INTERVAL).await;
        }
    }

    /// Resolve a checkpoint's timestamp, memoizing lookups in `cache` so
    /// multiple transactions in the same checkpoint trigger a single
    /// checkpoint summary lookup.
    fn checkpoint_timestamp_ms_cached(
        &self,
        seq: CheckpointSequenceNumber,
        cache: &mut HashMap<CheckpointSequenceNumber, u64>,
    ) -> u64 {
        *cache.entry(seq).or_insert_with(|| {
            self.get_checkpoint_by_sequence_number(seq)
                .ok()
                .flatten()
                .map(|c| c.timestamp_ms)
                .unwrap_or(0)
        })
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_transaction_checkpoint_for_tests(
        &self,
        digest: &TransactionDigest,
        epoch_store: &AuthorityPerEpochStore,
    ) -> IotaResult<Option<VerifiedCheckpoint>> {
        let checkpoint = epoch_store.get_transaction_checkpoint(digest)?;
        let Some(checkpoint) = checkpoint else {
            return Ok(None);
        };
        let checkpoint = self
            .checkpoint_store
            .get_checkpoint_by_sequence_number(checkpoint)?;
        Ok(checkpoint)
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_object_read(&self, object_id: &ObjectId) -> IotaResult<ObjectRead> {
        Ok(
            match self
                .get_object_cache_reader()
                .try_get_latest_object_or_tombstone(*object_id)?
            {
                Some((_, ObjectOrTombstone::Object(object))) => {
                    let layout = self.get_object_layout(&object)?;
                    ObjectRead::Exists(object.object_ref(), object, layout)
                }
                Some((_, ObjectOrTombstone::Tombstone(objref))) => ObjectRead::Deleted(objref),
                None => ObjectRead::NotExists(*object_id),
            },
        )
    }

    /// Chain Identifier is the digest of the genesis checkpoint.
    pub fn get_chain_identifier(&self) -> ChainIdentifier {
        self.chain_identifier
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_move_object<T>(&self, object_id: &ObjectId) -> IotaResult<T>
    where
        T: DeserializeOwned,
    {
        let o = self.get_object_read(object_id)?.into_object()?;
        if let Some(move_object) = o.data.as_opt_struct() {
            Ok(bcs::from_bytes(move_object.contents()).map_err(|e| {
                IotaError::ObjectDeserialization {
                    error: format!("{e}"),
                }
            })?)
        } else {
            Err(IotaError::ObjectDeserialization {
                error: format!("Provided object : [{object_id}] is not a Move object."),
            })
        }
    }

    /// This function aims to serve rpc reads on past objects and
    /// we don't expect it to be called for other purposes.
    /// Depending on the object pruning policies that will be enforced in the
    /// future there is no software-level guarantee/SLA to retrieve an object
    /// with an old version even if it exists/existed.
    #[instrument(level = "trace", skip_all)]
    pub fn get_past_object_read(
        &self,
        object_id: &ObjectId,
        version: Version,
    ) -> IotaResult<PastObjectRead> {
        // Firstly we see if the object ever existed by getting its latest data
        let Some(obj_ref) = self
            .get_object_cache_reader()
            .try_get_latest_object_ref_or_tombstone(*object_id)?
        else {
            return Ok(PastObjectRead::ObjectNotExists(*object_id));
        };

        if version > obj_ref.version {
            return Ok(PastObjectRead::VersionTooHigh {
                object_id: *object_id,
                asked_version: version,
                latest_version: obj_ref.version,
            });
        }

        if version < obj_ref.version {
            // Read past objects
            return Ok(match self.read_object_at_version(object_id, version)? {
                Some((object, layout)) => {
                    let obj_ref = object.object_ref();
                    PastObjectRead::VersionFound(obj_ref, object, layout)
                }

                None => PastObjectRead::VersionNotFound(*object_id, version),
            });
        }

        if !obj_ref.digest.is_alive() {
            return Ok(PastObjectRead::ObjectDeleted(obj_ref));
        }

        match self.read_object_at_version(object_id, obj_ref.version)? {
            Some((object, layout)) => Ok(PastObjectRead::VersionFound(obj_ref, object, layout)),
            None => {
                debug_fatal!(
                    "Object with in parent_entry is missing from object store, datastore is \
                     inconsistent",
                );
                Err(UserInputError::ObjectNotFound {
                    object_id: *object_id,
                    version: Some(obj_ref.version),
                }
                .into())
            }
        }
    }

    #[instrument(level = "trace", skip_all)]
    fn read_object_at_version(
        &self,
        object_id: &ObjectId,
        version: Version,
    ) -> IotaResult<Option<(Object, Option<MoveStructLayout>)>> {
        let Some(object) =
            self.get_object_with_historic_fallback(&ObjectKey(*object_id, version))?
        else {
            return Ok(None);
        };

        let layout = self.get_object_layout(&object)?;
        Ok(Some((object, layout)))
    }

    /// The object at an exact version: the live table first, the buckets after
    /// a miss there. See [`HistoricObjects::fill_missing`] for when a read may
    /// do this.
    pub(crate) fn get_object_with_historic_fallback(
        &self,
        key: &ObjectKey,
    ) -> IotaResult<Option<Object>> {
        match self
            .get_object_cache_reader()
            .try_get_object_by_key(&key.0, key.1)?
        {
            Some(object) => Ok(Some(object)),
            None => self.historic_objects.get(key),
        }
    }

    /// The object store for reads that resolve index rows: the row's version
    /// leaves the live table when its checkpoint's outputs commit, which is
    /// before the index update that replaces the row.
    fn object_store_with_historic_fallback(&self) -> ObjectStoreWithHistoricFallback<'_> {
        ObjectStoreWithHistoricFallback(self)
    }

    /// The layout of `object`'s Move struct, `None` for a package.
    pub fn get_object_layout(&self, object: &Object) -> IotaResult<Option<MoveStructLayout>> {
        let layout = object
            .data
            .as_opt_struct()
            .map(|object| {
                into_struct_layout(
                    self.load_epoch_store_one_call_per_task()
                        .executor()
                        // TODO(cache) - must read through cache
                        .type_layout_resolver(Box::new(self.get_backing_package_store().as_ref()))
                        .get_annotated_layout(object.struct_tag())?,
                )
            })
            .transpose()?;
        Ok(layout)
    }

    /// One page of `owner`'s objects; see
    /// [`RpcIndexesStore::get_owner_objects`].
    #[instrument(level = "trace", skip_all)]
    pub fn get_owner_objects(
        &self,
        owner: Address,
        // If `Some`, the query will start from the next item after the specified cursor
        cursor: Option<&OwnedObjectCursor>,
        snapshot: Option<PageSnapshotRef>,
        limit: usize,
        filter: Option<IotaObjectDataFilter>,
        max_read: usize,
    ) -> IotaResult<OwnedObjectsPage> {
        let indexes = self.require_jsonrpc_indexes()?;
        indexes.get_owner_objects(
            owner,
            cursor,
            snapshot,
            limit,
            filter,
            max_read,
            &self.object_store_with_historic_fallback(),
        )
    }

    /// One page of `owner`'s coins in the owner index's order, of
    /// `coin_type` alone when it is given; see
    /// [`RpcIndexesStore::get_owned_coins`]. The returned type tag is the
    /// coin's own `T`, not the `Coin<T>` the object carries.
    #[instrument(level = "trace", skip_all)]
    pub fn get_owned_coins_page(
        &self,
        owner: Address,
        // If `Some`, the query will start from the next item after the specified cursor
        cursor: Option<&OwnedObjectCursor>,
        snapshot: Option<PageSnapshotRef>,
        coin_type: Option<TypeTag>,
        limit: usize,
        max_read: usize,
    ) -> IotaResult<OwnedCoinsPage> {
        let indexes = self.require_jsonrpc_indexes()?;
        indexes.get_owned_coins(
            owner,
            cursor,
            snapshot,
            coin_type,
            limit,
            max_read,
            &self.object_store_with_historic_fallback(),
        )
    }

    /// The cursors of `owner`'s next rows of `Coin<coin_type>`; see
    /// [`RpcIndexesStore::owned_coin_rows`].
    #[instrument(level = "trace", skip_all)]
    pub fn owned_coin_rows(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        coin_type: TypeTag,
        limit: usize,
    ) -> IotaResult<Vec<OwnedObjectCursor>> {
        self.require_jsonrpc_indexes()?
            .owned_coin_rows(owner, cursor, coin_type, limit)
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_move_objects<T>(&self, owner: Address, tag: StructTag) -> IotaResult<Vec<T>>
    where
        T: DeserializeOwned,
    {
        let indexes = self.require_jsonrpc_indexes()?;
        // The filter matches the type's identifier only, so the exact type is
        // checked per row.
        let object_ids = indexes
            .owner_iter(owner, None, OwnerTypeFilter::from_struct_tag(Some(&tag)))?
            .filter_ok(|(_, info)| info.object_type == tag)
            .map_ok(|(key, info)| ObjectKey(key.object_id, info.version))
            .collect::<Result<Vec<_>, _>>()?;
        let mut move_objects = vec![];

        let objects = self
            .object_store_with_historic_fallback()
            .try_multi_get_objects_by_key(&object_ids)?;

        for (o, id) in objects.into_iter().zip(object_ids) {
            let object = o.ok_or_else(|| {
                IotaError::from(UserInputError::ObjectNotFound {
                    object_id: id.0,
                    version: Some(id.1),
                })
            })?;
            let move_object = object.data.as_opt_struct().ok_or_else(|| {
                IotaError::from(UserInputError::MovePackageAsObject { object_id: id.0 })
            })?;
            move_objects.push(bcs::from_bytes(move_object.contents()).map_err(|e| {
                IotaError::ObjectDeserialization {
                    error: format!("{e}"),
                }
            })?);
        }
        Ok(move_objects)
    }

    /// Returns one entry per index row, in index order, for at most `limit`
    /// rows. A `None` info marks a field that no longer resolves, so callers
    /// can derive pagination cursors from the returned ids alone.
    #[instrument(level = "trace", skip_all)]
    pub fn get_dynamic_fields(
        &self,
        owner: ObjectId,
        // If `Some`, the query will start from the next item after the specified cursor
        cursor: Option<ObjectId>,
        limit: usize,
    ) -> IotaResult<Vec<(ObjectId, Option<DynamicFieldInfo>)>> {
        let indexes = self.require_jsonrpc_indexes()?;
        let epoch_store = self.load_epoch_store_one_call_per_task();
        let mut base_resolver = epoch_store
            .executor()
            .type_layout_resolver(Box::new(self.get_backing_package_store().clone()));
        // One layout per distinct field type for the whole page.
        let mut layout_resolver = CachingLayoutResolver::new(base_resolver.as_mut());
        let object_store = self.get_object_store();

        let mut fields = Vec::new();
        for field_id in indexes
            .get_dynamic_field_ids_iterator(owner, cursor)?
            .take(limit)
        {
            let field_id = field_id?;
            let Some(field_object) = object_store.try_get_object(&field_id)? else {
                fields.push((field_id, None));
                continue;
            };
            match try_create_dynamic_field_info(
                &field_object,
                object_store.as_ref(),
                &mut layout_resolver,
            ) {
                Ok(info) => fields.push((field_id, info)),
                Err(e) => {
                    warn!(?field_id, "failed to resolve dynamic field: {e}");
                    fields.push((field_id, None));
                }
            }
        }
        Ok(fields)
    }

    #[instrument(level = "trace", skip_all)]
    /// The objects of `owner`'s first `limit` dynamic fields, in the order
    /// [`Self::get_dynamic_fields`] lists them; `None` for a field whose
    /// object is gone.
    pub fn get_dynamic_field_objects(
        &self,
        owner: ObjectId,
        limit: usize,
    ) -> IotaResult<Vec<(ObjectId, Option<Object>)>> {
        let indexes = self.require_jsonrpc_indexes()?;
        let object_store = self.get_object_store();
        indexes
            .get_dynamic_field_ids_iterator(owner, None)?
            .take(limit)
            .map(|field_id| {
                let field_id = field_id?;
                Ok((field_id, object_store.try_get_object(&field_id)?))
            })
            .collect()
    }

    /// The id of the object `get_dynamic_field_object` returns.
    pub fn get_dynamic_field_object_id(
        &self,
        owner: ObjectId,
        name_type: TypeTag,
        name_bcs_bytes: &[u8],
    ) -> IotaResult<Option<ObjectId>> {
        Ok(self
            .get_dynamic_field_object(owner, name_type, name_bcs_bytes)?
            .map(|object| object.id()))
    }

    /// The object of `owner`'s dynamic field named `name_type` and
    /// `name_bcs_bytes`: the value object for a dynamic object field, the
    /// `Field` object otherwise; `None` when there is no such field.
    pub fn get_dynamic_field_object(
        &self,
        owner: ObjectId,
        name_type: TypeTag,
        name_bcs_bytes: &[u8],
    ) -> IotaResult<Option<Object>> {
        let derive = |name_type: &TypeTag| {
            dynamic_field::derive_dynamic_field_id(owner, name_type, name_bcs_bytes).map_err(|e| {
                IotaError::Unknown(format!(
                    "Unable to generate dynamic field id. Got error: {e:?}"
                ))
            })
        };
        let object_store = self.get_object_store();

        // A field's id is derived from its parent and name, so the object
        // store alone says whether it exists, as soon as the transaction that
        // created it has executed.
        if let Some(field) = object_store.try_get_object(&derive(&name_type)?)? {
            let wrapped_name = matches!(
                &name_type,
                TypeTag::Struct(tag) if DynamicFieldInfo::is_dynamic_object_field_wrapper(tag)
            );
            if !wrapped_name {
                return Ok(Some(field));
            }
            // An already-wrapped name type addresses a dynamic object field
            // directly.
            return self.dynamic_field_value(field);
        }

        // A dynamic object field is stored under its `Field` wrapper, which
        // holds the id of the value object the caller is after.
        let wrapper_type = TypeTag::Struct(Box::new(
            DynamicFieldInfo::dynamic_object_field_wrapper(name_type),
        ));
        match object_store.try_get_object(&derive(&wrapper_type)?)? {
            Some(wrapper) => self.dynamic_field_value(wrapper),
            None => Ok(None),
        }
    }

    /// The object a dynamic-field lookup resolves `field` to: the value
    /// object for a dynamic object field, `field` itself otherwise, or `None`
    /// when the field no longer resolves.
    fn dynamic_field_value(&self, field: Object) -> IotaResult<Option<Object>> {
        let epoch_store = self.load_epoch_store_one_call_per_task();
        let mut layout_resolver = epoch_store
            .executor()
            .type_layout_resolver(Box::new(self.get_backing_package_store().clone()));
        let Some(info) = try_create_dynamic_field_info(
            &field,
            self.get_object_store().as_ref(),
            layout_resolver.as_mut(),
        )?
        else {
            return Ok(None);
        };
        if info.object_id == field.id() {
            return Ok(Some(field));
        }
        Ok(self.get_object_store().try_get_object(&info.object_id)?)
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_total_transaction_blocks(&self) -> IotaResult<u64> {
        Ok(self.get_indexes()?.next_sequence_number())
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn get_executed_transaction_and_effects(
        &self,
        digest: TransactionDigest,
        kv_store: Arc<TransactionKeyValueStore>,
    ) -> IotaResult<(TransactionEnvelope, TransactionEffects)> {
        let transaction = kv_store.get_tx(digest).await?;
        let effects = kv_store.get_fx_by_tx_digest(digest).await?;
        Ok((transaction, effects))
    }

    #[instrument(level = "trace", skip_all)]
    pub fn multi_get_checkpoint_by_sequence_number(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> IotaResult<Vec<Option<VerifiedCheckpoint>>> {
        Ok(self
            .checkpoint_store
            .multi_get_checkpoint_by_sequence_number(sequence_numbers)?)
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_transaction_events(
        &self,
        digest: &TransactionDigest,
    ) -> IotaResult<TransactionEvents> {
        self.get_transaction_cache_reader()
            .try_get_events(digest)?
            .ok_or(IotaError::TransactionEventsNotFound { digest: *digest })
    }

    /// The transaction's input objects, reaching the historic buckets for
    /// versions the live table no longer holds. Use for assembling responses
    /// only — see [`HistoricObjects::fill_missing`].
    pub fn get_transaction_input_objects(
        &self,
        effects: &TransactionEffects,
    ) -> anyhow::Result<Vec<Object>> {
        historic_objects::get_transaction_input_objects(
            self.get_object_store().as_ref(),
            &self.historic_objects,
            effects,
        )
        .map_err(Into::into)
    }

    /// The transaction's output objects, reaching the historic buckets for
    /// versions the live table no longer holds. Use for assembling responses
    /// only — see [`HistoricObjects::fill_missing`].
    pub fn get_transaction_output_objects(
        &self,
        effects: &TransactionEffects,
    ) -> anyhow::Result<Vec<Object>> {
        historic_objects::get_transaction_output_objects(
            self.get_object_store().as_ref(),
            &self.historic_objects,
            effects,
        )
        .map_err(Into::into)
    }

    fn get_indexes(&self) -> IotaResult<Arc<RpcIndexesStore>> {
        match self.jsonrpc_indexes() {
            Some(i) => Ok(i.clone()),
            None => Err(IotaError::UnsupportedFeature {
                error: "extended object indexing is not enabled on this server".into(),
            }),
        }
    }

    /// The index store, `None` unless this node maintains the JSON-RPC group.
    fn jsonrpc_indexes(&self) -> Option<&Arc<RpcIndexesStore>> {
        self.rpc_indexes_store
            .as_ref()
            .filter(|store| store.serves(IndexGroup::JsonRpc))
    }

    /// [`Self::jsonrpc_indexes`] for the reads that cannot be served without
    /// it.
    fn require_jsonrpc_indexes(&self) -> IotaResult<&Arc<RpcIndexesStore>> {
        self.jsonrpc_indexes()
            .ok_or(IotaError::IndexStoreNotAvailable)
    }

    pub async fn get_transactions_for_tests(
        self: &Arc<Self>,
        filter: Option<TransactionFilter>,
        cursor: Option<TransactionDigest>,
        limit: Option<usize>,
        reverse: bool,
    ) -> IotaResult<Vec<TransactionDigest>> {
        let metrics = KeyValueStoreMetrics::new_for_tests();
        let kv_store = Arc::new(TransactionKeyValueStore::new(
            "rocksdb",
            metrics,
            self.clone(),
        ));
        self.get_transactions(&kv_store, filter, cursor, limit, reverse)
            .await
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn get_transactions(
        &self,
        kv_store: &Arc<TransactionKeyValueStore>,
        filter: Option<TransactionFilter>,
        // If `Some`, the query will start from the next item after the specified cursor
        cursor: Option<TransactionDigest>,
        limit: Option<usize>,
        reverse: bool,
    ) -> IotaResult<Vec<TransactionDigest>> {
        if let Some(TransactionFilter::Checkpoint(sequence_number)) = filter {
            let checkpoint_contents = kv_store.get_checkpoint_contents(sequence_number).await?;
            let iter = checkpoint_contents.iter().map(|c| c.transaction);
            if reverse {
                let iter = iter
                    .rev()
                    .skip_while(|d| cursor.is_some() && Some(*d) != cursor)
                    .skip(usize::from(cursor.is_some()));
                return Ok(iter.take(limit.unwrap_or(usize::MAX)).collect());
            } else {
                let iter = iter
                    .skip_while(|d| cursor.is_some() && Some(*d) != cursor)
                    .skip(usize::from(cursor.is_some()));
                return Ok(iter.take(limit.unwrap_or(usize::MAX)).collect());
            }
        }
        self.get_indexes()?
            .get_transactions(filter, cursor, limit, reverse)
    }

    pub fn get_checkpoint_store(&self) -> &Arc<CheckpointStore> {
        &self.checkpoint_store
    }

    /// Keeps the object versions that transactions in the highest executed
    /// checkpoint, and in every later one, supersede readable until the
    /// returned guard is dropped. Take it before submitting a transaction whose
    /// input or output objects are read from the store once it is
    /// checkpointed.
    pub fn retain_objects(&self) -> ObjectRetentionGuard {
        self.object_retention.retain()
    }

    /// Records `executed_seq` as the highest executed checkpoint, which new
    /// [`Self::retain_objects`] guards start from. Call it once the
    /// checkpoint's outputs are readable.
    pub(crate) fn record_executed_for_object_retention(
        &self,
        executed_seq: CheckpointSequenceNumber,
    ) {
        self.object_retention.record_executed(executed_seq);
    }

    pub fn get_latest_checkpoint_sequence_number(&self) -> IotaResult<CheckpointSequenceNumber> {
        self.get_checkpoint_store()
            .get_highest_executed_checkpoint_seq_number()?
            .ok_or(IotaError::UserInput {
                error: UserInputError::LatestCheckpointSequenceNumberNotFound,
            })
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_checkpoint_summary_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> IotaResult<CheckpointSummary> {
        let verified_checkpoint = self
            .get_checkpoint_store()
            .get_checkpoint_by_sequence_number(sequence_number)?;
        match verified_checkpoint {
            Some(verified_checkpoint) => Ok(verified_checkpoint.into_inner().into_data()),
            None => Err(IotaError::UserInput {
                error: UserInputError::VerifiedCheckpointNotFound(sequence_number),
            }),
        }
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_checkpoint_summary_by_digest(
        &self,
        digest: CheckpointDigest,
    ) -> IotaResult<CheckpointSummary> {
        let verified_checkpoint = self
            .get_checkpoint_store()
            .get_checkpoint_by_digest(&digest)?;
        match verified_checkpoint {
            Some(verified_checkpoint) => Ok(verified_checkpoint.into_inner().into_data()),
            None => Err(IotaError::UserInput {
                error: UserInputError::VerifiedCheckpointDigestNotFound(Base58::encode(digest)),
            }),
        }
    }

    #[instrument(level = "trace", skip_all)]
    pub fn find_publish_txn_digest(&self, package_id: ObjectId) -> IotaResult<TransactionDigest> {
        if package_id.is_system_package() {
            return self.find_genesis_txn_digest();
        }
        Ok(self
            .get_object_read(&package_id)?
            .into_object()?
            .previous_transaction)
    }

    #[instrument(level = "trace", skip_all)]
    pub fn find_genesis_txn_digest(&self) -> IotaResult<TransactionDigest> {
        let summary = self
            .get_verified_checkpoint_by_sequence_number(0)?
            .into_message();
        let content = self.get_checkpoint_contents(summary.contents_digest)?;
        let genesis_transaction = content.enumerate_transactions(&summary).next();
        Ok(genesis_transaction
            .ok_or(IotaError::UserInput {
                error: UserInputError::GenesisTransactionNotFound,
            })?
            .1
            .transaction)
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_verified_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> IotaResult<VerifiedCheckpoint> {
        let verified_checkpoint = self
            .get_checkpoint_store()
            .get_checkpoint_by_sequence_number(sequence_number)?;
        match verified_checkpoint {
            Some(verified_checkpoint) => Ok(verified_checkpoint),
            None => Err(IotaError::UserInput {
                error: UserInputError::VerifiedCheckpointNotFound(sequence_number),
            }),
        }
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_verified_checkpoint_summary_by_digest(
        &self,
        digest: CheckpointDigest,
    ) -> IotaResult<VerifiedCheckpoint> {
        let verified_checkpoint = self
            .get_checkpoint_store()
            .get_checkpoint_by_digest(&digest)?;
        match verified_checkpoint {
            Some(verified_checkpoint) => Ok(verified_checkpoint),
            None => Err(IotaError::UserInput {
                error: UserInputError::VerifiedCheckpointDigestNotFound(Base58::encode(digest)),
            }),
        }
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_checkpoint_contents(
        &self,
        digest: CheckpointContentsDigest,
    ) -> IotaResult<CheckpointContents> {
        self.get_checkpoint_store()
            .get_checkpoint_contents(&digest)?
            .ok_or(IotaError::UserInput {
                error: UserInputError::CheckpointContentsNotFound(digest),
            })
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> IotaResult<CheckpointContents> {
        let verified_checkpoint = self
            .get_checkpoint_store()
            .get_checkpoint_by_sequence_number(sequence_number)?;
        match verified_checkpoint {
            Some(verified_checkpoint) => {
                let contents_digest = verified_checkpoint.into_inner().contents_digest;
                self.get_checkpoint_contents(contents_digest)
            }
            None => Err(IotaError::UserInput {
                error: UserInputError::VerifiedCheckpointNotFound(sequence_number),
            }),
        }
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn query_events(
        &self,
        kv_store: &Arc<TransactionKeyValueStore>,
        query: EventFilter,
        // If `Some`, the query will start from the next item after the specified cursor
        cursor: Option<EventID>,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<IotaEvent>> {
        let stored_events = match query {
            // A transaction's own events answer this as soon as it has
            // executed, without waiting for its checkpoint to be indexed.
            EventFilter::Transaction(digest) => {
                Self::transaction_events_page(kv_store, digest, cursor, limit, descending).await?
            }
            query => {
                self.indexed_events_page(kv_store, query, cursor, limit, descending)
                    .await?
            }
        };

        let epoch_store = self.load_epoch_store_one_call_per_task();
        let backing_store = self.get_backing_package_store().as_ref();
        let mut layout_resolver = epoch_store
            .executor()
            .type_layout_resolver(Box::new(backing_store));
        let mut events = vec![];
        for (e, tx_digest, event_seq, timestamp) in stored_events.into_iter() {
            events.push(IotaEvent::try_from(
                e.clone(),
                tx_digest,
                event_seq as u64,
                timestamp,
                layout_resolver.get_annotated_layout(&e.struct_tag)?,
            )?)
        }
        Ok(events)
    }

    /// The page of events matching `query` after `cursor`, from the RPC
    /// index; at most `limit`.
    async fn indexed_events_page(
        &self,
        kv_store: &Arc<TransactionKeyValueStore>,
        query: EventFilter,
        cursor: Option<EventID>,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<(Event, TransactionDigest, usize, Option<u64>)>> {
        let index_store = self.get_indexes()?;

        // Get the tx_num from tx_digest
        let (tx_num, event_num) = if let Some(cursor) = cursor.as_ref() {
            let tx_seq = index_store.lookup_digest(&cursor.tx_digest)?.ok_or(
                IotaError::TransactionNotFound {
                    digest: cursor.tx_digest,
                },
            )?;
            let event = (tx_seq, cursor.event_seq as usize);
            // The page below drops its first row as the cursor's own, which is
            // only right for an event the index holds.
            if index_store.event_timestamp(event)?.is_none() {
                return Err(IotaError::TransactionEventsNotFound {
                    digest: cursor.tx_digest,
                });
            }
            event
        } else if descending {
            (u64::MAX, usize::MAX)
        } else {
            (0, 0)
        };

        let limit = limit + 1;
        let mut event_keys = match query {
            EventFilter::All(filters) => {
                if filters.is_empty() {
                    index_store.all_events(tx_num, event_num, limit, descending)?
                } else {
                    return Err(IotaError::UserInput {
                        error: UserInputError::Unsupported(
                            "This query type does not currently support filter combinations"
                                .to_string(),
                        ),
                    });
                }
            }
            EventFilter::MoveModule { package, module } => {
                let module_id = ModuleId::new(
                    AccountAddress::new(package.into_bytes()),
                    move_core_types::identifier::Identifier::new(module.as_str()).unwrap(),
                );
                index_store.events_by_module_id(&module_id, tx_num, event_num, limit, descending)?
            }
            EventFilter::MoveEventType(struct_name) => index_store
                .events_by_move_event_struct_name(
                    &struct_name,
                    tx_num,
                    event_num,
                    limit,
                    descending,
                )?,
            EventFilter::Sender(sender) => {
                index_store.events_by_sender(&sender, tx_num, event_num, limit, descending)?
            }
            EventFilter::TimeRange {
                start_time,
                end_time,
            } => index_store.event_iterator(
                start_time,
                end_time,
                cursor.is_some().then_some((tx_num, event_num)),
                limit,
                descending,
            )?,
            EventFilter::MoveEventModule { package, module } => index_store
                .events_by_move_event_module(
                    &ModuleId::new(
                        AccountAddress::new(package.into_bytes()),
                        move_core_types::identifier::Identifier::new(module.as_str()).unwrap(),
                    ),
                    tx_num,
                    event_num,
                    limit,
                    descending,
                )?,
            // not using "_ =>" because we want to make sure we remember to add new variants here
            // Answered by `query_events` from the transaction's own events.
            EventFilter::Transaction(_)
            | EventFilter::Package(_)
            | EventFilter::MoveEventField { .. }
            | EventFilter::Any(_)
            | EventFilter::And(_, _)
            | EventFilter::Or(_, _) => {
                return Err(IotaError::UserInput {
                    error: UserInputError::Unsupported(
                        "This query type is not supported by the full node.".to_string(),
                    ),
                });
            }
        };

        // skip one event if exclusive cursor is provided,
        // otherwise truncate to the original limit.
        if cursor.is_some() {
            if !event_keys.is_empty() {
                event_keys.remove(0);
            }
        } else {
            event_keys.truncate(limit - 1);
        }

        // get the unique set of digests from the event_keys
        let transaction_digests = event_keys
            .iter()
            .map(|(_, digest, _, _)| *digest)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();

        let events = kv_store
            .multi_get_events_by_tx_digests(&transaction_digests)
            .await?;

        let events_map: HashMap<_, _> = transaction_digests.iter().zip(events).collect();

        event_keys
            .into_iter()
            .map(|k| {
                (
                    k,
                    events_map
                        .get(&k.1)
                        .expect("fetched digest is missing")
                        .clone()
                        .and_then(|e| e.get(k.2).cloned()),
                )
            })
            .map(
                |((_event_digest, tx_digest, event_seq, timestamp), event)| {
                    event
                        .map(|e| (e, tx_digest, event_seq, Some(timestamp)))
                        .ok_or(IotaError::TransactionEventsNotFound { digest: tx_digest })
                },
            )
            .collect::<Result<Vec<_>, _>>()
    }

    /// The page of `digest`'s events after `cursor`, which must name one of
    /// them, read from the transaction's stored events; at most `limit`.
    async fn transaction_events_page(
        kv_store: &Arc<TransactionKeyValueStore>,
        digest: TransactionDigest,
        cursor: Option<EventID>,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<(Event, TransactionDigest, usize, Option<u64>)>> {
        let effects = kv_store.get_fx_by_tx_digest(digest).await?;
        let events = match effects.events_digest() {
            None => Vec::new(),
            Some(_) => {
                kv_store
                    .multi_get_events_by_tx_digests(&[digest])
                    .await?
                    .into_iter()
                    .next()
                    .flatten()
                    .ok_or(IotaError::TransactionEventsNotFound { digest })?
                    .0
            }
        };
        let after = match cursor {
            None => None,
            Some(cursor) if cursor.tx_digest != digest => {
                return Err(IotaError::UserInput {
                    error: UserInputError::Unsupported(
                        "the cursor must name an event of the transaction the filter names"
                            .to_string(),
                    ),
                });
            }
            Some(cursor) if cursor.event_seq as usize >= events.len() => {
                return Err(IotaError::TransactionEventsNotFound { digest });
            }
            Some(cursor) => Some(cursor.event_seq as usize),
        };
        let page: Vec<usize> = if descending {
            (0..after.unwrap_or(events.len()))
                .rev()
                .take(limit)
                .collect()
        } else {
            (after.map_or(0, |seq| seq + 1)..events.len())
                .take(limit)
                .collect()
        };
        if page.is_empty() {
            return Ok(Vec::new());
        }
        // The checkpoint's time, as the index records it; none before the
        // transaction is in a checkpoint.
        let timestamp = match kv_store
            .get_transaction_perpetual_checkpoint(digest)
            .await?
        {
            Some(checkpoint) => Some(
                kv_store
                    .get_checkpoint_summary(checkpoint)
                    .await?
                    .timestamp_ms,
            ),
            None => None,
        };
        Ok(page
            .into_iter()
            .map(|seq| (events[seq].clone(), digest, seq, timestamp))
            .collect())
    }

    pub fn insert_genesis_object(&self, object: Object) {
        self.get_reconfig_api()
            .try_insert_genesis_object(object)
            .expect("Cannot insert genesis object")
    }

    pub fn insert_genesis_objects(&self, objects: &[Object]) {
        for o in objects {
            self.insert_genesis_object(o.clone());
        }
    }

    /// Make a status response for a transaction
    #[instrument(level = "trace", skip_all)]
    pub fn get_transaction_status(
        &self,
        transaction_digest: &TransactionDigest,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<Option<(SenderSignedTransaction, TransactionStatus)>> {
        // TODO: In the case of read path, we should not have to re-sign the effects.
        if let Some(effects) =
            self.get_signed_effects_and_maybe_resign(transaction_digest, epoch_store)?
        {
            if let Some(transaction) = self
                .get_transaction_cache_reader()
                .try_get_transaction_block(transaction_digest)?
            {
                let cert_sig = epoch_store.get_transaction_cert_sig(transaction_digest)?;
                let events = if effects.events_digest().is_some() {
                    self.get_transaction_events(effects.transaction_digest())?
                } else {
                    TransactionEvents::default()
                };
                return Ok(Some((
                    (*transaction).clone().into_message(),
                    TransactionStatus::Executed(cert_sig, effects.into_inner(), events),
                )));
            } else {
                // The read of effects and read of transaction are not atomic. It's possible
                // that we reverted the transaction (during epoch change) in
                // between the above two reads, and we end up having effects but
                // not transaction. In this case, we just fall through.
                debug!(tx_digest=?transaction_digest, "Signed effects exist but no transaction found");
            }
        }
        if let Some(signed) = epoch_store.get_signed_transaction(transaction_digest)? {
            self.metrics.tx_already_processed.inc();
            let (transaction, sig) = signed.into_inner().into_data_and_sig();
            Ok(Some((transaction, TransactionStatus::Signed(sig))))
        } else {
            Ok(None)
        }
    }

    /// Get the signed effects of the given transaction. If the effects was
    /// signed in a previous epoch, re-sign it so that the caller is able to
    /// form a cert of the effects in the current epoch.
    #[instrument(level = "trace", skip_all)]
    pub fn get_signed_effects_and_maybe_resign(
        &self,
        transaction_digest: &TransactionDigest,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<Option<VerifiedSignedTransactionEffects>> {
        let effects = self
            .get_transaction_cache_reader()
            .try_get_executed_effects(transaction_digest)?;
        match effects {
            Some(effects) => {
                // If the transaction was executed in previous epochs, the validator will
                // re-sign the effects with new current epoch so that a client is always able to
                // obtain an effects certificate at the current epoch.
                //
                // Why is this necessary? Consider the following case:
                // - assume there are 4 validators
                // - Quorum driver gets 2 signed effects before reconfig halt
                // - The tx makes it into final checkpoint.
                // - 2 validators go away and are replaced in the new epoch.
                // - The new epoch begins.
                // - The quorum driver cannot complete the partial effects cert from the previous
                //   epoch, because it may not be able to reach either of the 2 former validators.
                // - But, if the 2 validators that stayed are willing to re-sign the effects in the
                //   new epoch, the QD can make a new effects cert and return it to the client.
                //
                // This is a considered a short-term workaround. Eventually, Quorum Driver
                // should be able to return either an effects certificate, -or-
                // a proof of inclusion in a checkpoint. In the case above, the
                // Quorum Driver would return a proof of inclusion in the final
                // checkpoint, and this code would no longer be necessary.
                if effects.epoch() != epoch_store.epoch() {
                    debug!(
                        tx_digest=?transaction_digest,
                        effects_epoch=?effects.epoch(),
                        epoch=?epoch_store.epoch(),
                        "Re-signing the effects with the current epoch"
                    );
                }
                Ok(Some(self.sign_effects(effects, epoch_store)?))
            }
            None => Ok(None),
        }
    }

    /// A client aggregating effects signatures towards a quorum assumes
    /// finality once it collects 2f+1 of them, so within an epoch this
    /// validator must never assert two different effects for the same
    /// transaction on any RPC surface, signed or unsigned. Executed effects
    /// can change across a restart if an uncommitted transaction is
    /// re-executed with divergent results (e.g. by a new binary), so every
    /// effects-reporting path calls this before returning effects, and
    /// refuses to contradict a signature that may already be in a client's
    /// hands.
    pub fn check_effects_against_previously_signed(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        tx_digest: &TransactionDigest,
        effects_digest: &TransactionEffectsDigest,
        surface: &'static str,
    ) -> IotaResult<()> {
        if let Some(previously_signed_digest) = epoch_store.get_signed_effects_digest(tx_digest)? {
            if previously_signed_digest != *effects_digest {
                self.metrics
                    .signed_effects_equivocation_prevented
                    .with_label_values(&[surface])
                    .inc();
                error!(
                    ?tx_digest,
                    ?previously_signed_digest,
                    executed_digest = ?effects_digest,
                    surface,
                    "refusing to report effects that differ from previously signed effects"
                );
                return Err(IotaError::GenericAuthority {
                    error: format!(
                        "Refusing to report effects for transaction {tx_digest}: effects digest \
                         {effects_digest} differs from previously signed effects digest \
                         {previously_signed_digest}"
                    ),
                });
            }
        }
        Ok(())
    }

    #[instrument(level = "trace", skip_all)]
    pub(crate) fn sign_effects(
        &self,
        effects: TransactionEffects,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<VerifiedSignedTransactionEffects> {
        let tx_digest = *effects.transaction_digest();

        self.check_effects_against_previously_signed(
            epoch_store,
            &tx_digest,
            &effects.digest(),
            "sign_effects",
        )?;

        let signed_effects = match epoch_store.get_effects_signature(&tx_digest)? {
            Some(sig) => {
                debug_assert!(sig.epoch == epoch_store.epoch());
                SignedTransactionEffects::new_from_data_and_sig(effects, sig)
            }
            _ => {
                let sig = AuthoritySignInfo::new(
                    epoch_store.epoch(),
                    &effects,
                    Intent::iota_app(IntentScope::TransactionEffects),
                    self.name,
                    &*self.secret,
                );

                let effects = SignedTransactionEffects::new_from_data_and_sig(effects, sig.clone());

                epoch_store.insert_effects_digest_and_signature(
                    &tx_digest,
                    effects.digest(),
                    &sig,
                )?;

                effects
            }
        };

        Ok(VerifiedSignedTransactionEffects::new_unchecked(
            signed_effects,
        ))
    }

    /// Get the transaction envelope that currently locks the given object, if
    /// any. Since object locks are only valid for one epoch, we also need
    /// the epoch_id in the query. Returns UserInputError::ObjectNotFound if
    /// no lock records for the given object can be found.
    /// Returns UserInputError::ObjectVersionUnavailableForConsumption if the
    /// object record is at a different version.
    /// Returns Some(VerifiedEnvelope) if the given ObjectReference is locked by
    /// a certain transaction. Returns None if the a lock record is
    /// initialized for the given ObjectReference but not yet locked by any
    /// transaction,     or cannot find the transaction in transaction
    /// table, because of data race etc.
    #[instrument(level = "trace", skip_all)]
    pub fn get_transaction_lock(
        &self,
        object_ref: &ObjectReference,
        epoch_store: &AuthorityPerEpochStore,
    ) -> IotaResult<Option<VerifiedSignedTransaction>> {
        let lock_info = self
            .get_object_cache_reader()
            .try_get_lock(*object_ref, epoch_store)?;
        let lock_info = match lock_info {
            ObjectLockStatus::LockedAtDifferentVersion { locked_ref } => {
                return Err(UserInputError::ObjectVersionUnavailableForConsumption {
                    provided_obj_ref: *object_ref,
                    current_version: locked_ref.version,
                }
                .into());
            }
            ObjectLockStatus::Initialized => {
                return Ok(None);
            }
            ObjectLockStatus::LockedToTx { locked_by_tx } => locked_by_tx,
        };

        epoch_store.get_signed_transaction(&lock_info)
    }

    pub fn try_get_objects(&self, objects: &[ObjectId]) -> IotaResult<Vec<Option<Object>>> {
        self.get_object_cache_reader().try_get_objects(objects)
    }

    /// Non-fallible version of `try_get_objects`.
    pub fn get_objects(&self, objects: &[ObjectId]) -> Vec<Option<Object>> {
        self.try_get_objects(objects)
            .expect("storage access failed")
    }

    pub fn try_get_object_or_tombstone(
        &self,
        object_id: ObjectId,
    ) -> IotaResult<Option<ObjectReference>> {
        self.get_object_cache_reader()
            .try_get_latest_object_ref_or_tombstone(object_id)
    }

    /// Non-fallible version of `try_get_object_or_tombstone`.
    pub fn get_object_or_tombstone(&self, object_id: ObjectId) -> Option<ObjectReference> {
        self.try_get_object_or_tombstone(object_id)
            .expect("storage access failed")
    }

    /// Ordinarily, protocol upgrades occur when 2f + 1 + (f *
    /// ProtocolConfig::buffer_stake_for_protocol_upgrade_bps) vote for the
    /// upgrade.
    ///
    /// This method can be used to dynamic adjust the amount of buffer. If set
    /// to 0, the upgrade will go through with only 2f+1 votes.
    ///
    /// IMPORTANT: If this is used, it must be used on >=2f+1 validators (all
    /// should have the same value), or you risk halting the chain.
    pub fn set_override_protocol_upgrade_buffer_stake(
        &self,
        expected_epoch: EpochId,
        buffer_stake_bps: u64,
    ) -> IotaResult {
        let epoch_store = self.load_epoch_store_one_call_per_task();
        let actual_epoch = epoch_store.epoch();
        if actual_epoch != expected_epoch {
            return Err(IotaError::WrongEpoch {
                expected_epoch,
                actual_epoch,
            });
        }

        epoch_store.set_override_protocol_upgrade_buffer_stake(buffer_stake_bps)
    }

    pub fn clear_override_protocol_upgrade_buffer_stake(
        &self,
        expected_epoch: EpochId,
    ) -> IotaResult {
        let epoch_store = self.load_epoch_store_one_call_per_task();
        let actual_epoch = epoch_store.epoch();
        if actual_epoch != expected_epoch {
            return Err(IotaError::WrongEpoch {
                expected_epoch,
                actual_epoch,
            });
        }

        epoch_store.clear_override_protocol_upgrade_buffer_stake()
    }

    /// Get the set of system packages that are compiled in to this build, if
    /// those packages are compatible with the current versions of those
    /// packages on-chain.
    pub async fn get_available_system_packages(
        &self,
        protocol_config: &ProtocolConfig,
    ) -> Vec<ObjectReference> {
        let mut results = vec![];

        let system_packages = BuiltInFramework::iter_system_packages();

        // Add extra framework packages during simtest
        #[cfg(msim)]
        let extra_packages = framework_injection::get_extra_packages(self.name);
        #[cfg(msim)]
        let system_packages = {
            let mut packages: Vec<_> = system_packages.collect();
            packages.extend(extra_packages.iter());
            packages
        };

        for system_package in system_packages {
            let modules = system_package.modules().to_vec();
            // In simtests, we could override the current built-in framework packages.
            #[cfg(msim)]
            let modules = framework_injection::get_override_modules(&system_package.id, self.name)
                .unwrap_or(modules);

            let Some(obj_ref) = iota_framework::compare_system_package(
                &self.get_object_store(),
                &system_package.id,
                &modules,
                system_package.dependencies.to_vec(),
                protocol_config,
            )
            .await
            else {
                return vec![];
            };
            results.push(obj_ref);
        }

        results
    }

    /// Return the new versions, module bytes, and dependencies for the packages
    /// that have been committed to for a framework upgrade, in
    /// `system_packages`.  Loads the module contents from the binary, and
    /// performs the following checks:
    ///
    /// - Whether its contents matches what is on-chain already, in which case no upgrade is
    ///   required, and its contents are omitted from the output.
    /// - Whether the contents in the binary can form a package whose digest matches the input,
    ///   meaning the framework will be upgraded, and this authority can satisfy that upgrade, in
    ///   which case the contents are included in the output.
    ///
    /// If a needed version of the framework can't be loaded, the binary does
    /// not contain the bytes for that framework ID, or the resulting
    /// package fails the digest check, `None` is returned indicating that
    /// this authority cannot run the upgrade that the network voted on.
    ///
    /// All object lookups are pinned to the versions in `system_packages`
    /// instead of using the latest versions, so that the result is
    /// deterministic even if the change epoch transaction that performs the
    /// upgrade has already been executed locally (e.g. via state sync). In
    /// that case the reconstructed change epoch transaction is byte-identical
    /// to the executed one, and the caller detects it as already executed.
    async fn get_system_package_bytes(
        &self,
        system_packages: Vec<ObjectReference>,
        binary_config: &BinaryConfig,
    ) -> Option<Vec<SystemPackage>> {
        let object_store = self.get_object_cache_reader();

        let mut res = Vec::with_capacity(system_packages.len());
        for system_package_ref in system_packages {
            if object_store
                .get_object_by_key(&system_package_ref.object_id, system_package_ref.version)
                .is_some_and(|object| object.object_ref() == system_package_ref)
            {
                // Skip this one because it doesn't need to be upgraded.
                info!(
                    "Framework {} does not need updating",
                    system_package_ref.object_id
                );
                continue;
            }

            // The digest in `system_package_ref` commits to a package built on top of the
            // predecessor version's `previous_transaction` (see `compare_system_package`),
            // so it must be re-derived from that version. A ref at
            // `Version::OBJECT_START` is a freshly created package with no predecessor.
            let prev_transaction = if system_package_ref.version == Version::OBJECT_START {
                TransactionDigest::GENESIS_MARKER
            } else {
                let prev_version = system_package_ref
                    .version
                    .previous()
                    .expect("version is greater than Version::OBJECT_START");
                let Some(prev_object) =
                    object_store.get_object_by_key(&system_package_ref.object_id, prev_version)
                else {
                    error!(
                        "Framework {} not available locally at version {prev_version:?}, cannot \
                         derive upgrade to {system_package_ref:?}",
                        system_package_ref.object_id
                    );
                    return None;
                };
                prev_object.previous_transaction
            };

            #[cfg(msim)]
            let FrameworkSystemPackage {
                id: _,
                bytes,
                dependencies,
            } = framework_injection::get_override_system_package(
                &system_package_ref.object_id,
                self.name,
            )
            .unwrap_or_else(|| {
                BuiltInFramework::get_package_by_id(&system_package_ref.object_id).clone()
            });

            #[cfg(not(msim))]
            let FrameworkSystemPackage {
                id: _,
                bytes,
                dependencies,
            } = BuiltInFramework::get_package_by_id(&system_package_ref.object_id).clone();

            let modules: Vec<_> = bytes
                .iter()
                .map(|m| CompiledModule::deserialize_with_config(m, binary_config).unwrap())
                .collect();

            let new_object = Object::new_system_package(
                &modules,
                system_package_ref.version,
                dependencies.clone(),
                prev_transaction,
            );

            let new_ref = new_object.object_ref();
            if new_ref != system_package_ref {
                debug_fatal!(
                    "Framework mismatch -- binary: {new_ref:?}\n  upgrade: {system_package_ref:?}"
                );
                return None;
            }

            res.push(SystemPackage {
                version: system_package_ref.version,
                modules: bytes,
                dependencies,
            });
        }

        Some(res)
    }

    /// Returns the new protocol version and system packages that the network
    /// has voted to upgrade to. If the proposed protocol version is not
    /// supported, None is returned.
    fn is_protocol_version_supported_v1(
        proposed_protocol_version: ProtocolVersion,
        committee: &Committee,
        capabilities: Vec<AuthorityCapabilitiesV1>,
        mut buffer_stake_bps: u64,
    ) -> Option<(ProtocolVersion, Digest, Vec<ObjectReference>)> {
        if buffer_stake_bps > 10000 {
            warn!("clamping buffer_stake_bps to 10000");
            buffer_stake_bps = 10000;
        }

        // For each validator, gather the protocol version and system packages that it
        // would like to upgrade to in the next epoch.
        let mut desired_upgrades: Vec<_> = capabilities
            .into_iter()
            .filter_map(|mut cap| {
                // A validator that lists no packages is voting against any change at all.
                if cap.available_system_packages.is_empty() {
                    return None;
                }

                cap.available_system_packages.sort();

                info!(
                    "validator {:?} supports {:?} with system packages: {:?}",
                    cap.authority.concise(),
                    cap.supported_protocol_versions,
                    cap.available_system_packages,
                );

                // A validator that only supports the current protocol version is also voting
                // against any change, because framework upgrades always require a protocol
                // version bump.
                cap.supported_protocol_versions
                    .get_version_digest(proposed_protocol_version)
                    .map(|digest| (digest, cap.available_system_packages, cap.authority))
            })
            .collect();

        // There can only be one set of votes that have a majority, find one if it
        // exists.
        desired_upgrades.sort();
        desired_upgrades
            .into_iter()
            .chunk_by(|(digest, packages, _authority)| (*digest, packages.clone()))
            .into_iter()
            .find_map(|((digest, packages), group)| {
                // should have been filtered out earlier.
                assert!(!packages.is_empty());

                let mut stake_aggregator: StakeAggregator<(), true> =
                    StakeAggregator::new(Arc::new(committee.clone()));

                for (_, _, authority) in group {
                    stake_aggregator.insert_generic(authority, ());
                }

                let total_votes = stake_aggregator.total_votes();
                let quorum_threshold = committee.quorum_threshold();
                let effective_threshold = committee.effective_threshold(buffer_stake_bps);

                info!(
                    protocol_config_digest = ?digest,
                    ?total_votes,
                    ?quorum_threshold,
                    ?buffer_stake_bps,
                    ?effective_threshold,
                    ?proposed_protocol_version,
                    ?packages,
                    "support for upgrade"
                );

                let has_support = total_votes >= effective_threshold;
                has_support.then_some((proposed_protocol_version, digest, packages))
            })
    }

    /// Selects the highest supported protocol version and system packages that
    /// the network has voted to upgrade to. If no upgrade is supported,
    /// returns the current protocol version and system packages.
    fn choose_protocol_version_and_system_packages_v1(
        current_protocol_version: ProtocolVersion,
        current_protocol_digest: Digest,
        committee: &Committee,
        capabilities: Vec<AuthorityCapabilitiesV1>,
        buffer_stake_bps: u64,
    ) -> (ProtocolVersion, Digest, Vec<ObjectReference>) {
        let mut next_protocol_version = current_protocol_version;
        let mut system_packages = vec![];
        let mut protocol_version_digest = current_protocol_digest;

        // Finds the highest supported protocol version and system packages by
        // incrementing the proposed protocol version by one until no further
        // upgrades are supported.
        while let Some((version, digest, packages)) = Self::is_protocol_version_supported_v1(
            next_protocol_version + 1,
            committee,
            capabilities.clone(),
            buffer_stake_bps,
        ) {
            next_protocol_version = version;
            protocol_version_digest = digest;
            system_packages = packages;
        }

        (
            next_protocol_version,
            protocol_version_digest,
            system_packages,
        )
    }

    /// Returns the indices of validators that support the given protocol
    /// version and digest. This includes both committee and non-committee
    /// validators based on their capabilities. Uses active validators
    /// instead of committee indices.
    fn get_validators_supporting_protocol_version(
        target_protocol_version: ProtocolVersion,
        target_digest: Digest,
        active_validators: &[AggregateAuthorityPublicKey],
        capabilities: &[AuthorityCapabilitiesV1],
    ) -> Vec<u64> {
        let mut eligible_validators = Vec::new();

        for capability in capabilities {
            // Check if this validator supports the target protocol version and digest
            if let Some(digest) = capability
                .supported_protocol_versions
                .get_version_digest(target_protocol_version)
            {
                if digest == target_digest {
                    // Find the validator's index in the active validators list
                    if let Some(index) = active_validators
                        .iter()
                        .position(|name| AuthorityName::from(name) == capability.authority)
                    {
                        eligible_validators.push(index as u64);
                    }
                }
            }
        }

        // Sort indices for deterministic behavior
        eligible_validators.sort();
        eligible_validators
    }

    /// Calculates the sum of weights for eligible validators that are part of
    /// the committee. Takes the indices from
    /// get_validators_supporting_protocol_version and maps them back
    /// to committee members to get their weights.
    fn calculate_eligible_validators_weight(
        eligible_validator_indices: &[u64],
        active_validators: &[AggregateAuthorityPublicKey],
        committee: &Committee,
    ) -> u64 {
        let mut total_weight = 0u64;

        for &index in eligible_validator_indices {
            let authority_pubkey = &active_validators[index as usize];
            // Check if this validator is in the committee and get their weight
            if let Some((_, weight)) = committee
                .members()
                .find(|(name, _)| *name == AuthorityName::from(authority_pubkey))
            {
                total_weight += weight;
            }
        }

        total_weight
    }

    /// Creates and execute the advance epoch transaction to effects without
    /// committing it to the database. The effects of the change epoch tx
    /// are only written to the database after a certified checkpoint has been
    /// formed and executed by CheckpointExecutor.
    ///
    /// When a framework upgraded has been decided on, but the validator does
    /// not have the new versions of the packages locally, the validator
    /// cannot form the ChangeEpochTx. In this case it returns Err,
    /// indicating that the checkpoint builder should give up trying to make the
    /// final checkpoint. As long as the network is able to create a certified
    /// checkpoint (which should be ensured by the capabilities vote), it
    /// will arrive via state sync and be executed by CheckpointExecutor.
    ///
    /// `scores` is indexed by authority index, see
    /// [`Committee::authority_index()`], as `Scoreboard::current_scores()`
    /// returns it. The transaction carries the scores in committee member
    /// index order, which is where Move reads them, so this is the one place
    /// that converts between the two orders.
    #[instrument(level = "error", skip_all)]
    pub async fn create_and_execute_advance_epoch_tx(
        &self,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        gas_cost_summary: &GasCostSummary,
        checkpoint: CheckpointSequenceNumber,
        epoch_start_timestamp_ms: CheckpointTimestamp,
        scores: Vec<u64>,
    ) -> CheckpointBuilderResult<(
        IotaSystemState,
        Option<SystemEpochInfoEvent>,
        TransactionEffects,
    )> {
        let mut txns = Vec::new();

        // Create the TransactionDenyRules object once: the epoch-start
        // configuration is identical on every validator, so the whole
        // committee injects (or skips) the kind together. If this epoch
        // change falls into safe mode the creation is dropped with it, the
        // object stays absent, and the next epoch end injects it again.
        if epoch_store.protocol_config().enable_pcool_flow()
            && epoch_store
                .epoch_start_config()
                .transaction_deny_rules_obj_initial_shared_version()
                .is_none()
        {
            txns.push(EndOfEpochTransactionKind::TransactionDenyRulesCreate);
        }

        let next_epoch = epoch_store.epoch() + 1;

        let buffer_stake_bps = epoch_store.get_effective_buffer_stake_bps();
        let authority_capabilities = epoch_store
            .get_capabilities_v1()
            .expect("read capabilities from db cannot fail");
        let (next_epoch_protocol_version, next_epoch_protocol_digest, next_epoch_system_packages) =
            Self::choose_protocol_version_and_system_packages_v1(
                epoch_store.protocol_version(),
                SupportedProtocolVersionsWithHashes::protocol_config_digest(
                    epoch_store.protocol_config(),
                ),
                epoch_store.committee(),
                authority_capabilities.clone(),
                buffer_stake_bps,
            );

        // since system packages are created during the current epoch, they should abide
        // by the rules of the current epoch, including the current epoch's max
        // Move binary format version
        let config = epoch_store.protocol_config();
        let binary_config = to_binary_config(config, None);
        let Some(next_epoch_system_package_bytes) = self
            .get_system_package_bytes(next_epoch_system_packages.clone(), &binary_config)
            .await
        else {
            debug_fatal!(
                "upgraded system packages {:?} are not locally available, cannot create \
                ChangeEpochTx. validator binary must be upgraded to the correct version!",
                next_epoch_system_packages
            );
            // the checkpoint builder will keep retrying forever when it hits this error.
            // Eventually, one of two things will happen:
            // - The operator will upgrade this binary to one that has the new packages locally, and
            //   this function will succeed.
            // - The final checkpoint will be certified by other validators, we will receive it via
            //   state sync, and execute it. This will upgrade the framework packages, reconfigure,
            //   and most likely shut down in the new epoch (this validator likely doesn't support
            //   the new protocol version, or else it should have had the packages.)
            return Err(CheckpointBuilderError::SystemPackagesMissing);
        };

        // Use ChangeEpochV3 or ChangeEpochV4 when the feature flags are enabled and
        // ChangeEpochV2 requirements are met
        if config.select_committee_from_eligible_validators() {
            // Get the list of eligible validators that support the target protocol version
            let active_validators = epoch_store.epoch_start_state().get_active_validators();

            let mut eligible_active_validators = (0..active_validators.len() as u64).collect();

            // Use validators supporting the target protocol version as eligible validators
            // in the next version if select_committee_supporting_next_epoch_version feature
            // flag is set to true.
            if config.select_committee_supporting_next_epoch_version() {
                eligible_active_validators = Self::get_validators_supporting_protocol_version(
                    next_epoch_protocol_version,
                    next_epoch_protocol_digest,
                    &active_validators,
                    &authority_capabilities,
                );

                // Calculate the total weight of eligible validators in the committee
                let eligible_validators_weight = Self::calculate_eligible_validators_weight(
                    &eligible_active_validators,
                    &active_validators,
                    epoch_store.committee(),
                );

                // Safety check: ensure eligible validators have enough stake
                // Use the same effective threshold calculation that was used to decide the
                // protocol version
                let committee = epoch_store.committee();
                let effective_threshold = committee.effective_threshold(buffer_stake_bps);

                if eligible_validators_weight < effective_threshold {
                    error!(
                        "Eligible validators weight {eligible_validators_weight} is less than effective threshold {effective_threshold}. \
                        This could indicate a bug in validator selection logic or inconsistency with protocol version decision.",
                    );
                    // Pass all active validator indices as eligible validators
                    // to perform selection among all of them.
                    eligible_active_validators = (0..active_validators.len() as u64).collect();
                }
            }

            // Use ChangeEpochV4 when the pass_validator_scores_to_advance_epoch feature
            // flag is enabled.
            if config.pass_validator_scores_to_advance_epoch() {
                txns.push(EndOfEpochTransactionKind::new_change_epoch_v4(
                    next_epoch,
                    next_epoch_protocol_version.as_u64(),
                    gas_cost_summary.storage_cost,
                    gas_cost_summary.computation_cost,
                    gas_cost_summary.computation_cost_burned,
                    gas_cost_summary.storage_rebate,
                    gas_cost_summary.non_refundable_storage_fee,
                    epoch_start_timestamp_ms,
                    next_epoch_system_package_bytes,
                    eligible_active_validators,
                    epoch_store.scores_for_advance_epoch(&scores),
                    config.adjust_rewards_by_score(),
                ));
            } else {
                txns.push(EndOfEpochTransactionKind::new_change_epoch_v3(
                    next_epoch,
                    next_epoch_protocol_version.as_u64(),
                    gas_cost_summary.storage_cost,
                    gas_cost_summary.computation_cost,
                    gas_cost_summary.computation_cost_burned,
                    gas_cost_summary.storage_rebate,
                    gas_cost_summary.non_refundable_storage_fee,
                    epoch_start_timestamp_ms,
                    next_epoch_system_package_bytes,
                    eligible_active_validators,
                ));
            }
        } else if config.protocol_defined_base_fee()
            && config.max_committee_members_count_as_option().is_some()
        {
            txns.push(EndOfEpochTransactionKind::new_change_epoch_v2(
                next_epoch,
                next_epoch_protocol_version.as_u64(),
                gas_cost_summary.storage_cost,
                gas_cost_summary.computation_cost,
                gas_cost_summary.computation_cost_burned,
                gas_cost_summary.storage_rebate,
                gas_cost_summary.non_refundable_storage_fee,
                epoch_start_timestamp_ms,
                next_epoch_system_package_bytes,
            ));
        } else {
            txns.push(EndOfEpochTransactionKind::new_change_epoch(
                next_epoch,
                next_epoch_protocol_version.as_u64(),
                gas_cost_summary.storage_cost,
                gas_cost_summary.computation_cost,
                gas_cost_summary.storage_rebate,
                gas_cost_summary.non_refundable_storage_fee,
                epoch_start_timestamp_ms,
                next_epoch_system_package_bytes,
            ));
        }

        let tx = VerifiedTransaction::new_end_of_epoch_transaction(txns);

        let executable_tx = VerifiedExecutableTransaction::new_from_checkpoint(
            tx.clone(),
            epoch_store.epoch(),
            checkpoint,
        );

        let tx_digest = executable_tx.digest();

        info!(
            ?next_epoch,
            ?next_epoch_protocol_version,
            ?next_epoch_system_packages,
            computation_cost=?gas_cost_summary.computation_cost,
            computation_cost_burned=?gas_cost_summary.computation_cost_burned,
            storage_cost=?gas_cost_summary.storage_cost,
            storage_rebate=?gas_cost_summary.storage_rebate,
            non_refundable_storage_fee=?gas_cost_summary.non_refundable_storage_fee,
            ?tx_digest,
            "Creating advance epoch transaction"
        );

        fail_point_async!("change_epoch_tx_delay");
        let tx_lock = epoch_store.acquire_tx_lock(tx_digest);

        // The tx could have been executed by state sync already - if so simply return
        // an error. The checkpoint builder will shortly be terminated by
        // reconfiguration anyway.
        if self
            .get_transaction_cache_reader()
            .try_is_tx_already_executed(tx_digest)?
        {
            warn!("change epoch tx has already been executed via state sync");
            return Err(CheckpointBuilderError::ChangeEpochTxAlreadyExecuted);
        }

        let execution_guard = self.execution_lock_for_executable_transaction(&executable_tx)?;

        // We must manually assign the shared object versions to the transaction before
        // executing it. This is because we do not sequence end-of-epoch
        // transactions through consensus.
        let assigned_versions = epoch_store.assign_shared_object_versions_idempotent(
            self.get_object_cache_reader().as_ref(),
            std::iter::once(&Schedulable::Transaction(&executable_tx)),
        )?;

        assert_eq!(assigned_versions.0.len(), 1);
        let assigned_versions = assigned_versions.0.into_iter().next().unwrap().1;

        let (input_objects, _) = self.read_objects_for_execution(
            &tx_lock,
            &executable_tx,
            assigned_versions,
            epoch_store,
        )?;

        let (temporary_store, effects, _execution_error_opt, _, _) = self.execute_transaction(
            &execution_guard,
            &executable_tx,
            input_objects,
            vec![],
            &AttestationSource::Unattested,
            epoch_store,
        )?;
        let system_obj = get_iota_system_state(&temporary_store.written)
            .expect("change epoch tx must write to system object");
        // Find the SystemEpochInfoEvent emitted by the advance_epoch transaction.
        let system_epoch_info_event = temporary_store
            .events
            .0
            .into_iter()
            .find(|event| event.is_system_epoch_info_event())
            .map(SystemEpochInfoEvent::from);
        // The system epoch info event can be `None` in case if the `advance_epoch`
        // Move function call failed and was executed in the safe mode.
        assert!(system_epoch_info_event.is_some() || system_obj.safe_mode());

        // We must write tx and effects to the state sync tables so that state sync is
        // able to deliver to the transaction to CheckpointExecutor after it is
        // included in a certified checkpoint.
        self.get_state_sync_store()
            .try_insert_transaction_and_effects(&tx, &effects)?;

        info!(
            "Effects summary of the change epoch transaction: {:?}",
            effects.summary_for_debug()
        );
        epoch_store.record_checkpoint_builder_is_safe_mode_metric(system_obj.safe_mode());
        // The change epoch transaction cannot fail to execute.
        assert!(effects.status().is_success());
        Ok((system_obj, system_epoch_info_event, effects))
    }

    /// This function is called at the very end of the epoch.
    /// This step is required before updating new epoch in the db and calling
    /// reopen_epoch_db.
    #[instrument(level = "error", skip_all)]
    async fn revert_uncommitted_epoch_transactions(
        &self,
        epoch_store: &AuthorityPerEpochStore,
    ) -> IotaResult {
        {
            let state = epoch_store.get_reconfig_state_write_lock_guard();
            if state.should_accept_user_certs() {
                // Need to change this so that consensus adapter do not accept certificates from
                // user. This can happen if our local validator did not initiate
                // epoch change locally, but 2f+1 nodes already concluded the
                // epoch.
                //
                // This lock is essentially a barrier (in the certificate mode only) for
                // `epoch_store.pending_consensus_certificates` table we are reading on the line
                // after this block
                epoch_store.close_user_certs(state);
            }
            // lock is dropped here
        }

        // In the P-COOL flow, the list of pending consensus certificates is
        // always empty, so the reverting below is only for the certificate mode.
        if !epoch_store.protocol_config().enable_pcool_flow() {
            let pending_certificates = epoch_store.pending_consensus_certificates();
            info!(
                "Reverting {} locally executed transactions that was not included in the epoch: \
                    {:?}",
                pending_certificates.len(),
                pending_certificates,
            );
            for digest in pending_certificates {
                if epoch_store.is_transaction_executed_in_checkpoint(&digest)? {
                    info!(
                        "Not reverting pending consensus transaction {:?} - it was included in \
                            checkpoint",
                        digest
                    );
                    continue;
                }
                info!("Reverting {:?} at the end of epoch", digest);
                epoch_store.revert_executed_transaction(&digest)?;
                self.get_reconfig_api().try_revert_state_update(&digest)?;
            }
            info!("All uncommitted local transactions reverted");
        } else {
            info!("P-COOL mode: skipping revert of uncommitted epoch transactions");
        }

        Ok(())
    }

    #[instrument(level = "error", skip_all)]
    async fn reopen_epoch_db(
        &self,
        cur_epoch_store: &AuthorityPerEpochStore,
        new_committee: Committee,
        epoch_start_configuration: EpochStartConfiguration,
        expensive_safety_check_config: &ExpensiveSafetyCheckConfig,
        epoch_last_checkpoint: CheckpointSequenceNumber,
    ) -> IotaResult<Arc<AuthorityPerEpochStore>> {
        let new_epoch = new_committee.epoch;
        info!(new_epoch = ?new_epoch, "re-opening AuthorityEpochTables for new epoch");
        assert_eq!(
            epoch_start_configuration.epoch_start_state().epoch(),
            new_committee.epoch
        );
        fail_point!("before-open-new-epoch-store");
        let new_epoch_store = cur_epoch_store.new_at_next_epoch(
            self.name,
            new_committee,
            epoch_start_configuration,
            self.get_backing_package_store().clone(),
            expensive_safety_check_config,
            epoch_last_checkpoint,
        )?;
        self.epoch_store.store(new_epoch_store.clone());
        Ok(new_epoch_store)
    }

    /// Resolves the account's `AuthenticatorFunctionRef` on the execution path,
    /// where the certificate has already passed validation before consensus.
    ///
    /// A deleted or cancelled account object is not an error here: its version
    /// is returned so execution can proceed and surface the proper effect
    /// (e.g. `InputObjectDeleted` or a shared-object congestion cancellation).
    ///
    /// # Errors
    ///
    /// Any failure the check finds with the transaction, as the error the
    /// transaction fails with, with the original error as the source:
    /// [`ExecutionErrorKind::AuthenticatorFunctionNotFound`] when the account
    /// has no authenticator function field or the field cannot be read, and
    /// [`ExecutionErrorKind::AccountNotSharedObject`] when the account is not a
    /// shared object.
    ///
    /// # Panics
    ///
    /// When the store cannot be read: that says nothing about the transaction,
    /// so nobody can be charged for it, and effects written here would differ
    /// from the other validators'.
    fn check_move_account_for_execution(
        &self,
        auth_account_object_id: ObjectId,
        auth_account_object_seq_number: Option<Version>,
        auth_account_object_digest: Option<ObjectDigest>,
        account_object: ObjectReadResult,
        signer: &Address,
        protocol_config: &ProtocolConfig,
    ) -> Result<AuthenticatorFunctionRefForExecution, ExecutionError> {
        match self.check_move_account(
            auth_account_object_id,
            auth_account_object_seq_number,
            auth_account_object_digest,
            account_object,
            signer,
            true,
            protocol_config,
        ) {
            Ok(function_ref) => Ok(function_ref),
            Err(MoveAccountCheckError::Input(input_error)) => {
                let status = match &input_error {
                    UserInputError::MoveAuthenticatorNotFound {
                        account_object_id, ..
                    }
                    | UserInputError::InvalidAuthenticatorFunctionRefField { account_object_id } => {
                        ExecutionErrorKind::AuthenticatorFunctionNotFound {
                            object_id: *account_object_id,
                        }
                    }
                    // Since protocol version 36, only a shared account named with
                    // an immutable or owned reference reaches the digest
                    // comparison. The fix is the same as for the other two: name
                    // the account as a shared object.
                    UserInputError::AccountObjectNotSupported { object_id }
                    | UserInputError::ImmutableAccountObjectNotSupported { object_id }
                    | UserInputError::InvalidAccountObjectDigest { object_id, .. } => {
                        ExecutionErrorKind::AccountNotSharedObject {
                            object_id: *object_id,
                        }
                    }
                    // The check produces nothing else today. A failure added to
                    // it gets this status until it is given one of its own.
                    _ => ExecutionErrorKind::FunctionNotFound,
                };
                Err(ExecutionError::new_with_source(status, input_error))
            }
            Err(MoveAccountCheckError::Storage(storage_error)) => {
                panic!("failed to read the store while checking a Move account: {storage_error}")
            }
        }
    }

    /// Resolves the account's `AuthenticatorFunctionRef` on the validation
    /// (signing) path, rejecting the transaction when the account object was
    /// deleted or belongs to a cancelled transaction.
    fn check_move_account_for_validation(
        &self,
        auth_account_object_id: ObjectId,
        auth_account_object_seq_number: Option<Version>,
        auth_account_object_digest: Option<ObjectDigest>,
        account_object: ObjectReadResult,
        signer: &Address,
        protocol_config: &ProtocolConfig,
    ) -> IotaResult<AuthenticatorFunctionRefForExecution> {
        self.check_move_account(
            auth_account_object_id,
            auth_account_object_seq_number,
            auth_account_object_digest,
            account_object,
            signer,
            false,
            protocol_config,
        )
        .map_err(IotaError::from)
    }

    /// Checks whether `authenticator` unlocks a valid Move account and returns
    /// the account-related `AuthenticatorFunctionRef`. Where the protocol
    /// config requires it, the account object must be shared, so that a
    /// transaction carrying a `MoveAuthenticator` always has a shared input
    /// and is ordered by consensus. When `is_execution` is
    /// set, a deleted or cancelled account object yields its version instead of
    /// an error, so execution can proceed to the proper effect. Prefer the
    /// `check_move_account_for_execution` / `check_move_account_for_validation`
    /// wrappers over calling this directly.
    ///
    /// # Errors
    ///
    /// [`MoveAccountCheckError::Input`] when the account fails a check, and
    /// [`MoveAccountCheckError::Storage`] when the store cannot be read. The
    /// error type is what lets the execution path distinguish the two, so a
    /// new kind of failure here has to be added to it.
    fn check_move_account(
        &self,
        auth_account_object_id: ObjectId,
        auth_account_object_seq_number: Option<Version>,
        auth_account_object_digest: Option<ObjectDigest>,
        account_object: ObjectReadResult,
        signer: &Address,
        is_execution: bool,
        protocol_config: &ProtocolConfig,
    ) -> Result<AuthenticatorFunctionRefForExecution, MoveAccountCheckError> {
        let auth_account_object_seq_number = match (&account_object.object, is_execution) {
            // In any case, if the account object is loaded, we can check its version and digest.
            // Then we return the version of the account object to be used for reading the
            // authenticator function ref dynamic field.
            (ObjectReadResultKind::Object(object), _) => {
                let account_object_addr = Address::from(auth_account_object_id);
                fp_ensure!(
                    signer == &account_object_addr,
                    UserInputError::IncorrectUserSignature {
                        error: format!("Move authenticator is trying to unlock {account_object_addr:?}, but given signer address is {signer:?}")
                    }
                    .into()
                );

                if protocol_config.reject_immutable_account_objects() {
                    fp_ensure!(
                        !object.is_immutable(),
                        UserInputError::ImmutableAccountObjectNotSupported {
                            object_id: auth_account_object_id
                        }
                        .into()
                    );
                }

                fp_ensure!(
                    object.is_shared() || object.is_immutable(),
                    UserInputError::AccountObjectNotSupported {
                        object_id: auth_account_object_id
                    }
                    .into()
                );

                let auth_account_object_seq_number =
                    if let Some(expected_version) = auth_account_object_seq_number {
                        let account_object_version = object.version();

                        fp_ensure!(
                            account_object_version == expected_version,
                            UserInputError::AccountObjectVersionMismatch {
                                object_id: auth_account_object_id,
                                expected_version,
                                actual_version: account_object_version,
                            }
                            .into()
                        );

                        expected_version
                    } else {
                        object.version()
                    };

                if let Some(expected_digest) = auth_account_object_digest {
                    let account_object_digest = object.digest();
                    fp_ensure!(
                        account_object_digest == expected_digest,
                        UserInputError::InvalidAccountObjectDigest {
                            object_id: auth_account_object_id,
                            expected_digest,
                            actual_digest: account_object_digest,
                        }
                        .into()
                    );
                }

                Ok(auth_account_object_seq_number)
            }
            // If the account object is not loaded because it was deleted, we return the error in
            // the case in which we are not executing the transaction right after.
            (ObjectReadResultKind::DeletedSharedObject(version, digest), false) => {
                Err(UserInputError::AccountObjectDeleted {
                    account_id: account_object.id(),
                    account_version: *version,
                    transaction_digest: *digest,
                })
            }
            // If the account object is not loaded because the transaction was canceled, we return
            // the error in the case in which we are not executing the transaction right
            // after.
            (ObjectReadResultKind::CancelledTransactionObject(version), false) => {
                Err(UserInputError::AccountObjectInCanceledTransaction {
                    account_id: account_object.id(),
                    account_version: *version,
                })
            }
            // If the account object is not loaded because it was deleted, we return the version in
            // the case in which we are executing the transaction right after.
            // This version is used to read the authenticator function ref dynamic field because it
            // is greater than the version of the child dynamic field.
            (ObjectReadResultKind::DeletedSharedObject(version, _), true) => Ok(*version),
            // If the account object is not loaded because the transaction was canceled, we return
            // the version in the case in which we are executing the transaction right
            // after. This version is used to read the authenticator function ref
            // dynamic field because it is greater than the version of the child dynamic
            // field.
            (ObjectReadResultKind::CancelledTransactionObject(version), true) => Ok(*version),
            // A transaction validated post-consensus at a commit leaves its account
            // to execution, which reads it, so no check gets an unread account.
            (ObjectReadResultKind::UnreadSharedObject, _) => unreachable!(
                "only post-consensus validation at a commit lists an unread shared object, and \
                    it leaves the account to execution"
            ),
        }?;

        let authenticator_function_ref_field_id =
            derive_authenticator_function_ref_v1_dynamic_field_id(auth_account_object_id)?;

        let authenticator_function_ref_field_obj = self
            .get_object_cache_reader()
            .try_find_object_lt_or_eq_version(
                authenticator_function_ref_field_id,
                auth_account_object_seq_number,
            )
            .map_err(MoveAccountCheckError::Storage)?;

        if let Some(authenticator_function_ref_field_obj) = authenticator_function_ref_field_obj {
            Ok(authenticator_function_ref_v1_from_dynamic_field_object(
                auth_account_object_id,
                &authenticator_function_ref_field_obj,
            )?)
        } else {
            Err(UserInputError::MoveAuthenticatorNotFound {
                authenticator_function_ref_id: authenticator_function_ref_field_id,
                account_object_id: auth_account_object_id,
                account_object_version: auth_account_object_seq_number,
            }
            .into())
        }
    }

    /// Shared validation pipeline for `handle_transaction_validation_checks`
    /// and `attest_transaction`. Runs, in order:
    ///   1. transaction deny checks
    ///   2. input object loading (transaction + per-authenticator + account)
    ///   3. `MoveAuthenticator` collection
    ///   4. input checks (gas budget covers transaction + authenticators)
    ///   5. coin deny list check
    ///
    /// Keep this helper as the single source of truth so the two callers
    /// cannot drift. Raw inputs are cloned and returned only on the
    /// `attest_transaction` path (`is_execute_transaction_to_effects`), where
    /// the MoveAuthenticator path needs them; the clone is skipped for
    /// `handle_transaction_validation_checks`, which ignores them.
    fn run_validation_checks<'a>(
        &self,
        transaction: &'a VerifiedTransaction,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        deny_config: &dyn DenyRuleConfig,
        is_execute_transaction_to_effects: bool,
    ) -> IotaResult<ValidationOutputs<'a>> {
        let protocol_config = epoch_store.protocol_config();
        let reference_gas_price = epoch_store.reference_gas_price();
        let epoch = epoch_store.epoch();
        let tx = transaction.data().transaction();

        // Step 1: deny checks.
        // Note: the deny checks may do redundant package loads but:
        // - they only load packages when there is an active package deny map
        // - the loads are cached anyway
        iota_transaction_checks::deny::check_transaction_for_validation(
            tx,
            transaction.signatures(),
            &transaction
                .input_objects(protocol_config.move_authenticator_type_arg_packages_as_inputs())?,
            &tx.receiving_objects(),
            deny_config,
            self.get_backing_package_store().as_ref(),
        )?;

        // Here rather than in `handle_transaction_validation_checks`, so that
        // admission with validator attestation runs the account checks too.
        self.check_claimed_address_not_in_store(tx)?;
        self.check_plain_signed_addresses_not_in_store(transaction.data(), protocol_config)?;

        // Step 2: load all input objects (including authenticator + account).
        let (tx_input_objects, tx_receiving_objects, per_authenticator_inputs) =
            self.read_objects_for_validation(transaction, epoch, protocol_config)?;

        // Step 3: get Move authenticators.
        let move_authenticators = transaction.move_authenticators();

        // Step 4: check inputs (validates gas budget covers auth + tx). When
        // `is_execute_transaction_to_effects` is true (attest_transaction), the
        // gas budget is metered for full execution; otherwise (signing) it only
        // covers authentication.
        //
        // Only the attest_transaction path consumes the raw per-authenticator
        // inputs from `ValidationOutputs` (to recover each
        // `AuthenticatorFunctionRefForExecution`);
        // `handle_transaction_validation_checks` discards them. So only clone
        // for the output when we actually need it, and move the original into
        // the input check otherwise.
        let per_authenticator_inputs_for_output = if is_execute_transaction_to_effects {
            per_authenticator_inputs.clone()
        } else {
            Vec::new()
        };
        let (gas_status, tx_checked_input_objects, per_authenticator_checked_inputs) = self
            .check_transaction_inputs_for_validation(
                protocol_config,
                reference_gas_price,
                tx,
                tx_input_objects,
                &tx_receiving_objects,
                &move_authenticators,
                per_authenticator_inputs,
                VerifierLimitsSource::NodeConfig(&self.config.verifier_signing_config),
                is_execute_transaction_to_effects,
            )?;

        // Move authenticators cannot use owned objects, so their inputs never
        // acquire owned-object locks.
        debug_assert!(
            per_authenticator_checked_inputs
                .iter()
                .all(|(objects, _)| objects.inner().filter_owned_objects().is_empty()),
            "Move authenticator input objects must not contain owned objects"
        );

        // The package holding each authenticate function is known only now that the
        // `AuthenticatorFunctionRef`s are loaded, so the deny-list check for it
        // stands apart from the one above. It must stay ahead of two things: the
        // filtering below, which drops authenticators that do not run
        // pre-consensus, so that every authenticator is covered; and the
        // authenticator execution itself, so that a denied package is never run.
        if protocol_config.deny_authenticator_packages() {
            iota_transaction_checks::deny::check_authenticator_packages(
                deny_config,
                per_authenticator_checked_inputs
                    .iter()
                    .map(|(_, authenticator_function_ref)| authenticator_function_ref),
                self.get_backing_package_store().as_ref(),
            )?;
        }

        // Step 5: coin deny list. Pass raw `&InputObjects` (the deny-list
        // check only reads coin types and does not need the
        // `CheckedInputObjects` type-state — which is still enforced fresh
        // at `check_certificate_input` in `execute_transaction`).
        let per_authenticator_input_objects: Vec<&InputObjects> = per_authenticator_checked_inputs
            .iter()
            .map(|i| i.0.inner())
            .collect();
        check_coin_deny_list_v1(
            tx.sender(),
            tx_checked_input_objects.inner(),
            &tx_receiving_objects,
            &per_authenticator_input_objects,
            &self.get_object_store(),
        )?;

        Ok(ValidationOutputs {
            per_authenticator_inputs: per_authenticator_inputs_for_output,
            move_authenticators,
            gas_status,
            tx_checked_input_objects,
            per_authenticator_checked_inputs,
        })
    }

    #[allow(clippy::type_complexity)]
    fn read_objects_for_validation(
        &self,
        transaction: &VerifiedTransaction,
        epoch: u64,
        protocol_config: &ProtocolConfig,
    ) -> IotaResult<(
        InputObjects,
        ReceivingObjects,
        Vec<(InputObjects, ObjectReadResult)>,
    )> {
        let (input_objects, tx_receiving_objects) = self.input_loader.read_objects_for_signing(
            Some(transaction.digest()),
            &transaction.collect_all_input_object_kind_for_reading(
                protocol_config.move_authenticator_type_arg_packages_as_inputs(),
            )?,
            &transaction.data().transaction().receiving_objects(),
            epoch,
        )?;

        transaction
            .split_input_objects_into_groups_for_reading(input_objects)
            .map(|(tx_input_objects, per_authenticator_inputs)| {
                (
                    tx_input_objects,
                    tx_receiving_objects,
                    per_authenticator_inputs,
                )
            })
    }

    /// Like [`Self::read_objects_for_validation`], but for post-consensus
    /// validation at the commit `reader` was built for. Every input and every
    /// receiving object comes from the commit-indexed reader, the inputs
    /// first, so the first of them that decides is reported as at admission.
    fn read_objects_for_validation_at_commit(
        &self,
        reader: &CommitIndexedReader,
        transaction: &VerifiedTransaction,
        protocol_config: &ProtocolConfig,
    ) -> IotaResult<ValidationInputsAtCommit> {
        let input_objects = match self.input_loader.read_objects_at_commit(
            reader,
            &transaction.collect_all_input_object_kind_for_reading(
                protocol_config.move_authenticator_type_arg_packages_as_inputs(),
            )?,
        )? {
            InputResolution::Loaded(input_objects) => input_objects,
            InputResolution::Drop(kind, reason) => {
                return Ok(ValidationInputsAtCommit::Drop(kind, reason));
            }
            InputResolution::Missing(kind, reason) => {
                return Ok(ValidationInputsAtCommit::Missing(kind, reason));
            }
        };
        let tx_receiving_objects = match self.input_loader.read_receiving_objects_at_commit(
            reader,
            &transaction.data().transaction().receiving_objects(),
        )? {
            ReceivingObjectsResolution::Loaded(receiving_objects) => receiving_objects,
            ReceivingObjectsResolution::Drop(kind, reason) => {
                return Ok(ValidationInputsAtCommit::Drop(kind, reason));
            }
            ReceivingObjectsResolution::Missing(kind, reason) => {
                return Ok(ValidationInputsAtCommit::Missing(kind, reason));
            }
        };

        let (tx_input_objects, per_authenticator_inputs) =
            transaction.split_input_objects_into_groups_for_reading(input_objects)?;
        Ok(ValidationInputsAtCommit::Loaded {
            tx_input_objects,
            tx_receiving_objects,
            per_authenticator_inputs,
        })
    }

    #[allow(clippy::type_complexity)]
    fn check_transaction_inputs_for_validation(
        &self,
        protocol_config: &ProtocolConfig,
        reference_gas_price: u64,
        tx: &Transaction,
        tx_input_objects: InputObjects,
        tx_receiving_objects: &ReceivingObjects,
        move_authenticators: &Vec<&MoveAuthenticator>,
        per_authenticator_inputs: Vec<(InputObjects, ObjectReadResult)>,
        verifier_limits_source: VerifierLimitsSource<'_>,
        is_execute_transaction_to_effects: bool,
    ) -> IotaResult<(
        IotaGasStatus,
        CheckedInputObjects,
        Vec<(CheckedInputObjects, AuthenticatorFunctionRef)>,
    )> {
        let authenticator_gas_budget = if move_authenticators.is_empty() {
            0
        } else {
            // `max_auth_gas` is used here as a Move authenticator gas budget until it is
            // not a part of the transaction data.
            protocol_config.max_auth_gas()
        };

        debug_assert_eq!(
            move_authenticators.len(),
            per_authenticator_inputs.len(),
            "Move authenticators amount must match the number of authenticator inputs"
        );

        let per_authenticator_checked_inputs = move_authenticators
            .iter()
            .zip(per_authenticator_inputs)
            .map(
                |(move_authenticator, (authenticator_input_objects, account_object))| {
                    // Check basic `object_to_authenticate` preconditions and get its components.
                    let (
                        auth_account_object_id,
                        auth_account_object_seq_number,
                        auth_account_object_digest,
                    ) = move_authenticator.object_to_authenticate_components()?;

                    let signer = move_authenticator.address();

                    // Make sure the signer is a Move account.
                    let AuthenticatorFunctionRefForExecution {
                        authenticator_function_ref,
                        ..
                    } = self.check_move_account_for_validation(
                        auth_account_object_id,
                        auth_account_object_seq_number,
                        auth_account_object_digest,
                        account_object,
                        &signer,
                        protocol_config,
                    )?;

                    // Check the MoveAuthenticator input objects.
                    let authenticator_checked_input_objects =
                        iota_transaction_checks::check_move_authenticator_input_for_validation(
                            authenticator_input_objects,
                        )?;

                    Ok((
                        authenticator_checked_input_objects,
                        authenticator_function_ref,
                    ))
                },
            )
            .collect::<IotaResult<Vec<_>>>()?;

        // Check the transaction inputs.
        let (gas_status, tx_checked_input_objects) =
            iota_transaction_checks::check_transaction_input(
                protocol_config,
                reference_gas_price,
                tx,
                tx_input_objects,
                tx_receiving_objects,
                &self.metrics.bytecode_verifier_metrics,
                verifier_limits_source,
                authenticator_gas_budget,
                is_execute_transaction_to_effects,
                InputCheckRules::STRICT,
            )?;

        Ok((
            gas_status,
            tx_checked_input_objects,
            per_authenticator_checked_inputs,
        ))
    }

    /// Like [`Self::check_transaction_inputs_for_validation`], but for
    /// post-consensus validation at a commit. One difference: the Move
    /// account is not resolved here, only the authenticator's inputs are
    /// checked, so no function reference comes back. The receiving objects,
    /// read through the commit-indexed reader, get the same checks as at
    /// admission.
    fn check_transaction_inputs_at_commit(
        &self,
        protocol_config: &ProtocolConfig,
        reference_gas_price: u64,
        tx: &Transaction,
        tx_input_objects: InputObjects,
        tx_receiving_objects: &ReceivingObjects,
        move_authenticators: &[&MoveAuthenticator],
        per_authenticator_inputs: Vec<(InputObjects, ObjectReadResult)>,
        verifier_limits_source: VerifierLimitsSource<'_>,
    ) -> IotaResult<CheckedValidationInputs> {
        let authenticator_gas_budget = if move_authenticators.is_empty() {
            0
        } else {
            protocol_config.max_auth_gas()
        };

        debug_assert_eq!(
            move_authenticators.len(),
            per_authenticator_inputs.len(),
            "Move authenticators amount must match the number of authenticator inputs"
        );

        // The account object is among the authenticator's inputs. An account
        // named as a shared object was decided by the reader from its rows,
        // which drop the transaction when the object was not created shared.
        // An account named as an immutable-or-owned input was read at the
        // version the transaction names, and this check rejects one owned by
        // an address or by another object. An immutable account is not
        // rejected here. Looking up the account's authenticator function is
        // left to execution.
        let per_authenticator_checked_inputs = per_authenticator_inputs
            .into_iter()
            .map(|(authenticator_input_objects, _account_object)| {
                iota_transaction_checks::check_move_authenticator_input_for_validation(
                    authenticator_input_objects,
                )
            })
            .collect::<IotaResult<Vec<_>>>()?;

        // The gas status only meters an authenticator run, which does not happen here.
        let (_gas_status, tx_checked_input_objects) =
            iota_transaction_checks::check_transaction_input(
                protocol_config,
                reference_gas_price,
                tx,
                tx_input_objects,
                tx_receiving_objects,
                &self.metrics.bytecode_verifier_metrics,
                verifier_limits_source,
                authenticator_gas_budget,
                false,
                InputCheckRules::STRICT,
            )?;

        Ok((tx_checked_input_objects, per_authenticator_checked_inputs))
    }

    #[cfg(test)]
    pub(crate) fn iter_live_object_set_for_testing(
        &self,
    ) -> impl Iterator<Item = authority_store_tables::LiveObject> + '_ {
        self.get_global_state_hash_store()
            .iter_cached_live_object_set_for_testing()
            .map(|live_object| live_object.expect("reading the live object set cannot fail"))
    }

    #[cfg(test)]
    pub(crate) fn shutdown_execution_for_test(&self) {
        self.tx_execution_shutdown
            .lock()
            .take()
            .unwrap()
            .send(())
            .unwrap();
    }

    /// NOTE: this function is only to be used for fuzzing and testing. Never
    /// use in prod
    pub async fn insert_objects_unsafe_for_testing_only(&self, objects: &[Object]) {
        self.get_reconfig_api().bulk_insert_genesis_objects(objects);
        self.get_object_cache_reader()
            .force_reload_system_packages(&BuiltInFramework::all_package_ids());
        self.get_reconfig_api()
            .clear_state_end_of_epoch(&self.execution_lock_for_reconfiguration().await);
    }
}

pub struct RandomnessRoundReceiver {
    authority_state: Arc<AuthorityState>,
    randomness_rx: mpsc::Receiver<(EpochId, RandomnessRound, Vec<u8>)>,
}

impl RandomnessRoundReceiver {
    pub fn spawn(
        authority_state: Arc<AuthorityState>,
        randomness_rx: mpsc::Receiver<(EpochId, RandomnessRound, Vec<u8>)>,
    ) -> JoinHandle<()> {
        let rrr = RandomnessRoundReceiver {
            authority_state,
            randomness_rx,
        };
        spawn_monitored_task!(rrr.run())
    }

    async fn run(mut self) {
        info!("RandomnessRoundReceiver event loop started");

        loop {
            tokio::select! {
                maybe_recv = self.randomness_rx.recv() => {
                    if let Some((epoch, round, bytes)) = maybe_recv {
                        self.handle_new_randomness(epoch, round, bytes).await;
                    } else {
                        break;
                    }
                },
            }
        }

        info!("RandomnessRoundReceiver event loop ended");
    }

    #[instrument(level = "debug", skip_all, fields(?epoch, ?round))]
    async fn handle_new_randomness(&self, epoch: EpochId, round: RandomnessRound, bytes: Vec<u8>) {
        fail_point_async!("randomness-delay");

        let epoch_store = self.authority_state.load_epoch_store_one_call_per_task();
        if epoch_store.epoch() != epoch {
            warn!(
                "dropping randomness for epoch {epoch}, round {round}, because we are in epoch {}",
                epoch_store.epoch()
            );
            return;
        }
        let key = TransactionKey::RandomnessRound(epoch, round);
        let transaction = VerifiedTransaction::new_randomness_state_update(
            epoch,
            round,
            bytes,
            epoch_store
                .epoch_start_config()
                .randomness_obj_initial_shared_version(),
        );
        debug!(
            "created randomness state update transaction with digest: {:?}",
            transaction.digest()
        );
        let transaction = VerifiedExecutableTransaction::new_system(transaction, epoch);
        let digest = *transaction.digest();

        // Randomness state updates contain the full bls signature for the random round,
        // which cannot necessarily be reconstructed again later. Therefore we must
        // immediately persist this transaction. If we crash before its outputs
        // are committed, this ensures we will be able to re-execute it.
        self.authority_state
            .get_cache_commit()
            .persist_transaction(&transaction);

        // Notify the scheduler that the transaction key now has a known digest
        if epoch_store.insert_tx_key(key, digest).is_err() {
            warn!("epoch ended while handling new randomness");
        }

        // TODO: delete this when transaction manager is deleted
        match self.authority_state.execution_scheduler().as_ref() {
            ExecutionSchedulerWrapper::ExecutionScheduler(_) => {}
            ExecutionSchedulerWrapper::TransactionManager(manager) => {
                // Notifies transaction manager about transaction and output objects
                // committed. This provides necessary information to transaction manager
                // to start executing additional ready transactions.
                manager.notify_transaction_key(&epoch_store, key, digest);
            }
        }

        let authority_state = self.authority_state.clone();
        spawn_monitored_task!(async move {
            // Wait for transaction execution in a separate task, to avoid deadlock in case
            // of out-of-order randomness generation. (Each
            // RandomnessStateUpdate depends on the output of the
            // RandomnessStateUpdate from the previous round.)
            //
            // We set a very long timeout so that in case this gets stuck for some reason,
            // the validator will eventually crash rather than continuing in a
            // zombie mode.
            const RANDOMNESS_STATE_UPDATE_EXECUTION_TIMEOUT: Duration = Duration::from_secs(300);
            let result = tokio::time::timeout(
                RANDOMNESS_STATE_UPDATE_EXECUTION_TIMEOUT,
                authority_state
                    .get_transaction_cache_reader()
                    .try_notify_read_executed_effects(
                        "RandomnessRoundReceiver::notify_read_executed_effects_first",
                        &[digest],
                    ),
            )
            .await;
            let result = match result {
                Ok(result) => result,
                Err(_) => {
                    if cfg!(debug_assertions) {
                        // Crash on randomness update execution timeout in debug builds.
                        panic!(
                            "randomness state update transaction execution timed out at epoch {epoch}, round {round}"
                        );
                    }
                    warn!(
                        "randomness state update transaction execution timed out at epoch {epoch}, round {round}"
                    );
                    // Continue waiting as long as necessary in non-debug builds.
                    authority_state
                        .get_transaction_cache_reader()
                        .try_notify_read_executed_effects(
                            "RandomnessRoundReceiver::notify_read_executed_effects_second",
                            &[digest],
                        )
                        .await
                }
            };

            let mut effects = result.unwrap_or_else(|_| panic!("failed to get effects for randomness state update transaction at epoch {epoch}, round {round}"));
            let effects = effects.pop().expect("should return effects");
            if *effects.status() != ExecutionStatus::Success {
                fatal!(
                    "failed to execute randomness state update transaction at epoch {epoch}, round {round}: {effects:?}"
                );
            }
            debug!(
                "successfully executed randomness state update transaction at epoch {epoch}, round {round}"
            );
        });
    }
}

#[async_trait]
impl TransactionKeyValueStoreTrait for AuthorityState {
    async fn multi_get(
        &self,
        transaction_keys: &[TransactionDigest],
        effects_keys: &[TransactionDigest],
    ) -> IotaResult<KVStoreTransactionData> {
        let txns = if !transaction_keys.is_empty() {
            self.get_transaction_cache_reader()
                .try_multi_get_transaction_blocks(transaction_keys)?
                .into_iter()
                .map(|t| t.map(|t| (*t).clone().into_inner()))
                .collect()
        } else {
            vec![]
        };

        let fx = if !effects_keys.is_empty() {
            self.get_transaction_cache_reader()
                .try_multi_get_executed_effects(effects_keys)?
        } else {
            vec![]
        };

        Ok((txns, fx))
    }

    async fn multi_get_checkpoints(
        &self,
        checkpoint_summaries: &[CheckpointSequenceNumber],
        checkpoint_contents: &[CheckpointSequenceNumber],
        checkpoint_summaries_by_digest: &[CheckpointDigest],
    ) -> IotaResult<(
        Vec<Option<CertifiedCheckpointSummary>>,
        Vec<Option<CheckpointContents>>,
        Vec<Option<CertifiedCheckpointSummary>>,
    )> {
        // TODO: use multi-get methods if it ever becomes important (unlikely)
        let mut summaries = Vec::with_capacity(checkpoint_summaries.len());
        let store = self.get_checkpoint_store();
        for seq in checkpoint_summaries {
            let checkpoint = store
                .get_checkpoint_by_sequence_number(*seq)?
                .map(|c| c.into_inner());

            summaries.push(checkpoint);
        }

        let mut contents = Vec::with_capacity(checkpoint_contents.len());
        for seq in checkpoint_contents {
            let checkpoint = store
                .get_checkpoint_by_sequence_number(*seq)?
                .and_then(|summary| {
                    store
                        .get_checkpoint_contents(&summary.contents_digest)
                        .expect("db read cannot fail")
                });
            contents.push(checkpoint);
        }

        let mut summaries_by_digest = Vec::with_capacity(checkpoint_summaries_by_digest.len());
        for digest in checkpoint_summaries_by_digest {
            let checkpoint = store
                .get_checkpoint_by_digest(digest)?
                .map(|c| c.into_inner());
            summaries_by_digest.push(checkpoint);
        }

        Ok((summaries, contents, summaries_by_digest))
    }

    async fn get_transaction_perpetual_checkpoint(
        &self,
        digest: TransactionDigest,
    ) -> IotaResult<Option<CheckpointSequenceNumber>> {
        self.get_checkpoint_cache()
            .try_get_transaction_perpetual_checkpoint(&digest)
            .map(|res| res.map(|(_epoch, checkpoint)| checkpoint))
    }

    async fn get_object(
        &self,
        object_id: ObjectId,
        version: VersionNumber,
    ) -> IotaResult<Option<Object>> {
        self.get_object_with_historic_fallback(&ObjectKey(object_id, version))
    }

    #[instrument(skip_all)]
    async fn multi_get_objects(
        &self,
        object_keys: &[ObjectKey],
    ) -> IotaResult<Vec<Option<Object>>> {
        let mut objects = self
            .get_object_cache_reader()
            .multi_get_objects_by_key(object_keys);
        self.historic_objects
            .fill_missing(object_keys, &mut objects, None)?;
        Ok(objects)
    }

    async fn multi_get_transactions_perpetual_checkpoints(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<CheckpointSequenceNumber>>> {
        let res = self
            .get_checkpoint_cache()
            .try_multi_get_transactions_perpetual_checkpoints(digests)?;

        Ok(res
            .into_iter()
            .map(|maybe| maybe.map(|(_epoch, checkpoint)| checkpoint))
            .collect())
    }

    #[instrument(skip(self, digests), fields(digests = digests.iter().map(|d| d.to_string()).collect::<Vec<String>>().join(", ")))]
    async fn multi_get_events_by_tx_digests(
        &self,
        digests: &[TransactionDigest],
    ) -> IotaResult<Vec<Option<TransactionEvents>>> {
        if digests.is_empty() {
            return Ok(vec![]);
        }

        Ok(self
            .get_transaction_cache_reader()
            .multi_get_events(digests))
    }
}

#[cfg(msim)]
pub mod framework_injection {
    use std::{
        cell::RefCell,
        collections::{BTreeMap, BTreeSet},
    };

    use iota_framework::{BuiltInFramework, SystemPackage};
    use iota_sdk_types::ObjectId;
    use iota_types::base_types::AuthorityName;
    use move_binary_format::CompiledModule;

    type FrameworkOverrideConfig = BTreeMap<ObjectId, PackageOverrideConfig>;

    // Thread local cache because all simtests run in a single unique thread.
    thread_local! {
        static OVERRIDE: RefCell<FrameworkOverrideConfig> = RefCell::new(FrameworkOverrideConfig::default());
    }

    type Framework = Vec<CompiledModule>;

    pub type PackageUpgradeCallback =
        Box<dyn Fn(AuthorityName) -> Option<Framework> + Send + Sync + 'static>;

    enum PackageOverrideConfig {
        Global(Framework),
        PerValidator(PackageUpgradeCallback),
    }

    fn compiled_modules_to_bytes(modules: &[CompiledModule]) -> Vec<Vec<u8>> {
        modules
            .iter()
            .map(|m| {
                let mut buf = Vec::new();
                m.serialize_with_version(m.version, &mut buf).unwrap();
                buf
            })
            .collect()
    }

    pub fn set_override(package_id: ObjectId, modules: Vec<CompiledModule>) {
        OVERRIDE.with(|bs| {
            bs.borrow_mut()
                .insert(package_id, PackageOverrideConfig::Global(modules))
        });
    }

    pub fn set_override_cb(package_id: ObjectId, func: PackageUpgradeCallback) {
        OVERRIDE.with(|bs| {
            bs.borrow_mut()
                .insert(package_id, PackageOverrideConfig::PerValidator(func))
        });
    }

    pub fn get_override_bytes(package_id: &ObjectId, name: AuthorityName) -> Option<Vec<Vec<u8>>> {
        OVERRIDE.with(|cfg| {
            cfg.borrow().get(package_id).and_then(|entry| match entry {
                PackageOverrideConfig::Global(framework) => {
                    Some(compiled_modules_to_bytes(framework))
                }
                PackageOverrideConfig::PerValidator(func) => {
                    func(name).map(|fw| compiled_modules_to_bytes(&fw))
                }
            })
        })
    }

    pub fn get_override_modules(
        package_id: &ObjectId,
        name: AuthorityName,
    ) -> Option<Vec<CompiledModule>> {
        OVERRIDE.with(|cfg| {
            cfg.borrow().get(package_id).and_then(|entry| match entry {
                PackageOverrideConfig::Global(framework) => Some(framework.clone()),
                PackageOverrideConfig::PerValidator(func) => func(name),
            })
        })
    }

    pub fn get_override_system_package(
        package_id: &ObjectId,
        name: AuthorityName,
    ) -> Option<SystemPackage> {
        let bytes = get_override_bytes(package_id, name)?;
        // A built-in package keeps the dependencies it declares. Anything else is a
        // package being added -- including one at a system address that is not built in
        // yet -- and is assumed to depend on all existing system packages.
        let dependencies = BuiltInFramework::try_get_package_by_id(package_id)
            .map_or_else(BuiltInFramework::all_package_ids, |package| {
                package.dependencies.to_vec()
            });
        Some(SystemPackage {
            id: *package_id,
            bytes,
            dependencies,
        })
    }

    pub fn get_extra_packages(name: AuthorityName) -> Vec<SystemPackage> {
        let built_in = BTreeSet::from_iter(BuiltInFramework::all_package_ids());
        let extra: Vec<ObjectId> = OVERRIDE.with(|cfg| {
            cfg.borrow()
                .keys()
                .filter_map(|package| (!built_in.contains(package)).then_some(*package))
                .collect()
        });

        extra
            .into_iter()
            .map(|package| SystemPackage {
                id: package,
                bytes: get_override_bytes(&package, name).unwrap(),
                dependencies: BuiltInFramework::all_package_ids(),
            })
            .collect()
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ObjDumpFormat {
    pub id: ObjectId,
    pub version: VersionNumber,
    pub digest: ObjectDigest,
    pub object: Object,
}

impl ObjDumpFormat {
    fn new(object: Object) -> Self {
        let oref = object.object_ref();
        Self {
            id: oref.object_id,
            version: oref.version,
            digest: oref.digest,
            object,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct NodeStateDump {
    pub tx_digest: TransactionDigest,
    pub sender_signed_data: SenderSignedTransaction,
    pub executed_epoch: u64,
    pub reference_gas_price: u64,
    pub protocol_version: u64,
    pub epoch_start_timestamp_ms: u64,
    pub computed_effects: TransactionEffects,
    pub expected_effects_digest: TransactionEffectsDigest,
    pub relevant_system_packages: Vec<ObjDumpFormat>,
    pub shared_objects: Vec<ObjDumpFormat>,
    pub loaded_child_objects: Vec<ObjDumpFormat>,
    pub modified_at_versions: Vec<ObjDumpFormat>,
    pub runtime_reads: Vec<ObjDumpFormat>,
    pub input_objects: Vec<ObjDumpFormat>,
    /// The outcome of the transaction named by the transaction dependency
    /// input, when execution read it.
    pub transaction_dependency: Option<TransactionDependencyReadResult>,
}

impl NodeStateDump {
    pub fn new(
        tx_digest: &TransactionDigest,
        effects: &TransactionEffects,
        expected_effects_digest: TransactionEffectsDigest,
        object_store: &dyn ObjectStore,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        inner_temporary_store: &InnerTemporaryStore,
        transaction: &VerifiedExecutableTransaction,
        transaction_dependency: Option<TransactionDependencyReadResult>,
    ) -> IotaResult<Self> {
        // Epoch info
        let executed_epoch = epoch_store.epoch();
        let reference_gas_price = epoch_store.reference_gas_price();
        let epoch_start_config = epoch_store.epoch_start_config();
        let protocol_version = epoch_store.protocol_version().as_u64();
        let epoch_start_timestamp_ms = epoch_start_config.epoch_data().epoch_start_timestamp();

        // Record all system packages at this version
        let mut relevant_system_packages = Vec::new();
        for sys_package_id in BuiltInFramework::all_package_ids() {
            if let Some(w) = object_store.try_get_object(&sys_package_id)? {
                relevant_system_packages.push(ObjDumpFormat::new(w))
            }
        }

        // Record all the shared objects
        let mut shared_objects = Vec::new();
        for kind in effects.input_shared_objects() {
            match kind {
                InputSharedObject::Mutate(obj_ref) | InputSharedObject::ReadOnly(obj_ref) => {
                    if let Some(w) =
                        object_store.try_get_object_by_key(&obj_ref.object_id, obj_ref.version)?
                    {
                        shared_objects.push(ObjDumpFormat::new(w))
                    }
                }
                InputSharedObject::ReadDeleted(..)
                | InputSharedObject::MutateDeleted(..)
                // TODO: consider record congested objects.
                | InputSharedObject::Canceled(..) => (),
                _ => unimplemented!(
                    "a new InputSharedObject enum variant was added and needs to be handled"
                ),
            }
        }

        // Record all loaded child objects
        // Child objects which are read but not mutated are not tracked anywhere else
        let mut loaded_child_objects = Vec::new();
        for (id, meta) in &inner_temporary_store.loaded_runtime_objects {
            if let Some(w) = object_store.try_get_object_by_key(id, meta.version)? {
                loaded_child_objects.push(ObjDumpFormat::new(w))
            }
        }

        // Record all modified objects
        let mut modified_at_versions = Vec::new();
        for modified in effects.modified_at_versions() {
            let (id, ver) = (modified.object_id(), modified.version());
            if let Some(w) = object_store.try_get_object_by_key(id, ver)? {
                modified_at_versions.push(ObjDumpFormat::new(w))
            }
        }

        // Packages read at runtime, which were not previously loaded into the temoorary
        // store Some packages may be fetched at runtime and wont show up in
        // input objects
        let mut runtime_reads = Vec::new();
        for obj in inner_temporary_store
            .runtime_packages_loaded_from_db
            .values()
        {
            runtime_reads.push(ObjDumpFormat::new(obj.object().clone()));
        }

        // All other input objects should already be in `inner_temporary_store.objects`

        Ok(Self {
            tx_digest: *tx_digest,
            executed_epoch,
            reference_gas_price,
            epoch_start_timestamp_ms,
            protocol_version,
            relevant_system_packages,
            shared_objects,
            loaded_child_objects,
            modified_at_versions,
            runtime_reads,
            sender_signed_data: transaction.clone().into_message(),
            input_objects: inner_temporary_store
                .input_objects
                .values()
                .map(|o| ObjDumpFormat::new(o.clone()))
                .collect(),
            computed_effects: effects.clone(),
            expected_effects_digest,
            transaction_dependency,
        })
    }

    pub fn all_objects(&self) -> Vec<ObjDumpFormat> {
        let mut objects = Vec::new();
        objects.extend(self.relevant_system_packages.clone());
        objects.extend(self.shared_objects.clone());
        objects.extend(self.loaded_child_objects.clone());
        objects.extend(self.modified_at_versions.clone());
        objects.extend(self.runtime_reads.clone());
        objects.extend(self.input_objects.clone());
        objects
    }

    pub fn write_to_file(&self, path: &Path) -> Result<PathBuf, anyhow::Error> {
        let file_name = format!(
            "{}_{}_NODE_DUMP.json",
            self.tx_digest,
            AuthorityState::unixtime_now_ms()
        );
        let mut path = path.to_path_buf();
        path.push(&file_name);
        let mut file = File::create(path.clone())?;
        file.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
        Ok(path)
    }

    pub fn read_from_file(path: &PathBuf) -> Result<Self, anyhow::Error> {
        let file = File::open(path)?;
        serde_json::from_reader(file).map_err(|e| anyhow::anyhow!(e))
    }
}

/// The reason [`AuthorityState::check_move_account`] failed.
/// Execution treats the two cases differently, because only
/// the first one is about the transaction.
enum MoveAccountCheckError {
    /// The account fails a check.
    Input(UserInputError),

    /// This validator failed to read its store.
    Storage(IotaError),
}

impl From<UserInputError> for MoveAccountCheckError {
    fn from(error: UserInputError) -> Self {
        Self::Input(error)
    }
}

impl From<MoveAccountCheckError> for IotaError {
    fn from(error: MoveAccountCheckError) -> Self {
        match error {
            MoveAccountCheckError::Input(error) => IotaError::UserInput { error },
            MoveAccountCheckError::Storage(error) => error,
        }
    }
}

/// The error that admission and the attestor give for a transaction whose
/// Move authentication failed with `error`, unless
/// [`AuthorityState::authentication_failure`] gives its transaction
/// dependency's error instead.
fn move_authentication_failure(error: &ExecutionError) -> IotaError {
    IotaError::MoveAuthenticatorExecutionFailure {
        error: error.to_string(),
    }
}

/// What went wrong with an executed `ClaimAccount`, given whether this node's
/// latest state recorded its address as claimed before it ran; `None` when
/// nothing did.
///
/// Without `claimable_after_failed_claims`, post-consensus validation keeps
/// one claim per address, and a kept claim locks its address until the epoch
/// ends, so a claim must find its address unclaimed and must create the
/// account. Both hold whatever order this node executes claims in: a second
/// claim of an address is never kept in the epoch of the first, and every
/// node executes an epoch's transactions before the next epoch's.
///
/// With `claimable_after_failed_claims` (the protocol config's
/// `allow_claim_account_after_failed_claim`), a claim is kept after the
/// claims kept before it in the epoch failed. So a claim cancelled
/// at sequencing is no fault, and neither is a failed claim that finds its
/// address claimed: this node may execute the later claim first. Two claims
/// of one address that both succeed stay a fault.
///
/// A denial by this node's own certificate deny list is never counted.
pub(crate) fn claim_execution_fault(
    claimed_before: bool,
    status: &ExecutionStatus,
    claimable_after_failed_claims: bool,
) -> Option<&'static str> {
    let cancelled = matches!(
        status,
        ExecutionStatus::Failure {
            error:
                iota_sdk_types::ExecutionError::ExecutionCanceledDueToExecutionWorkerCongestion { .. },
            ..
        }
    );
    if claimed_before {
        if claimable_after_failed_claims && !status.is_success() {
            return None;
        }
        return Some(
            "executed although its address was already claimed: post-consensus validation keeps \
             no claim of an address after one that succeeded",
        );
    }
    match status {
        ExecutionStatus::Success
        | ExecutionStatus::Failure {
            error: iota_sdk_types::ExecutionError::CertificateDenied,
            ..
        } => None,
        _ if claimable_after_failed_claims && cancelled => None,
        _ if claimable_after_failed_claims => Some(
            "did not create its account although it was not cancelled at sequencing: \
             post-consensus validation keeps only a claim that can execute",
        ),
        _ => Some(
            "did not create its account, so its address can neither be claimed again nor sign \
             with a plain signature until the epoch ends",
        ),
    }
}

/// Returns the [`MoveAuthenticator`]s to execute during the pre-consensus
/// phase.
///
/// When `pre_consensus_sponsor_only_move_authentication` is enabled:
/// - For sponsored transactions: only the sponsor's [`MoveAuthenticator`] is returned (empty if the
///   sponsor does not use one).
/// - For non-sponsored transactions: all [`MoveAuthenticator`]s are returned (currently only the
///   sender's).
///
/// When the flag is not set, all [`MoveAuthenticator`]s are returned for
/// compatibility.
fn pre_consensus_move_authenticators<'a>(
    tx: &'a VerifiedTransaction,
    protocol_config: &ProtocolConfig,
) -> Vec<&'a MoveAuthenticator> {
    if protocol_config.pre_consensus_sponsor_only_move_authentication() {
        if tx.transaction().is_sponsored_tx() {
            if let Some(sponsor_move_authenticator) = tx.sponsor_move_authenticator() {
                vec![sponsor_move_authenticator]
            } else {
                vec![]
            }
        } else {
            tx.move_authenticators()
        }
    } else {
        tx.move_authenticators()
    }
}
