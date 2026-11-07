// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    future::Future,
    ops::Deref,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use arc_swap::ArcSwap;
use dashmap::{DashMap, try_result::TryResult};
use futures::{
    FutureExt, StreamExt,
    future::{self, Either, select},
    pin_mut,
    stream::FuturesUnordered,
};
use iota_metrics::{GaugeGuard, InflightGuardFutureExt, LATENCY_SEC_BUCKETS, spawn_monitored_task};
use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::TransactionDigest;
use iota_simulator::anemo::PeerId;
use iota_types::{
    base_types::AuthorityName,
    committee::Committee,
    error::{IotaError, IotaResult, UserInputError},
    fp_ensure,
    messages_consensus::{ConsensusTransaction, ConsensusTransactionKey, ConsensusTransactionKind},
};
use itertools::Itertools;
use parking_lot::{Mutex, RwLockReadGuard};
use prometheus_filtered::{
    Histogram, HistogramVec, IntCounterVec, IntGauge, IntGaugeVec, MetricLevel, Registry,
    register_histogram_vec_with_registry, register_histogram_with_registry,
    register_int_counter_vec_with_registry, register_int_gauge_vec_with_registry,
    register_int_gauge_with_registry,
};
use tokio::{
    sync::{Semaphore, SemaphorePermit, oneshot},
    task::JoinHandle,
    time::{
        Duration, {self},
    },
};
use tracing::{debug, info, trace, warn};

use crate::{
    authority::authority_per_epoch_store::AuthorityPerEpochStore,
    checkpoints::CheckpointStore,
    connection_monitor::ConnectionStatus,
    consensus_handler::{SequencedConsensusTransactionKey, classify},
    epoch::reconfiguration::{ReconfigState, ReconfigurationInitiator},
    metrics::LatencyObserver,
    starfish_adapter::to_iota_error,
};

#[cfg(test)]
#[path = "unit_tests/consensus_tests.rs"]
pub mod consensus_tests;

const SEQUENCING_CERTIFICATE_POSITION_BUCKETS: &[f64] = &[
    0., 1., 2., 3., 5., 10., 15., 20., 25., 30., 50., 100., 150., 200.,
];

/// Consensus queue length as a percentage of `max_pending_transactions`.
/// Finer between 50% and 70%, where graduated shedding settles under mild
/// overload at the default soft limit.
const CONSENSUS_QUEUE_FILL_PCT_BUCKETS: &[f64] = &[
    5., 10., 15., 20., 25., 30., 35., 40., 45., 50., 52.5, 55., 57.5, 60., 62.5, 65., 67.5, 70.,
    75., 80., 85., 90., 95., 97.5, 100., 102.5, 105., 110., 125., 150., 200.,
];

/// Number of consecutive admission decisions with the same outcome.
const ADMISSION_STRETCH_LENGTH_BUCKETS: &[f64] = &[
    1., 2., 3., 5., 10., 20., 50., 100., 200., 500., 1_000., 2_000., 5_000., 10_000., 20_000.,
    50_000.,
];

/// Time from the first to the last of consecutive admission decisions with
/// the same outcome, in seconds. A stretch of one decision takes no time.
const ADMISSION_STRETCH_DURATION_SEC_BUCKETS: &[f64] = &[
    0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1., 2.5, 5.,
    10., 30., 60.,
];

pub struct ConsensusAdapterMetrics {
    // Certificate sequencing metrics
    pub sequencing_certificate_attempt: IntCounterVec,
    pub sequencing_certificate_success: IntCounterVec,
    pub sequencing_certificate_failures: IntCounterVec,
    pub sequencing_certificate_status: IntCounterVec,
    pub sequencing_certificate_inflight: IntGaugeVec,
    pub sequencing_acknowledge_latency: HistogramVec,
    pub sequencing_certificate_latency: HistogramVec,
    pub sequencing_certificate_authority_position: Histogram,
    pub sequencing_certificate_positions_moved: Histogram,
    pub sequencing_certificate_preceding_disconnected: Histogram,
    pub sequencing_certificate_processed: IntCounterVec,
    pub sequencing_in_flight_semaphore_wait: IntGauge,
    pub sequencing_in_flight_submissions: IntGauge,
    /// Wall-clock time a `submit_semaphore` permit is held, from
    /// acquire-success until drop. Approximates the per-transaction cost of
    /// the pre-consensus admission path.
    pub sequencing_submit_permit_hold_duration: Histogram,
    /// Wall-clock time blocked on `submit_semaphore.acquire()`. Non-zero only
    /// when the semaphore is the binding limit.
    pub sequencing_submit_permit_wait_duration: Histogram,
    /// Wall-clock time from `InflightDropGuard::acquire` until the submit
    /// select resolves, so before the semaphore is acquired. Covers the
    /// leader-rotation wait, the epoch-close wait and the race against the
    /// transaction already being processed. Observed for every transaction,
    /// whichever arm of the select fires.
    pub sequencing_submit_pre_acquire_duration: Histogram,
    pub sequencing_estimated_latency: IntGauge,
    pub sequencing_resubmission_interval_ms: IntGauge,
    /// The load shedding settings the adapter was built with, by `setting`:
    /// `max_pending_transactions`, `soft_limit_pct`, `saturation_pct`,
    /// `submit_permits`, and `semaphore_shedding_enabled` as 1 or 0.
    pub consensus_queue_settings: IntGaugeVec,
    /// The consensus queue length each P-COOL admission decision was judged
    /// against, as a percentage of `max_pending_transactions`, by `outcome`:
    /// `accepted` or `rejected` by the consensus queue checks.
    pub consensus_queue_fill_at_admission: HistogramVec,
    /// The number of consecutive P-COOL admission decisions with the same
    /// outcome at the consensus queue checks, by that `outcome`. A stretch
    /// is recorded when a decision with the other outcome ends it.
    pub consensus_queue_admission_stretch_length: HistogramVec,
    /// The time from the first to the last decision of such a stretch, in
    /// seconds, by `outcome`.
    pub consensus_queue_admission_stretch_duration: HistogramVec,
    /// The time a P-COOL user transaction held the slot in the consensus
    /// queue it took at admission, until the slot was released, by `tx_type`
    /// and `processed_method`.
    pub consensus_queue_wait_since_admission: HistogramVec,
}

impl ConsensusAdapterMetrics {
    pub fn new(registry: &Registry) -> Self {
        Self {
            sequencing_certificate_attempt: register_int_counter_vec_with_registry!(
                "sequencing_certificate_attempt",
                "Counts the number of certificates the validator attempts to sequence.",
                &["tx_type"],
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            sequencing_certificate_success: register_int_counter_vec_with_registry!(
                "sequencing_certificate_success",
                "Counts the number of successfully sequenced certificates.",
                &["tx_type"],
                registry,
            )
            .unwrap(),
            sequencing_certificate_failures: register_int_counter_vec_with_registry!(
                "sequencing_certificate_failures",
                "Counts the number of sequenced certificates that failed other than by timeout.",
                &["tx_type"],
                registry,
            )
            .unwrap(),
            sequencing_certificate_status: register_int_counter_vec_with_registry!(
                "sequencing_certificate_status",
                "The status of the certificate sequencing as reported by consensus. The status can be either sequenced or garbage collected.",
                &["tx_type", "status"],
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            sequencing_certificate_inflight: register_int_gauge_vec_with_registry!(
                "sequencing_certificate_inflight",
                "The inflight requests to sequence certificates.",
                &["tx_type"],
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            sequencing_acknowledge_latency: register_histogram_vec_with_registry!(
                "sequencing_acknowledge_latency",
                "The latency for acknowledgement from sequencing engine. The overall sequencing latency is measured by the sequencing_certificate_latency metric",
                &["retry", "tx_type"],
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            sequencing_certificate_latency: register_histogram_vec_with_registry!(
                "sequencing_certificate_latency",
                "The latency for sequencing a certificate.",
                &["position", "tx_type", "processed_method"],
                LATENCY_SEC_BUCKETS.to_vec(),
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            sequencing_certificate_authority_position: register_histogram_with_registry!(
                "sequencing_certificate_authority_position",
                "The position of the authority when submitted a certificate to consensus.",
                SEQUENCING_CERTIFICATE_POSITION_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            sequencing_certificate_positions_moved: register_histogram_with_registry!(
                "sequencing_certificate_positions_moved",
                "The number of authorities ahead of ourselves that were filtered out when submitting a certificate to consensus.",
                SEQUENCING_CERTIFICATE_POSITION_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            sequencing_certificate_preceding_disconnected: register_histogram_with_registry!(
                "sequencing_certificate_preceding_disconnected",
                "The number of authorities that were hashed to an earlier position that were filtered out due to being disconnected when submitting to consensus.",
                SEQUENCING_CERTIFICATE_POSITION_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            sequencing_certificate_processed: register_int_counter_vec_with_registry!(
                "sequencing_certificate_processed",
                "The number of certificates that have been processed either by consensus or checkpoint.",
                &["source"],
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            sequencing_in_flight_semaphore_wait: register_int_gauge_with_registry!(
                "sequencing_in_flight_semaphore_wait",
                "How many requests are blocked on submit_permit.",
                registry,
            )
            .unwrap(),
            sequencing_in_flight_submissions: register_int_gauge_with_registry!(
                "sequencing_in_flight_submissions",
                "Number of transactions submitted to local consensus instance and not yet sequenced",
                registry,
            )
            .unwrap(),
            sequencing_submit_permit_hold_duration: register_histogram_with_registry!(
                "sequencing_submit_permit_hold_duration",
                "Wall-clock time a submit_semaphore permit is held: from \
                 acquire-success until drop. Approximates the per-transaction \
                 cost of the pre-consensus admission path.",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            sequencing_submit_permit_wait_duration: register_histogram_with_registry!(
                "sequencing_submit_permit_wait_duration",
                "Wall-clock time a transaction blocks on \
                 submit_semaphore.acquire(). Non-zero only when the semaphore \
                 is the binding limit.",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            sequencing_submit_pre_acquire_duration: register_histogram_with_registry!(
                "sequencing_submit_pre_acquire_duration",
                "Wall-clock time from InflightDropGuard::acquire until the \
                 submit select resolves, i.e. before submit_semaphore.acquire(). \
                 Covers the leader-rotation wait, the epoch-close wait and the \
                 race against the transaction already being processed.",
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            sequencing_estimated_latency: register_int_gauge_with_registry!(
                "sequencing_estimated_latency",
                "Consensus latency estimated by consensus adapter in milliseconds",
                registry,
            )
            .unwrap(),
            sequencing_resubmission_interval_ms: register_int_gauge_with_registry!(
                "sequencing_resubmission_interval_ms",
                "Resubmission interval used by consensus adapter in milliseconds",
                registry,
            )
            .unwrap(),
            consensus_queue_settings: register_int_gauge_vec_with_registry!(
                "consensus_queue_settings",
                "Load shedding settings the consensus adapter was built with: \
                 max_pending_transactions, soft_limit_pct, saturation_pct, \
                 submit_permits, and semaphore_shedding_enabled as 1 or 0.",
                &["setting"],
                registry,
            )
            .unwrap(),
            consensus_queue_fill_at_admission: register_histogram_vec_with_registry!(
                "consensus_queue_fill_at_admission",
                "Consensus queue length each P-COOL admission decision was \
                 judged against, as a percentage of max_pending_transactions, \
                 by the outcome of the consensus queue checks.",
                &["outcome"],
                CONSENSUS_QUEUE_FILL_PCT_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            consensus_queue_admission_stretch_length: register_histogram_vec_with_registry!(
                "consensus_queue_admission_stretch_length",
                "Number of consecutive P-COOL admission decisions with the same \
                 outcome at the consensus queue checks, recorded when a \
                 decision with the other outcome ends the stretch.",
                &["outcome"],
                ADMISSION_STRETCH_LENGTH_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            consensus_queue_admission_stretch_duration: register_histogram_vec_with_registry!(
                "consensus_queue_admission_stretch_duration",
                "Time from the first to the last of consecutive P-COOL \
                 admission decisions with the same outcome at the consensus \
                 queue checks, in seconds.",
                &["outcome"],
                ADMISSION_STRETCH_DURATION_SEC_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            consensus_queue_wait_since_admission: register_histogram_vec_with_registry!(
                "consensus_queue_wait_since_admission",
                "Time a P-COOL user transaction held the slot in the consensus \
                 queue it took at admission, until the slot was released.",
                &["tx_type", "processed_method"],
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
        }
    }

    pub fn new_test() -> Self {
        Self::new(&Registry::default())
    }
}

/// Which hard limit rejected a transaction in
/// [`ConsensusAdapter::check_consensus_limits_reason`]. Callers turn this into
/// a metric label so the two limits can be told apart after the fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsensusOverloadReason {
    /// `num_inflight_transactions` exceeded `max_pending_transactions`.
    MaxPendingTxsExceeded,

    /// `submit_semaphore` had no available permits, so the number of
    /// concurrent submissions is already at its own limit.
    SemaphoreNoPermits,
}

impl ConsensusOverloadReason {
    /// Stable label for the `source` value of `transaction_overload_sources`.
    pub fn metric_label(&self) -> &'static str {
        match self {
            ConsensusOverloadReason::MaxPendingTxsExceeded => "consensus_max_pending_exceeded",
            ConsensusOverloadReason::SemaphoreNoPermits => "consensus_semaphore_no_permits",
        }
    }
}

/// Block status for internal use in the consensus adapter.
pub enum BlockStatusInternal {
    Sequenced,
    GarbageCollected,
}

impl From<starfish_core::BlockStatus> for BlockStatusInternal {
    fn from(status: starfish_core::BlockStatus) -> Self {
        match status {
            starfish_core::BlockStatus::Sequenced(_) => BlockStatusInternal::Sequenced,
            starfish_core::BlockStatus::GarbageCollected(_) => {
                BlockStatusInternal::GarbageCollected
            }
        }
    }
}

pub type BlockStatusReceiver = oneshot::Receiver<BlockStatusInternal>;

#[mockall::automock]
pub trait SubmitToConsensus: Sync + Send + 'static {
    fn submit_to_consensus(
        &self,
        transactions: &[ConsensusTransaction],
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult;
}

#[mockall::automock]
#[async_trait::async_trait]
pub trait ConsensusClient: Sync + Send + 'static {
    async fn submit(
        &self,
        transactions: &[ConsensusTransaction],
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<BlockStatusReceiver>;
}

/// Submit IOTA certificates to the consensus.
pub struct ConsensusAdapter {
    /// The network client connecting to the consensus node of this authority.
    consensus_client: Arc<dyn ConsensusClient>,

    /// The checkpoint store for the validator
    checkpoint_store: Arc<CheckpointStore>,

    /// Authority pubkey.
    authority: AuthorityName,

    /// The hard limit on the number of inflight transactions at this node.
    /// Used as the upper bound for graduated pre-consensus load shedding
    /// (`graduated_load_shedding_soft_limit_pct`) in the certificate-less
    /// (P-COOL) mode, and as the threshold for the binary
    /// cutoff in `ConsensusAdapter::check_consensus_overload()` in both
    /// certificate-less and certificate-based flows.
    max_pending_transactions: usize,

    /// Length of the consensus queue: transactions under admission, waiting
    /// for their turn to be submitted, or submitted and not yet processed by
    /// consensus. A P-COOL user transaction counts from admission, where
    /// [`ConsensusAdapter::reserve_inflight_slot()`] takes its slot before the
    /// overload check. Certificates and system transactions count from the
    /// start of the task that submits them ([`InflightDropGuard::acquire()`]),
    /// and transactions recovered after a restart from
    /// [`ConsensusAdapter::submit_recovered()`], before their tasks start. A
    /// transaction stops counting when its [`InflightSlot`] is dropped.
    num_inflight_transactions: AtomicU64,

    /// Dictates the maximum position  from which will submit to consensus. Even
    /// if the is elected to submit from a higher position than this, it
    /// will "reset" to the max_submit_position.
    max_submit_position: Option<usize>,

    /// When provided it will override the current back off logic and will use
    /// this value instead as delay step.
    submit_delay_step_override: Option<Duration>,

    /// A structure to check the connection statuses populated by the Connection
    /// Monitor Listener
    connection_monitor_status: Arc<dyn CheckConnection>,

    /// A structure to check the reputation scores populated by Consensus
    low_scoring_authorities: ArcSwap<Arc<ArcSwap<HashMap<AuthorityName, u64>>>>,

    /// A structure to register metrics
    metrics: ConsensusAdapterMetrics,

    /// Semaphore limiting parallel submissions to consensus
    submit_semaphore: Semaphore,

    /// Tracks consensus submission latency for adaptive submit-delay backoff.
    latency_observer: LatencyObserver,

    /// Percentage of `max_pending_transactions` (hard limit) defining the soft
    /// limit at which graduated pre-consensus load shedding begins. When
    /// in-flight transactions are at or below the soft limit, no shedding
    /// occurs; above it, the shedding rate scales linearly from 0% to 100% at
    /// `max_pending_transactions`. Used in the certificate-less (P-COOL) mode.
    graduated_load_shedding_soft_limit_pct: u32,

    /// Percentage of `max_pending_transactions` (hard limit) at which
    /// graduated pre-consensus load shedding reaches 100% rejection.
    /// 100 saturates at the hard limit. Used in the certificate-less
    /// (P-COOL) mode.
    graduated_load_shedding_saturation_pct: u32,

    /// When `false`, an exhausted `submit_semaphore` does not reject
    /// transactions in [`ConsensusAdapter::check_consensus_limits_reason()`]
    /// or [`ConsensusAdapter::check_submit_permits()`].
    /// The submit path still awaits a permit, so the semaphore keeps capping
    /// concurrent submissions. Set via `ConsensusConfig`.
    semaphore_shedding_enabled: bool,

    /// The stretch of admission decisions with the same outcome that the
    /// latest decision belongs to; see
    /// [`ConsensusAdapter::record_admission_outcome()`].
    admission_stretch: Mutex<Option<AdmissionStretch>>,
}

pub trait CheckConnection: Send + Sync {
    fn check_connection(
        &self,
        ourself: &AuthorityName,
        authority: &AuthorityName,
    ) -> Option<ConnectionStatus>;
    fn update_mapping_for_epoch(&self, authority_names_to_peer_ids: HashMap<AuthorityName, PeerId>);
}

pub struct ConnectionMonitorStatus {
    /// Current connection statuses forwarded from the connection monitor
    pub connection_statuses: Arc<DashMap<PeerId, ConnectionStatus>>,
    /// A map from authority name to peer id
    pub authority_names_to_peer_ids: ArcSwap<HashMap<AuthorityName, PeerId>>,
}

pub struct ConnectionMonitorStatusForTests {}

impl ConsensusAdapter {
    /// Make a new Consensus adapter instance.
    pub fn new(
        consensus_client: Arc<dyn ConsensusClient>,
        checkpoint_store: Arc<CheckpointStore>,
        authority: AuthorityName,
        connection_monitor_status: Arc<dyn CheckConnection>,
        max_pending_transactions: usize,
        max_pending_local_submissions: usize,
        max_submit_position: Option<usize>,
        submit_delay_step_override: Option<Duration>,
        metrics: ConsensusAdapterMetrics,
        graduated_load_shedding_soft_limit_pct: u32,
        graduated_load_shedding_saturation_pct: u32,
        semaphore_shedding_enabled: bool,
    ) -> Self {
        let num_inflight_transactions = Default::default();
        let low_scoring_authorities =
            ArcSwap::from_pointee(Arc::new(ArcSwap::from_pointee(HashMap::new())));
        for (setting, value) in [
            ("max_pending_transactions", max_pending_transactions as i64),
            (
                "soft_limit_pct",
                graduated_load_shedding_soft_limit_pct as i64,
            ),
            (
                "saturation_pct",
                graduated_load_shedding_saturation_pct as i64,
            ),
            ("submit_permits", max_pending_local_submissions as i64),
            (
                "semaphore_shedding_enabled",
                semaphore_shedding_enabled as i64,
            ),
        ] {
            metrics
                .consensus_queue_settings
                .with_label_values(&[setting])
                .set(value);
        }

        Self {
            consensus_client,
            checkpoint_store,
            authority,
            max_pending_transactions,
            max_submit_position,
            submit_delay_step_override,
            num_inflight_transactions,
            connection_monitor_status,
            low_scoring_authorities,
            metrics,
            submit_semaphore: Semaphore::new(max_pending_local_submissions),
            latency_observer: LatencyObserver::new(),
            graduated_load_shedding_soft_limit_pct,
            graduated_load_shedding_saturation_pct,
            semaphore_shedding_enabled,
            admission_stretch: Mutex::new(None),
        }
    }

    /// Test-only: creates a consensus adapter with a `MockConsensusClient`,
    /// default values for all parameters, and the given authority name.
    #[cfg(test)]
    pub fn new_for_testing_with_authority_name(authority_name: AuthorityName) -> Self {
        Self::new(
            Arc::new(MockConsensusClient::new()),
            CheckpointStore::new_for_tests(),
            authority_name,
            Arc::new(ConnectionMonitorStatusForTests {}),
            100_000,
            100_000,
            None,
            None,
            ConsensusAdapterMetrics::new_test(),
            50,
            100,
            true,
        )
    }

    pub fn swap_low_scoring_authorities(
        &self,
        new_low_scoring: Arc<ArcSwap<HashMap<AuthorityName, u64>>>,
    ) {
        self.low_scoring_authorities.swap(Arc::new(new_low_scoring));
    }

    /// Submits to consensus the transactions that the pending consensus table
    /// holds after a restart, except those larger than consensus accepts and
    /// the user transactions that carry an attestation, which are removed from
    /// the table. Also submits
    /// [`ConsensusTransactionKind::EndOfPublish`] when the [`ReconfigState`]
    /// rejects user certificates, no certificate is pending and the table
    /// holds no such message.
    ///
    /// # Panics
    ///
    /// When the pending consensus table cannot be read, or a transaction
    /// cannot be removed from it.
    pub fn submit_recovered(self: &Arc<Self>, epoch_store: &Arc<AuthorityPerEpochStore>) {
        // Currently consensus worker might lose transactions on restart, so we need to
        // resend them.
        // TODO: get_all_pending_consensus_transactions is called
        // twice when initializing AuthorityPerEpochStore and here, should not
        // be a big deal but can be optimized
        let mut recovered = epoch_store.get_all_pending_consensus_transactions();
        // Transactions larger than consensus accepts are removed instead of
        // submitted. Only a build that stored transactions without checking
        // their size leaves them in the table. They are removed before the
        // check for pending certificates below, since removing one can change
        // its result. User transactions that carry an attestation are removed
        // as well: it was made before the stop, and the client submits the
        // transaction again.
        recovered.retain(|transaction| {
            if matches!(
                transaction.kind.as_user_transaction_with_attestation(),
                Some((_, Some(_)))
            ) {
                info!(
                    key = ?transaction.key(),
                    "Dropping a recovered user transaction attested before the restart",
                );
            } else if let Err(error) = check_consensus_transactions_fit(
                std::slice::from_ref(transaction),
                epoch_store.protocol_config(),
            ) {
                warn!(
                    key = ?transaction.key(),
                    ?error,
                    "Dropping a recovered pending consensus transaction larger than consensus accepts",
                );
            } else {
                return true;
            }
            epoch_store
                .remove_pending_consensus_transactions(&[transaction.key()])
                .expect("Storage error when removing consensus transaction");

            false
        });

        let is_pending_consensus_certificates_empty =
            if epoch_store.protocol_config().enable_pcool_flow() {
                // In the P-COOL flow, the list of pending consensus
                // certificates is always empty.
                true
            } else {
                epoch_store.pending_consensus_certificates_empty()
            };

        if epoch_store
            .get_reconfig_state_read_lock_guard()
            .is_reject_user_certs()
            && is_pending_consensus_certificates_empty
        {
            // If `recovered` does not contain `EndOfPublish` yet, we need to insert it.
            if !recovered
                .iter()
                .any(ConsensusTransaction::is_end_of_publish)
            {
                // There are two cases when this is needed:
                // (1) We send `EndOfPublish` message after removing pending certificates in
                // `submit_and_wait_inner`. It is possible that node will crash
                // between those two steps, in which case we might need to
                // re-introduce `EndOfPublish` message on restart.
                // (2) If node crashed inside `ConsensusAdapter::close_epoch`,
                // after reconfig lock state was written to DB and before we persisted
                // `EndOfPublish` message.
                recovered.push(ConsensusTransaction::new_end_of_publish(self.authority));
            }
        }
        debug!(
            "Submitting {:?} recovered pending consensus transactions to consensus",
            recovered.len()
        );
        for transaction in recovered {
            if transaction.is_end_of_publish() {
                info!(epoch=?epoch_store.epoch(), "Submitting EndOfPublish message to consensus");
            }
            // Admitted before the restart, so it takes its slot here, before
            // its submission task starts, and admissions arriving meanwhile
            // count it.
            self.submit_unchecked(
                &[transaction],
                epoch_store,
                Some(self.reserve_inflight_slot()),
            );
        }
    }

    fn await_submit_delay(
        &self,
        committee: &Committee,
        transactions: &[ConsensusTransaction],
    ) -> (impl Future<Output = ()>, usize, usize, usize) {
        // Use the minimum digest to compute submit delay. P-COOL user
        // transactions (`UserTransactionV1`) are excluded: no submit delay
        // needed (number of submitting validators controlled through another
        // mechanism).
        let min_digest = transactions
            .iter()
            .filter_map(|tx| {
                tx.is_user_certificate()
                    .then(|| tx.kind.transaction_digest())
                    .flatten()
            })
            .min();

        let (duration, position, positions_moved, preceding_disconnected) = match min_digest {
            Some(digest) => self.await_submit_delay_user_transaction(committee, &digest),
            _ => (Duration::ZERO, 0, 0, 0),
        };
        (
            tokio::time::sleep(duration),
            position,
            positions_moved,
            preceding_disconnected,
        )
    }

    fn await_submit_delay_user_transaction(
        &self,
        committee: &Committee,
        tx_digest: &TransactionDigest,
    ) -> (Duration, usize, usize, usize) {
        let (position, positions_moved, preceding_disconnected) =
            self.submission_position(committee, tx_digest);

        const DEFAULT_LATENCY: Duration = Duration::from_secs(1); // > p50 consensus latency with global deployment
        const MIN_LATENCY: Duration = Duration::from_millis(150);
        const MAX_LATENCY: Duration = Duration::from_secs(3);

        let latency = self.latency_observer.latency().unwrap_or(DEFAULT_LATENCY);
        self.metrics
            .sequencing_estimated_latency
            .set(latency.as_millis() as i64);

        let latency = std::cmp::max(latency, MIN_LATENCY);
        let latency = std::cmp::min(latency, MAX_LATENCY);
        let latency = latency * 2;
        let (delay_step, position) =
            self.override_by_max_submit_position_settings(latency, position);

        self.metrics
            .sequencing_resubmission_interval_ms
            .set(delay_step.as_millis() as i64);

        (
            delay_step * position as u32,
            position,
            positions_moved,
            preceding_disconnected,
        )
    }

    /// Overrides the latency and the position if there are defined settings for
    /// `max_submit_position` and `submit_delay_step_override`. If the
    /// `max_submit_position` has defined, then that will always be used
    /// irrespective of any so far decision. Same for the
    /// `submit_delay_step_override`.
    fn override_by_max_submit_position_settings(
        &self,
        latency: Duration,
        mut position: usize,
    ) -> (Duration, usize) {
        // Respect any manual override for position and latency from the settings
        if let Some(max_submit_position) = self.max_submit_position {
            position = std::cmp::min(position, max_submit_position);
        }

        let delay_step = self.submit_delay_step_override.unwrap_or(latency);
        (delay_step, position)
    }

    /// Check when this authority should submit the certificate to consensus.
    /// This sorts all authorities based on pseudo-random distribution derived
    /// from transaction hash.
    ///
    /// The function targets having 1 consensus transaction submitted per user
    /// transaction when system operates normally.
    ///
    /// The function returns the position of this authority when it is their
    /// turn to submit the transaction to consensus.
    fn submission_position(
        &self,
        committee: &Committee,
        tx_digest: &TransactionDigest,
    ) -> (usize, usize, usize) {
        let positions = committee.shuffle_by_stake_from_tx_digest(tx_digest);

        self.check_submission_wrt_connectivity_and_scores(positions)
    }

    /// This function runs the following algorithm to decide whether or not to
    /// submit a transaction to consensus.
    ///
    /// It takes in a deterministic list that represents positions of all the
    /// authorities. The authority in the first position will be responsible
    /// for submitting to consensus, and so we check if we are this
    /// validator, and if so, return true.
    ///
    /// If we are not in that position, we check our connectivity to the
    /// authority in that position. If we are connected to them, we can
    /// assume that they are operational and will submit the transaction. If
    /// we are not connected to them, we assume that they are not operational
    /// and we will not rely on that authority to submit the transaction. So
    /// we shift them out of the first position, and run this algorithm
    /// again on the new set of positions.
    ///
    /// This can possibly result in a transaction being submitted twice if an
    /// authority sees a false negative in connectivity to another, such as
    /// in the case of a network partition.
    ///
    /// Recursively, if the authority further ahead of us in the positions is a
    /// low performing authority, we will move our positions up one, and
    /// submit the transaction. This allows maintaining performance overall.
    /// We will only do this part for authorities that are not low performers
    /// themselves to prevent extra amplification in the case that the
    /// positions look like [low_scoring_a1, low_scoring_a2, a3]
    fn check_submission_wrt_connectivity_and_scores(
        &self,
        positions: Vec<AuthorityName>,
    ) -> (usize, usize, usize) {
        let low_scoring_authorities = self.low_scoring_authorities.load().load_full();
        if low_scoring_authorities.get(&self.authority).is_some() {
            return (positions.len(), 0, 0);
        }
        let initial_position = get_position_in_list(self.authority, positions.clone());
        let mut preceding_disconnected = 0;
        let mut before_our_position = true;

        let filtered_positions: Vec<_> = positions
            .into_iter()
            .filter(|authority| {
                let keep = self.authority == *authority; // don't filter ourself out
                if keep {
                    before_our_position = false;
                }

                // filter out any nodes that appear disconnected
                let connected = self
                    .connection_monitor_status
                    .check_connection(&self.authority, authority)
                    .unwrap_or(ConnectionStatus::Disconnected)
                    == ConnectionStatus::Connected;
                if !connected && before_our_position {
                    preceding_disconnected += 1; // used for metrics
                }

                // Filter out low scoring nodes
                let high_scoring = low_scoring_authorities.get(authority).is_none();

                keep || (connected && high_scoring)
            })
            .collect();

        let position = get_position_in_list(self.authority, filtered_positions);

        (
            position,
            initial_position - position,
            preceding_disconnected,
        )
    }

    /// This method blocks until transaction is persisted in local database
    /// It then returns handle to async task, user can join this handle to await
    /// while transaction is processed by consensus
    ///
    /// This method guarantees that once submit(but not returned async handle)
    /// returns, transaction is persisted and will eventually be sent to
    /// consensus even after restart
    ///
    /// When submitting a certificate caller **must** provide a ReconfigState
    /// lock guard
    pub fn submit(
        self: &Arc<Self>,
        transaction: ConsensusTransaction,
        lock: Option<&RwLockReadGuard<ReconfigState>>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<JoinHandle<()>> {
        self.submit_batch(&[transaction], lock, epoch_store)
    }

    pub fn submit_batch(
        self: &Arc<Self>,
        transactions: &[ConsensusTransaction],
        lock: Option<&RwLockReadGuard<ReconfigState>>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult<JoinHandle<()>> {
        self.submit_batch_inner(transactions, lock, epoch_store, None)
    }

    /// Submits a user transaction with the [`InflightSlot`] it took at
    /// admission. The slot stays counted until consensus has processed the
    /// transaction, and is released on any other outcome.
    pub(crate) fn submit_with_slot(
        self: &Arc<Self>,
        transaction: ConsensusTransaction,
        lock: Option<&RwLockReadGuard<ReconfigState>>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        slot: InflightSlot,
    ) -> IotaResult<JoinHandle<()>> {
        self.submit_batch_inner(&[transaction], lock, epoch_store, Some(slot))
    }

    /// Writes `transactions` to the pending consensus table and spawns the
    /// task that submits them. `slot` is the [`InflightSlot`] the transaction
    /// took at admission, if any; the task takes it over, and without one it
    /// takes a slot when it starts. On an error the slot is released.
    ///
    /// # Errors
    ///
    /// [`IotaError::InvalidTxKindInSoftBundle`] when a batch of more than one
    /// mixes kinds or holds anything but user transactions or certificates,
    /// [`UserInputError::SizeLimitExceeded`] when consensus would refuse the
    /// submission as larger than it accepts,
    /// [`IotaError::TransactionSerialization`] when a transaction cannot be
    /// serialized, and any error writing to the pending consensus table.
    fn submit_batch_inner(
        self: &Arc<Self>,
        transactions: &[ConsensusTransaction],
        lock: Option<&RwLockReadGuard<ReconfigState>>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        slot: Option<InflightSlot>,
    ) -> IotaResult<JoinHandle<()>> {
        if transactions.len() > 1 {
            // Soft-bundle batches must be homogeneous and limited to the kinds we
            // actually bundle: user or certified transactions. submit_and_wait_inner
            // assumes a single, known transaction kind across the batch, so
            // reject any other kind defensively rather than letting it pass
            // silently into consensus. Checking the first element's kind is
            // sufficient because the homogeneity check guarantees the rest share it.
            let first = &transactions[0].kind;
            let first_kind = std::mem::discriminant(first);
            fp_ensure!(
                (transactions[0].is_user_certificate() || first.is_user_transaction())
                    && transactions
                        .iter()
                        .all(|tx| std::mem::discriminant(&tx.kind) == first_kind),
                IotaError::InvalidTxKindInSoftBundle
            );
        }

        // Consensus does not take transactions that do not fit, so they are
        // refused before they are stored.
        check_consensus_transactions_fit(transactions, epoch_store.protocol_config())?;

        epoch_store.insert_pending_consensus_transactions(transactions, lock)?;

        // The spawned task owns the slot from here on and releases it when it
        // is dropped, also if the epoch ends before the submission starts.
        Ok(self.submit_unchecked(transactions, epoch_store, slot))
    }

    /// Returns the limit on the number of inflight transactions at this node.
    pub(super) fn max_pending_transactions(&self) -> usize {
        self.max_pending_transactions
    }

    /// Returns the percentage of `max_pending_transactions` (hard limit)
    /// defining the soft limit at which graduated pre-consensus load
    /// shedding begins. Defaults to 50%. Used in the certificate-less
    /// (P-COOL) mode.
    pub(super) fn graduated_load_shedding_soft_limit_pct(&self) -> u32 {
        self.graduated_load_shedding_soft_limit_pct
    }

    /// Returns the percentage of `max_pending_transactions` (hard limit) at
    /// which graduated pre-consensus load shedding reaches 100% rejection.
    /// Used in the certificate-less (P-COOL) mode.
    pub(super) fn graduated_load_shedding_saturation_pct(&self) -> u32 {
        self.graduated_load_shedding_saturation_pct
    }

    /// Returns the number of transactions currently in-flight in consensus.
    pub(super) fn num_inflight_transactions(&self) -> u64 {
        self.num_inflight_transactions.load(Ordering::Relaxed)
    }

    /// Takes a slot in the consensus queue and returns it with the queue's
    /// length before it; the submission counts until the slot is dropped.
    /// [`ConsensusAdapter::submit_with_slot()`] keeps it until consensus has
    /// processed the transaction.
    pub(crate) fn reserve_inflight_slot(self: &Arc<Self>) -> InflightSlot {
        let queue_length_before = self
            .num_inflight_transactions
            .fetch_add(1, Ordering::SeqCst);

        InflightSlot {
            adapter: self.clone(),
            queue_length_before,
            taken_at: Instant::now(),
        }
    }

    /// Records one P-COOL admission decision at the consensus queue checks,
    /// judged against `queue_length` other transactions in the queue:
    /// in [`ConsensusAdapterMetrics::consensus_queue_fill_at_admission`] at
    /// once, and in the stretch metrics when its outcome differs from the
    /// previous decision's, which ends the previous stretch.
    pub(crate) fn record_admission_outcome(&self, queue_length: usize, accepted: bool) {
        let outcome_label = |accepted: bool| if accepted { "accepted" } else { "rejected" };
        let fill_pct = queue_length as f64 * 100.0 / self.max_pending_transactions.max(1) as f64;
        self.metrics
            .consensus_queue_fill_at_admission
            .with_label_values(&[outcome_label(accepted)])
            .observe(fill_pct);

        let ended = {
            let mut current = self.admission_stretch.lock();
            // Taken under the lock, so the decisions of a stretch are timed in
            // the order they joined it.
            let now = Instant::now();
            if let Some(stretch) = current
                .as_mut()
                .filter(|stretch| stretch.accepted == accepted)
            {
                stretch.decisions += 1;
                stretch.last_at = now;
                None
            } else {
                current.replace(AdmissionStretch {
                    accepted,
                    decisions: 1,
                    first_at: now,
                    last_at: now,
                })
            }
        };
        if let Some(stretch) = ended {
            let outcome = outcome_label(stretch.accepted);
            self.metrics
                .consensus_queue_admission_stretch_length
                .with_label_values(&[outcome])
                .observe(stretch.decisions as f64);
            self.metrics
                .consensus_queue_admission_stretch_duration
                .with_label_values(&[outcome])
                .observe(
                    stretch
                        .last_at
                        .saturating_duration_since(stretch.first_at)
                        .as_secs_f64(),
                );
        }
    }

    /// Test-only: sets the number of in-flight transactions.
    #[cfg(test)]
    pub(super) fn set_num_inflight_transactions_for_testing(&self, value: u64) {
        self.num_inflight_transactions
            .store(value, Ordering::Relaxed);
    }

    /// Test-only: takes a submit permit without waiting, as a submission task
    /// does when its turn comes. Returns `None` when no permit is free.
    #[cfg(test)]
    pub(super) fn try_acquire_submit_permit_for_testing(&self) -> Option<SemaphorePermit<'_>> {
        self.submit_semaphore.try_acquire().ok()
    }

    /// Returns `true` if both hard limits allow another transaction:
    /// (i) in-flight count is at or below `max_pending_transactions`, and
    /// (ii) `submit_semaphore` has at least one available permit.
    ///
    /// Uses relaxed atomic reads: the two limits are not observed atomically.
    fn check_consensus_hard_limits(&self) -> bool {
        self.check_consensus_limits_reason().is_none()
    }

    /// Same checks as [`Self::check_consensus_hard_limits`], but reports which
    /// limit was hit. `None` means the adapter can accept another transaction.
    ///
    /// Uses relaxed atomic reads: the two limits are not observed atomically.
    pub(crate) fn check_consensus_limits_reason(&self) -> Option<ConsensusOverloadReason> {
        // First check total in-flight transactions (waiting and in submission).
        if self.num_inflight_transactions.load(Ordering::Relaxed) as usize
            > self.max_pending_transactions
        {
            return Some(ConsensusOverloadReason::MaxPendingTxsExceeded);
        }

        // Then check if `submit_semaphore` has permits, unless the semaphore
        // is configured not to reject up front. The submit path still awaits a
        // permit either way, so concurrency stays capped.
        if self.semaphore_shedding_enabled && self.submit_semaphore.available_permits() == 0 {
            return Some(ConsensusOverloadReason::SemaphoreNoPermits);
        }

        None
    }

    /// `IotaResult` wrapper for `check_consensus_hard_limits`. Returns
    /// `TooManyTransactionsPendingConsensus` when the hard limits are exceeded.
    pub(crate) fn check_consensus_overload(&self) -> IotaResult {
        fp_ensure!(
            self.check_consensus_hard_limits(),
            IotaError::TooManyTransactionsPendingConsensus
        );

        Ok(())
    }

    /// Returns `TooManyTransactionsPendingConsensus` when `submit_semaphore`
    /// has no free permit, unless `semaphore_shedding_enabled` is `false`.
    /// Unlike [`Self::check_consensus_overload()`], it does not check the
    /// number of in-flight transactions.
    pub(crate) fn check_submit_permits(&self) -> IotaResult {
        // With `semaphore_shedding_enabled` off, the submit path still awaits a
        // permit, so concurrency stays capped; only this early rejection is
        // skipped.
        fp_ensure!(
            !self.semaphore_shedding_enabled || self.submit_semaphore.available_permits() > 0,
            IotaError::TooManyTransactionsPendingConsensus
        );

        Ok(())
    }

    /// Spawns the task that submits `transactions` to consensus, which must
    /// already be in the pending consensus table. `slot` is the
    /// [`InflightSlot`] the transaction already holds, taken at admission or
    /// when it was recovered after a restart, if any; without one, the task
    /// takes a slot when it starts.
    fn submit_unchecked(
        self: &Arc<Self>,
        transactions: &[ConsensusTransaction],
        epoch_store: &Arc<AuthorityPerEpochStore>,
        slot: Option<InflightSlot>,
    ) -> JoinHandle<()> {
        // Reconfiguration lock is dropped when pending_consensus_transactions is
        // persisted, before it is handled by consensus
        let async_stage =
            self.clone()
                .submit_and_wait(transactions.to_vec(), epoch_store.clone(), slot);
        // `num_inflight_transactions` limits user transactions only. The limit
        // is exact in the P-COOL flow, where an admission takes its slot first
        // and is judged by the queue before it, and loose in the certificate
        // flow, where the count rises only once this task runs.
        let join_handle = spawn_monitored_task!(async_stage);
        join_handle
    }

    async fn submit_and_wait(
        self: Arc<Self>,
        transactions: Vec<ConsensusTransaction>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        slot: Option<InflightSlot>,
    ) {
        // When epoch_terminated signal is received all pending submit_and_wait_inner
        // are dropped.
        //
        // This is needed because submit_and_wait_inner waits on read_notify for
        // consensus message to be processed, which may never happen on epoch
        // boundary.
        //
        // In addition to that, within_alive_epoch ensures that all pending consensus
        // adapter tasks are stopped before reconfiguration can proceed.
        //
        // This is essential because consensus workers reuse same ports when consensus
        // restarts, this means we might be sending transactions from previous
        // epochs to consensus of new epoch if we have not had this barrier.
        epoch_store
            .within_alive_epoch(self.submit_and_wait_inner(transactions, &epoch_store, slot))
            .await
            .ok(); // result here indicates if epoch ended earlier, we don't
        // care about it
    }

    async fn submit_and_wait_inner(
        self: Arc<Self>,
        transactions: Vec<ConsensusTransaction>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        slot: Option<InflightSlot>,
    ) {
        if transactions.is_empty() {
            return;
        }

        // submit_batch enforces that multi-tx batches (soft bundles) are
        // homogeneous: all transactions share the same `ConsensusTransactionKind`
        // (in practice all CertifiedTransaction or all UserTransactionV1).
        // Single-tx submits can be any kind.
        let is_soft_bundle = transactions.len() > 1;
        let high_priority = !is_soft_bundle && is_high_priority(&transactions[0]);

        let mut transaction_keys = Vec::new();

        for transaction in &transactions {
            if matches!(transaction.kind, ConsensusTransactionKind::EndOfPublish(..)) {
                info!(epoch=?epoch_store.epoch(), "Submitting EndOfPublish message to consensus");
                epoch_store.record_epoch_pending_certs_process_time_metric();
            }

            let transaction_key = SequencedConsensusTransactionKey::External(transaction.key());
            transaction_keys.push(transaction_key);
        }
        let tx_type = if !is_soft_bundle {
            classify(&transactions[0])
        } else {
            "soft_bundle"
        };

        let mut guard = InflightDropGuard::acquire(&self, tx_type, slot);
        // A batch holds one kind of transaction, so the first one decides.
        guard.sample_latency = !transactions[0].kind.is_user_transaction();
        let pre_acquire_start = Instant::now();

        // Create the waiter until the node's turn comes to submit to consensus
        let (await_submit, position, positions_moved, preceding_disconnected) =
            self.await_submit_delay(epoch_store.committee(), &transactions[..]);

        // Create the waiter until the transaction is processed by consensus or via
        // checkpoint
        let processed_via_consensus_or_checkpoint =
            self.await_consensus_or_checkpoint(transaction_keys.clone(), epoch_store);
        pin_mut!(processed_via_consensus_or_checkpoint);

        let processed_waiter = tokio::select! {
            // We need to wait for some delay until we submit transaction to the consensus
            _ = await_submit => Some(processed_via_consensus_or_checkpoint),

            // If epoch ends, don't wait for submit delay
            _ = epoch_store.user_certs_closed_notify() => {
                warn!(epoch = ?epoch_store.epoch(), "Epoch ended, skipping submission delay");
                Some(processed_via_consensus_or_checkpoint)
            }

            // If transaction is received by consensus or checkpoint while we wait, we are done.
            // Capture the resolved `ProcessedMethod` so the latency metric and
            // `latency_observer` accurately reflect whether the early-fire was a
            // consensus processing, a checkpoint sync, or a `dropped_tx_status_cache`
            // hit. Without this, the guard would stay at its default `Consensus`,
            // mislabeling cache-hit retries.
            method = &mut processed_via_consensus_or_checkpoint => {
                guard.processed_method = method;
                None
            }
        };
        self.metrics
            .sequencing_submit_pre_acquire_duration
            .observe(pre_acquire_start.elapsed().as_secs_f64());

        // Log warnings for administrative transactions that fail to get sequenced
        let _monitor = if !is_soft_bundle
            && matches!(
                transactions[0].kind,
                ConsensusTransactionKind::EndOfPublish(_)
                    | ConsensusTransactionKind::CapabilityNotificationV1(_)
                    | ConsensusTransactionKind::RandomnessDkgMessage(_, _)
                    | ConsensusTransactionKind::RandomnessDkgConfirmation(_, _)
                    | ConsensusTransactionKind::OverloadNotificationV1(_, _, _)
                    | ConsensusTransactionKind::TransactionDenyRuleProposal(_)
            ) {
            let transaction_keys = transaction_keys.clone();
            Some(CancelOnDrop(spawn_monitored_task!(async {
                let mut i = 0u64;
                loop {
                    i += 1;
                    const WARN_DELAY_S: u64 = 30;
                    tokio::time::sleep(Duration::from_secs(WARN_DELAY_S)).await;
                    let total_wait = i * WARN_DELAY_S;
                    warn!(
                        "Still waiting {} seconds for transactions {:?} to commit in consensus",
                        total_wait, transaction_keys
                    );
                }
            })))
        } else {
            None
        };

        if let Some(processed_waiter) = processed_waiter {
            debug!("Submitting {:?} to consensus", transaction_keys);

            // populate the position only when this authority submits the transaction
            // to consensus
            guard.position = Some(position);
            guard.positions_moved = Some(positions_moved);
            guard.preceding_disconnected = Some(preceding_disconnected);

            let _permit: Option<SemaphorePermit> = if high_priority {
                None
            } else {
                let permit_wait_start = Instant::now();
                let permit = self
                    .submit_semaphore
                    .acquire()
                    .count_in_flight(self.metrics.sequencing_in_flight_semaphore_wait.clone())
                    .await
                    .expect("Consensus adapter does not close semaphore");
                self.metrics
                    .sequencing_submit_permit_wait_duration
                    .observe(permit_wait_start.elapsed().as_secs_f64());
                Some(permit)
            };
            // Timed from acquire-success so the hold excludes the wait above,
            // which `sequencing_submit_permit_wait_duration` already covers.
            // High-priority messages take no permit, so they are not timed.
            let _permit_hold_observer = (!high_priority).then(|| {
                let permit_held_start = Instant::now();
                let permit_hold_metric =
                    self.metrics.sequencing_submit_permit_hold_duration.clone();
                scopeguard::guard((), move |_| {
                    permit_hold_metric.observe(permit_held_start.elapsed().as_secs_f64());
                })
            });
            let _in_flight_submission_guard =
                GaugeGuard::acquire(&self.metrics.sequencing_in_flight_submissions);

            // We enter this branch when in select above await_submit completed and
            // processed_waiter is pending This means it is time for us to
            // submit transaction to consensus
            let submit_inner = async {
                const RETRY_DELAY_STEP: Duration = Duration::from_secs(1);

                loop {
                    // Submit the transaction to consensus and return the submit result with a
                    // status waiter
                    let Some(status_waiter) = self
                        .submit_inner(
                            &transactions,
                            epoch_store,
                            &transaction_keys,
                            tx_type,
                            is_soft_bundle,
                        )
                        .await
                    else {
                        return false;
                    };

                    match status_waiter.await {
                        Ok(BlockStatusInternal::Sequenced) => {
                            self.metrics
                                .sequencing_certificate_status
                                .with_label_values(&[tx_type, "sequenced"])
                                .inc();
                            // Block has been sequenced. Nothing more to do, we do have guarantees
                            // that the transaction will appear in consensus output.
                            trace!(
                                "Transaction {transaction_keys:?} has been sequenced by consensus."
                            );
                            break;
                        }
                        Ok(BlockStatusInternal::GarbageCollected) => {
                            self.metrics
                                .sequencing_certificate_status
                                .with_label_values(&[tx_type, "garbage_collected"])
                                .inc();
                            // Block has been garbage collected and we have no guarantees that the
                            // transaction will appear in consensus output. We'll
                            // resubmit the transaction to consensus. If the transaction has been
                            // already "processed", then probably someone else has submitted
                            // the transaction and managed to get sequenced. Then this future will
                            // have been cancelled anyways so no need to check here on the processed
                            // output.
                            debug!(
                                "Transaction {transaction_keys:?} was garbage collected before being sequenced. Will be retried."
                            );
                            time::sleep(RETRY_DELAY_STEP).await;
                            continue;
                        }
                        Err(err) => {
                            warn!(
                                "Error while waiting for status from consensus for transactions {transaction_keys:?}, with error {:?}. Will be retried.",
                                err
                            );
                            time::sleep(RETRY_DELAY_STEP).await;
                            continue;
                        }
                    }
                }

                true
            };

            guard.processed_method = match select(processed_waiter, submit_inner.boxed()).await {
                Either::Left((observed_via_consensus, _submit_inner)) => observed_via_consensus,
                Either::Right((true, processed_waiter)) => {
                    debug!("Submitted {transaction_keys:?} to consensus");
                    processed_waiter.await
                }
                // Consensus does not process transactions it refuses, so
                // there is nothing to wait for. They are removed from the
                // pending table below.
                Either::Right((false, _processed_waiter)) => ProcessedMethod::Refused,
            };
        }
        debug!("{transaction_keys:?} processed by consensus");

        let consensus_keys: Vec<_> = transactions.iter().map(|t| t.key()).collect();
        epoch_store
            .remove_pending_consensus_transactions(&consensus_keys)
            .expect("Storage error when removing consensus transaction");

        let is_user_tx = is_soft_bundle
            || if epoch_store.protocol_config().enable_pcool_flow() {
                // In the P-COOL flow, the `UserTransactionV1` kind corresponds
                // to user transactions. Routed through the
                // shared predicate so a new user-transaction kind is
                // classified in one place.
                transactions[0].kind.is_user_transaction()
            } else {
                // In the certificate mode, `CertifiedTransaction` kind corresponds
                // to user transactions.
                transactions[0].is_user_certificate()
            };
        let send_end_of_publish = if is_user_tx {
            if epoch_store.protocol_config().enable_pcool_flow() {
                // In the P-COOL flow, `EndOfPublish` is sent solely from
                // `close_epoch`. There is no pending certificate drain to
                // monitor here, and sending from this per-transaction callback
                // would produce N duplicate EndOfPublish messages (one per
                // in-flight user transaction completing after `RejectUserCerts`
                // is set).
                false
            } else {
                // In certificate mode, `EndOfPublish` is sent once the list of
                // pending consensus certificates is drained. Multiple tasks can
                // enter here concurrently with `pending_count == 0`, producing
                // duplicate messages — this is rare and does not affect
                // correctness.
                //
                // Note: there could be a race condition here where we enter
                // this check in `RejectAllCerts` state. In that case we don't
                // need to send `EndOfPublish` because the condition to enter
                // `RejectAllCerts` is when 2f+1 other validators already
                // sequenced their `EndOfPublish` message.
                //
                // TODO: This entire certificate-mode drain logic can be removed
                // once the certificate flow is fully cleaned up.
                if epoch_store
                    .get_reconfig_state_read_lock_guard()
                    .is_reject_user_certs()
                {
                    let pending_count = epoch_store.pending_consensus_certificates_count();
                    debug!(epoch=?epoch_store.epoch(), ?pending_count, "Deciding whether to send EndOfPublish");

                    pending_count == 0 // send end of epoch if no pending certificates
                } else {
                    false
                }
            }
        } else {
            false
        };
        if send_end_of_publish {
            // Spawn a separate task for EndOfPublish so that
            // submit_and_wait_inner returns promptly after the original
            // transaction is processed. Awaiting the retry loop inline
            // would hold the InflightDropGuard and inflate in-flight
            // metrics for the duration of retries.
            let adapter = self.clone();
            let epoch_store = epoch_store.clone();
            spawn_monitored_task!(async move {
                if epoch_store
                    .within_alive_epoch(adapter.submit_end_of_publish_with_retry(&epoch_store))
                    .await
                    .is_err()
                {
                    warn!(
                        epoch = ?epoch_store.epoch(),
                        "EndOfPublish submission cancelled: epoch has ended",
                    );
                }
            });
        }
        if guard.processed_method != ProcessedMethod::Refused {
            self.metrics
                .sequencing_certificate_success
                .with_label_values(&[tx_type])
                .inc();
        }
    }

    /// Submits `transactions` to consensus, retrying until consensus takes
    /// them, and returns the receiver for the status of the block that
    /// includes them. Returns `None` when consensus refuses them as larger than
    /// it accepts.
    async fn submit_inner(
        self: &Arc<Self>,
        transactions: &[ConsensusTransaction],
        epoch_store: &Arc<AuthorityPerEpochStore>,
        transaction_keys: &[SequencedConsensusTransactionKey],
        tx_type: &str,
        is_soft_bundle: bool,
    ) -> Option<BlockStatusReceiver> {
        let ack_start = Instant::now();
        let mut retries: u32 = 0;

        let status_waiter = loop {
            match self
                .consensus_client
                .submit(transactions, epoch_store)
                .await
            {
                Err(
                    err @ IotaError::UserInput {
                        error: UserInputError::SizeLimitExceeded { .. },
                    },
                ) => {
                    warn!(
                        "Consensus refuses transactions {transaction_keys:?} as larger than it \
                            accepts, so they are not submitted again: {err:?}"
                    );
                    self.metrics
                        .sequencing_certificate_failures
                        .with_label_values(&[tx_type])
                        .inc();

                    return None;
                }
                Err(err) => {
                    // This can happen during reconfig, or when consensus has full internal buffers
                    // and needs to back pressure, so retry a few times before logging warnings.
                    if retries > 30
                        || (retries > 3 && (is_soft_bundle || !transactions[0].kind.is_dkg()))
                    {
                        warn!(
                            "Failed to submit transactions {transaction_keys:?} to consensus: {err:?}. Retry #{retries}"
                        );
                    }
                    self.metrics
                        .sequencing_certificate_failures
                        .with_label_values(&[tx_type])
                        .inc();
                    retries += 1;

                    if !is_soft_bundle && transactions[0].kind.is_dkg() {
                        // Shorter delay for DKG messages, which are time-sensitive and happen at
                        // start-of-epoch when submit errors due to active reconfig are likely.
                        time::sleep(Duration::from_millis(100)).await;
                    } else {
                        time::sleep(Duration::from_secs(10)).await;
                    };
                }
                Ok(status_waiter) => {
                    break status_waiter;
                }
            }
        };

        // we want to record the num of retries when reporting latency but to avoid
        // label cardinality we do some simple bucketing to give us a good
        // enough idea of how many retries happened associated with the latency.
        let bucket = match retries {
            0..=10 => retries.to_string(), // just report the retry count as is
            11..=20 => "between_10_and_20".to_string(),
            21..=50 => "between_20_and_50".to_string(),
            51..=100 => "between_50_and_100".to_string(),
            _ => "over_100".to_string(),
        };

        self.metrics
            .sequencing_acknowledge_latency
            .with_label_values(&[bucket.as_str(), tx_type])
            .observe(ack_start.elapsed().as_secs_f64());

        Some(status_waiter)
    }

    /// Waits for transactions to appear either to consensus output or been
    /// executed via a checkpoint (state sync).
    /// Returns the processed method, whether the transactions have been
    /// processed via consensus, or have been synced via checkpoint.
    async fn await_consensus_or_checkpoint(
        self: &Arc<Self>,
        transaction_keys: Vec<SequencedConsensusTransactionKey>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> ProcessedMethod {
        let notifications = FuturesUnordered::new();
        for transaction_key in transaction_keys {
            let transaction_digests = match transaction_key {
                SequencedConsensusTransactionKey::External(
                    ConsensusTransactionKey::Certificate(digest),
                )
                | SequencedConsensusTransactionKey::External(
                    ConsensusTransactionKey::UserTransaction(digest),
                ) => vec![digest],
                _ => vec![],
            };

            let checkpoint_synced_future = if let SequencedConsensusTransactionKey::External(
                ConsensusTransactionKey::CheckpointSignature(_, checkpoint_sequence_number),
            ) = transaction_key
            {
                // If the transaction is a checkpoint signature, we can also wait to get
                // notified when a checkpoint with equal or higher sequence
                // number has been already synced. This way we don't try to unnecessarily
                // sequence the signature for an already verified checkpoint.
                Either::Left(
                    self.checkpoint_store
                        .notify_read_synced_checkpoint(checkpoint_sequence_number),
                )
            } else {
                Either::Right(future::pending())
            };

            // We wait for each transaction individually to be processed by consensus,
            // executed in a checkpoint or dropped. We could equally just get
            // notified in aggregate when all transactions are processed, but
            // with this approach can get notified in a more fine-grained way as
            // transactions can be marked as processed in different ways. This
            // is mostly a concern for the soft-bundle transactions.
            let dropped_digest = transaction_digests.first().copied();
            notifications.push(async move {
                tokio::select! {
                    processed = epoch_store.consensus_messages_processed_notify(vec![transaction_key]) => {
                        processed.expect("Storage error when waiting for consensus message processed");
                        self.metrics.sequencing_certificate_processed.with_label_values(&["consensus"]).inc();
                        return ProcessedMethod::Consensus;
                    },
                    processed = epoch_store.transactions_executed_in_checkpoint_notify(transaction_digests), if !transaction_digests.is_empty() => {
                        processed.expect("Storage error when waiting for transaction executed in checkpoint");
                        self.metrics.sequencing_certificate_processed.with_label_values(&["checkpoint"]).inc();
                    }
                    _ = checkpoint_synced_future => {
                        self.metrics.sequencing_certificate_processed.with_label_values(&["synced_checkpoint"]).inc();
                    }
                    _ = async move {
                        if let Some(d) = dropped_digest {
                            let _err = epoch_store.notify_read_any_drop(d).await;
                        } else {
                            future::pending::<()>().await;
                        }
                    } => {
                        self.metrics.sequencing_certificate_processed.with_label_values(&["dropped"]).inc();
                        return ProcessedMethod::Dropped;
                    }
                }
                ProcessedMethod::Checkpoint
            });
        }

        let processed_methods = notifications.collect::<Vec<ProcessedMethod>>().await;
        if processed_methods.contains(&ProcessedMethod::Dropped) {
            ProcessedMethod::Dropped
        } else if processed_methods.contains(&ProcessedMethod::Checkpoint) {
            ProcessedMethod::Checkpoint
        } else {
            ProcessedMethod::Consensus
        }
    }

    /// Submits an `EndOfPublish` message to consensus with exponential
    /// backoff (capped at `MAX_BACKOFF`). Retries indefinitely on any
    /// error — both transient failures (e.g. DB write errors in
    /// `insert_pending_consensus_transactions`) and permanent ones (e.g.
    /// `EpochEnded` from `tables()`). A missing `EndOfPublish` would
    /// stall the epoch, so the loop never gives up on its own.
    ///
    /// Callers **must** wrap this with `epoch_store.within_alive_epoch()`
    /// to cancel retries when the epoch terminates — this is the
    /// mechanism that stops the loop on permanent `EpochEnded` errors.
    async fn submit_end_of_publish_with_retry(
        self: &Arc<Self>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) {
        const INITIAL_BACKOFF: Duration = Duration::from_millis(100);
        const MAX_BACKOFF: Duration = Duration::from_secs(10);

        info!(
            epoch = ?epoch_store.epoch(),
            authority = ?self.authority,
            "Sending EndOfPublish message to consensus",
        );

        let mut attempt: u32 = 0;
        loop {
            match self.submit(
                ConsensusTransaction::new_end_of_publish(self.authority),
                None,
                epoch_store,
            ) {
                Ok(_) => return,
                Err(IotaError::EpochEnded(_)) => {
                    warn!(
                        epoch = ?epoch_store.epoch(),
                        authority = ?self.authority,
                        "EndOfPublish submission stopped: epoch has ended",
                    );
                    return;
                }
                Err(err) => {
                    let backoff = (INITIAL_BACKOFF * 2u32.pow(attempt.min(10))).min(MAX_BACKOFF);
                    warn!(
                        epoch = ?epoch_store.epoch(),
                        authority = ?self.authority,
                        attempt,
                        "Failed to submit EndOfPublish, retrying in {:?}: {:?}",
                        backoff,
                        err,
                    );
                    tokio::time::sleep(backoff).await;
                    attempt = attempt.saturating_add(1);
                }
            }
        }
    }
}

impl CheckConnection for ConnectionMonitorStatus {
    fn check_connection(
        &self,
        ourself: &AuthorityName,
        authority: &AuthorityName,
    ) -> Option<ConnectionStatus> {
        if ourself == authority {
            return Some(ConnectionStatus::Connected);
        }

        let mapping = self.authority_names_to_peer_ids.load_full();
        let peer_id = match mapping.get(authority) {
            Some(p) => p,
            None => {
                warn!(
                    "failed to find peer {:?} in connection monitor listener",
                    authority
                );
                return None;
            }
        };

        let res = match self.connection_statuses.try_get(peer_id) {
            TryResult::Present(c) => Some(c.value().clone()),
            TryResult::Absent => None,
            TryResult::Locked => {
                // update is in progress, assume the status is still or becoming disconnected
                Some(ConnectionStatus::Disconnected)
            }
        };
        res
    }
    fn update_mapping_for_epoch(
        &self,
        authority_names_to_peer_ids: HashMap<AuthorityName, PeerId>,
    ) {
        self.authority_names_to_peer_ids
            .swap(Arc::new(authority_names_to_peer_ids));
    }
}

impl CheckConnection for ConnectionMonitorStatusForTests {
    fn check_connection(
        &self,
        _ourself: &AuthorityName,
        _authority: &AuthorityName,
    ) -> Option<ConnectionStatus> {
        Some(ConnectionStatus::Connected)
    }
    fn update_mapping_for_epoch(
        &self,
        _authority_names_to_peer_ids: HashMap<AuthorityName, PeerId>,
    ) {
    }
}

/// Whether a lone `transaction` goes ahead of this validator's own user
/// transactions: it skips the submit semaphore and uses the consensus priority
/// lane. Any other kind, including a new one, keeps the normal path.
pub(crate) fn is_high_priority(transaction: &ConsensusTransaction) -> bool {
    // Only messages this validator creates for itself, at a rate it bounds,
    // and whose position against its user transactions no handler relies on.
    // `EndOfPublish` is not one: peers drop this validator's user transactions
    // sequenced after it.
    matches!(
        transaction.kind,
        ConsensusTransactionKind::CheckpointSignature(_)
            | ConsensusTransactionKind::CapabilityNotificationV1(_)
            | ConsensusTransactionKind::RandomnessDkgMessage(..)
            | ConsensusTransactionKind::RandomnessDkgConfirmation(..)
            | ConsensusTransactionKind::MisbehaviorReport(_)
            | ConsensusTransactionKind::OverloadNotificationV1(..)
            | ConsensusTransactionKind::TransactionDenyRuleProposal(_)
    )
}

pub fn get_position_in_list(
    search_authority: AuthorityName,
    positions: Vec<AuthorityName>,
) -> usize {
    positions
        .into_iter()
        .find_position(|authority| *authority == search_authority)
        .expect("Couldn't find ourselves in shuffled committee")
        .0
}

impl ReconfigurationInitiator for Arc<ConsensusAdapter> {
    /// This method is called externally to begin reconfiguration.
    /// It transitions the reconfig state to reject new user transactions.
    /// `ConsensusAdapter` will send `EndOfPublish` once all pending
    /// transactions are drained (in the certificate mode) or right away
    /// (in the P-COOL flow). Submission is asynchronous —
    /// a background task handles retries so this method returns promptly.
    fn close_epoch(&self, epoch_store: &Arc<AuthorityPerEpochStore>) {
        let send_end_of_publish = {
            let reconfig_guard = epoch_store.get_reconfig_state_write_lock_guard();
            if !reconfig_guard.should_accept_user_certs() {
                // Allow caller to call this method multiple times
                return;
            }

            let send_end_of_publish = if epoch_store.protocol_config().enable_pcool_flow() {
                // In the P-COOL flow, there are no pending consensus
                // certificates, so `EndOfPublish` is always sent immediately.
                debug!(epoch=?epoch_store.epoch(), "Closing epoch in P-COOL mode");

                true
            } else {
                // In certificate mode, `EndOfPublish` is sent only once the list
                // of pending consensus certificates is drained.
                let pending_count = epoch_store.pending_consensus_certificates_count();
                debug!(epoch=?epoch_store.epoch(), ?pending_count, "Trying to close epoch");

                pending_count == 0 // send end of epoch if no pending certificates
            };

            epoch_store.close_user_certs(reconfig_guard);

            send_end_of_publish
            // reconfig_guard lock is dropped here.
        };

        if send_end_of_publish {
            // Spawned because ReconfigurationInitiator::close_epoch is
            // sync — it cannot await. This is safe: by this point
            // close_user_certs() has already set the reconfig state to
            // reject new transactions, so no further user work depends
            // on this method returning. The background task retries
            // until the message is delivered or the epoch terminates.
            let adapter = self.clone();
            let epoch_store = epoch_store.clone();
            spawn_monitored_task!(async move {
                if epoch_store
                    .within_alive_epoch(adapter.submit_end_of_publish_with_retry(&epoch_store))
                    .await
                    .is_err()
                {
                    warn!(
                        epoch = ?epoch_store.epoch(),
                        "EndOfPublish submission cancelled: epoch has ended",
                    );
                }
            });
        }
    }
}

struct CancelOnDrop<T>(JoinHandle<T>);

impl<T> Deref for CancelOnDrop<T> {
    type Target = JoinHandle<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> Drop for CancelOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A slot in the consensus queue, counted in `num_inflight_transactions`
/// until it is dropped. Take one with
/// [`ConsensusAdapter::reserve_inflight_slot()`].
#[must_use = "dropping the slot releases it"]
pub(crate) struct InflightSlot {
    adapter: Arc<ConsensusAdapter>,
    queue_length_before: u64,
    /// When the slot was taken.
    taken_at: Instant,
}

/// Consecutive P-COOL admission decisions with the same outcome at the
/// consensus queue checks.
struct AdmissionStretch {
    /// Whether the consensus queue checks accepted these decisions'
    /// transactions.
    accepted: bool,
    decisions: u64,
    first_at: Instant,
    last_at: Instant,
}

impl InflightSlot {
    /// Length of the consensus queue just before this slot was taken: every
    /// slot taken earlier and not yet released, including those of
    /// admissions still in progress.
    pub(crate) fn queue_length_before(&self) -> u64 {
        self.queue_length_before
    }
}

impl Drop for InflightSlot {
    fn drop(&mut self) {
        self.adapter
            .num_inflight_transactions
            .fetch_sub(1, Ordering::SeqCst);
    }
}

/// Tracks number of inflight consensus requests and relevant metrics
struct InflightDropGuard<'a> {
    adapter: &'a Arc<ConsensusAdapter>,
    /// The submission's [`InflightSlot`], released first when the guard
    /// drops.
    slot: Option<InflightSlot>,
    /// When the slot was taken, if the transaction took it at admission.
    admitted_at: Option<Instant>,
    start: Instant,
    position: Option<usize>,
    positions_moved: Option<usize>,
    preceding_disconnected: Option<usize>,
    tx_type: &'static str,
    processed_method: ProcessedMethod,
    /// Whether the submission's latency is reported to the latency observer.
    /// User transactions are not: at an epoch change they wait for the
    /// consensus of their epoch to start, which is not consensus latency.
    sample_latency: bool,
}

#[derive(PartialEq, Eq, Copy, Clone)]
enum ProcessedMethod {
    Consensus,
    Checkpoint,
    Dropped,
    /// Consensus refused the submission as larger than it accepts, so the
    /// transactions were removed from the pending table without being
    /// processed.
    Refused,
}

impl<'a> InflightDropGuard<'a> {
    /// Returns a guard that holds the submission's [`InflightSlot`] and
    /// counts the submission in the `sequencing_certificate_inflight` metric
    /// until the guard is dropped. `slot` is the [`InflightSlot`] the
    /// transaction already holds, taken at admission or when it was recovered
    /// after a restart, if any; without one, the guard takes a slot now.
    pub fn acquire(
        adapter: &'a Arc<ConsensusAdapter>,
        tx_type: &'static str,
        slot: Option<InflightSlot>,
    ) -> Self {
        let admitted_at = slot.as_ref().map(|slot| slot.taken_at);
        let slot = slot.unwrap_or_else(|| adapter.reserve_inflight_slot());
        adapter
            .metrics
            .sequencing_certificate_inflight
            .with_label_values(&[tx_type])
            .inc();
        adapter
            .metrics
            .sequencing_certificate_attempt
            .with_label_values(&[tx_type])
            .inc();

        Self {
            adapter,
            slot: Some(slot),
            admitted_at,
            start: Instant::now(),
            position: None,
            positions_moved: None,
            preceding_disconnected: None,
            tx_type,
            processed_method: ProcessedMethod::Consensus,
            sample_latency: true,
        }
    }
}

impl Drop for InflightDropGuard<'_> {
    fn drop(&mut self) {
        // Release the slot here instead of when the field is dropped after
        // this function, so `num_inflight_transactions` goes down together
        // with the `sequencing_certificate_inflight` gauge below.
        drop(self.slot.take());
        self.adapter
            .metrics
            .sequencing_certificate_inflight
            .with_label_values(&[self.tx_type])
            .dec();

        let position = if let Some(position) = self.position {
            self.adapter
                .metrics
                .sequencing_certificate_authority_position
                .observe(position as f64);
            position.to_string()
        } else {
            "not_submitted".to_string()
        };

        if let Some(positions_moved) = self.positions_moved {
            self.adapter
                .metrics
                .sequencing_certificate_positions_moved
                .observe(positions_moved as f64);
        };

        if let Some(preceding_disconnected) = self.preceding_disconnected {
            self.adapter
                .metrics
                .sequencing_certificate_preceding_disconnected
                .observe(preceding_disconnected as f64);
        };

        let latency = self.start.elapsed();
        let processed_method = match self.processed_method {
            ProcessedMethod::Consensus => "processed_via_consensus",
            ProcessedMethod::Checkpoint => "processed_via_checkpoint",
            ProcessedMethod::Dropped => "dropped",
            ProcessedMethod::Refused => "refused_by_consensus",
        };
        self.adapter
            .metrics
            .sequencing_certificate_latency
            .with_label_values(&[position.as_str(), self.tx_type, processed_method])
            .observe(latency.as_secs_f64());
        if let Some(admitted_at) = self.admitted_at {
            self.adapter
                .metrics
                .consensus_queue_wait_since_admission
                .with_label_values(&[self.tx_type, processed_method])
                .observe(admitted_at.elapsed().as_secs_f64());
        }

        // Only sample latency after consensus quorum is up. Otherwise, the wait for
        // consensus quorum at the beginning of an epoch can distort the sampled
        // latencies. Technically there are more system transaction types that
        // can be included in samples after the first consensus commit, but this
        // set of types should be enough.
        if self.position == Some(0) {
            // Transaction types below require quorum existed in the current epoch.
            // TODO: refactor tx_type to enum.
            let sampled = matches!(
                self.tx_type,
                "shared_certificate" | "owned_certificate" | "checkpoint_signature" | "soft_bundle"
            );
            // Exclude checkpoint-synced and dropped txs from the latency observer:
            // their latency reflects state-sync timing or rejection, not consensus
            // throughput, and would skew the observed consensus latency.
            if self.sample_latency && sampled && self.processed_method == ProcessedMethod::Consensus
            {
                self.adapter.latency_observer.report(latency);
            }
        }
    }
}

impl SubmitToConsensus for Arc<ConsensusAdapter> {
    fn submit_to_consensus(
        &self,
        transactions: &[ConsensusTransaction],
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> IotaResult {
        self.submit_batch(transactions, None, epoch_store)
            .map(|_| ())
    }
}

/// Checks that consensus accepts `transactions` as one submission, by the
/// rule Starfish applies to their serialized sizes,
/// [`starfish_core::check_transactions_fit()`].
///
/// # Errors
///
/// [`UserInputError::SizeLimitExceeded`] naming the limit exceeded, and
/// [`IotaError::TransactionSerialization`] when a transaction cannot be
/// serialized. For the total size, `value` is the total up to and including
/// the first transaction that takes it over the limit, not the size of the
/// whole submission.
fn check_consensus_transactions_fit(
    transactions: &[ConsensusTransaction],
    protocol_config: &ProtocolConfig,
) -> IotaResult {
    let transaction_sizes = transactions
        .iter()
        .map(|transaction| {
            bcs::serialized_size(transaction)
                .map(|size| size as u64)
                .map_err(|error| IotaError::TransactionSerialization {
                    error: error.to_string(),
                })
        })
        .collect::<IotaResult<Vec<_>>>()?;

    starfish_core::check_transactions_fit(
        &transaction_sizes,
        starfish_core::BlockTransactionLimits::new(protocol_config),
    )
    .map_err(|error| to_iota_error(error.into()))
}

pub fn position_submit_certificate(
    committee: &Committee,
    ourselves: &AuthorityName,
    tx_digest: &TransactionDigest,
) -> usize {
    let validators = committee.shuffle_by_stake_from_tx_digest(tx_digest);
    get_position_in_list(*ourselves, validators)
}

#[cfg(test)]
mod adapter_tests {
    use std::{sync::Arc, time::Duration};

    use fastcrypto::{
        bls12381::min_sig::BLS12381PrivateKey,
        traits::{KeyPair, ToFromBytes},
    };
    use iota_sdk_types::TransactionDigest;
    use iota_types::{
        committee::Committee,
        crypto::{AuthorityKeyPair, AuthorityPublicKeyBytes},
    };

    use super::{InflightDropGuard, position_submit_certificate};
    use crate::{
        checkpoints::CheckpointStore,
        consensus_adapter::{
            ConnectionMonitorStatusForTests, ConsensusAdapter, ConsensusAdapterMetrics,
            ConsensusOverloadReason,
        },
        starfish_adapter::LazyStarfishClient,
    };

    /// Each admission decision is recorded in the fill histogram at once, by
    /// outcome; a stretch of decisions with the same outcome is recorded when a
    /// decision with the other outcome ends it. The settings gauge reports what
    /// the adapter was built with.
    #[tokio::test]
    async fn admission_outcomes_are_recorded_by_stretch() {
        let committee = test_committee();
        let adapter = ConsensusAdapter::new(
            Arc::new(LazyStarfishClient::new()),
            CheckpointStore::new_for_tests(),
            *committee.authority_by_index(0).unwrap(),
            Arc::new(ConnectionMonitorStatusForTests {}),
            1_000,
            400,
            None,
            None,
            ConsensusAdapterMetrics::new_test(),
            50,
            100,
            false,
        );
        let setting = |name: &str| {
            adapter
                .metrics
                .consensus_queue_settings
                .with_label_values(&[name])
                .get()
        };
        assert_eq!(setting("max_pending_transactions"), 1_000);
        assert_eq!(setting("soft_limit_pct"), 50);
        assert_eq!(setting("saturation_pct"), 100);
        assert_eq!(setting("submit_permits"), 400);
        assert_eq!(setting("semaphore_shedding_enabled"), 0);

        for (queue_length, accepted) in [
            (500, true),
            (600, true),
            (1_000, false),
            (1_000, false),
            (1_000, false),
            (900, true),
        ] {
            adapter.record_admission_outcome(queue_length, accepted);
        }

        let fill = |outcome: &str| {
            adapter
                .metrics
                .consensus_queue_fill_at_admission
                .with_label_values(&[outcome])
        };
        assert_eq!(fill("accepted").get_sample_count(), 3);
        assert_eq!(fill("accepted").get_sample_sum(), 50.0 + 60.0 + 90.0);
        assert_eq!(fill("rejected").get_sample_count(), 3);
        assert_eq!(fill("rejected").get_sample_sum(), 300.0);

        // Two stretches have ended: two acceptances, then three rejections.
        // The last acceptance starts a stretch that has not ended yet.
        let length = |outcome: &str| {
            adapter
                .metrics
                .consensus_queue_admission_stretch_length
                .with_label_values(&[outcome])
        };
        assert_eq!(length("accepted").get_sample_count(), 1);
        assert_eq!(length("accepted").get_sample_sum(), 2.0);
        assert_eq!(length("rejected").get_sample_count(), 1);
        assert_eq!(length("rejected").get_sample_sum(), 3.0);
        let duration_count = |outcome: &str| {
            adapter
                .metrics
                .consensus_queue_admission_stretch_duration
                .with_label_values(&[outcome])
                .get_sample_count()
        };
        assert_eq!(duration_count("accepted"), 1);
        assert_eq!(duration_count("rejected"), 1);
    }

    /// A slot counts in the consensus queue from the moment it is taken until
    /// it is dropped, on its own or inside the guard it was passed to.
    #[tokio::test]
    async fn an_inflight_slot_counts_until_it_is_dropped() {
        let adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
            AuthorityPublicKeyBytes::ZERO,
        ));
        assert_eq!(adapter.num_inflight_transactions(), 0);

        let first = adapter.reserve_inflight_slot();
        let second = adapter.reserve_inflight_slot();
        assert_eq!(first.queue_length_before(), 0);
        assert_eq!(second.queue_length_before(), 1);
        assert_eq!(adapter.num_inflight_transactions(), 2);

        drop(second);
        assert_eq!(adapter.num_inflight_transactions(), 1);

        // The guard takes over a slot taken at admission without counting it
        // again, and releases it when it drops.
        let guard = InflightDropGuard::acquire(&adapter, "owned_user_transaction", Some(first));
        assert_eq!(adapter.num_inflight_transactions(), 1);
        drop(guard);
        assert_eq!(adapter.num_inflight_transactions(), 0);

        // Without one, the guard takes a slot itself.
        let guard = InflightDropGuard::acquire(&adapter, "checkpoint_signature", None);
        assert_eq!(adapter.num_inflight_transactions(), 1);
        drop(guard);
        assert_eq!(adapter.num_inflight_transactions(), 0);

        // Only the slot taken at admission records the wait since admission.
        let wait = |tx_type: &str| {
            adapter
                .metrics
                .consensus_queue_wait_since_admission
                .with_label_values(&[tx_type, "processed_via_consensus"])
                .get_sample_count()
        };
        assert_eq!(wait("owned_user_transaction"), 1);
        assert_eq!(wait("checkpoint_signature"), 0);
    }

    /// A committee built from fixed keys and stakes, so the submission order
    /// these tests check depends only on the code under test, not on `rand`
    /// or on how fastcrypto generates keys.
    fn test_committee() -> Committee {
        const STAKES: [u64; 10] = [3, 7, 1, 9, 4, 4, 2, 8, 5, 6];
        let authorities = STAKES
            .iter()
            .enumerate()
            .map(|(i, stake)| {
                let key_pair = AuthorityKeyPair::from(
                    BLS12381PrivateKey::from_bytes(&[i as u8 + 1; 32]).unwrap(),
                );
                (AuthorityPublicKeyBytes::from(key_pair.public()), *stake)
            })
            .collect();
        Committee::new_for_testing_with_normalized_voting_power(0, authorities)
    }

    #[tokio::test]
    async fn test_await_submit_delay_user_transaction() {
        let committee = test_committee();

        // When we define max submit position and delay step
        let consensus_adapter = ConsensusAdapter::new(
            Arc::new(LazyStarfishClient::new()),
            CheckpointStore::new_for_tests(),
            *committee.authority_by_index(0).unwrap(),
            Arc::new(ConnectionMonitorStatusForTests {}),
            100_000,
            100_000,
            Some(1),
            Some(Duration::from_secs(2)),
            ConsensusAdapterMetrics::new_test(),
            50,
            100,
            true,
        );

        // transaction to submit
        let tx_digest = TransactionDigest::new([7; 32]);

        // Ensure that the original position is higher
        let (position, positions_moved, _) =
            consensus_adapter.submission_position(&committee, &tx_digest);
        assert_eq!(position, 8);
        assert_eq!(positions_moved, 0);

        // Make sure that position is set to max value 1
        let (delay_step, position, positions_moved, _) =
            consensus_adapter.await_submit_delay_user_transaction(&committee, &tx_digest);

        assert_eq!(position, 1);
        assert_eq!(delay_step, Duration::from_secs(2));
        assert_eq!(positions_moved, 0);

        // Without submit position and delay step
        let consensus_adapter = ConsensusAdapter::new(
            Arc::new(LazyStarfishClient::new()),
            CheckpointStore::new_for_tests(),
            *committee.authority_by_index(0).unwrap(),
            Arc::new(ConnectionMonitorStatusForTests {}),
            100_000,
            100_000,
            None,
            None,
            ConsensusAdapterMetrics::new_test(),
            50,
            100,
            true,
        );

        let (delay_step, position, positions_moved, _) =
            consensus_adapter.await_submit_delay_user_transaction(&committee, &tx_digest);

        assert_eq!(position, 8);

        // delay_step * position * 2 = 1 * 8 * 2 = 16
        assert_eq!(delay_step, Duration::from_secs(16));
        assert_eq!(positions_moved, 0);
    }

    #[test]
    fn test_position_submit_certificate() {
        let committee = test_committee();

        // many transaction digests, and account for validator selection
        const NUM_TEST_TRANSACTIONS: u32 = 1000;

        for tx_idx in 0..NUM_TEST_TRANSACTIONS {
            let mut digest_bytes = [0u8; 32];
            digest_bytes[..4].copy_from_slice(&tx_idx.to_le_bytes());
            let tx_digest = TransactionDigest::new(digest_bytes);

            let mut zero_found = false;
            for (name, _) in committee.members() {
                let f = position_submit_certificate(&committee, name, &tx_digest);
                assert!(f < committee.num_members());
                if f == 0 {
                    // One and only one validator gets position 0
                    assert!(!zero_found);
                    zero_found = true;
                }
            }
            assert!(zero_found);
        }
    }

    /// Tests [`ConsensusAdapter::check_consensus_limits_reason`]: it reports
    /// which of the two hard limits rejected a transaction, and agrees with
    /// [`ConsensusAdapter::check_consensus_hard_limits`].
    #[tokio::test]
    async fn test_check_consensus_limits_reason() {
        let committee = test_committee();
        let max_pending = 10;

        let adapter = ConsensusAdapter::new(
            Arc::new(LazyStarfishClient::new()),
            CheckpointStore::new_for_tests(),
            *committee.authority_by_index(0).unwrap(),
            Arc::new(ConnectionMonitorStatusForTests {}),
            max_pending,
            max_pending,
            None,
            None,
            ConsensusAdapterMetrics::new_test(),
            50,
            100,
            true,
        );

        // Idle adapter: both limits allow another transaction.
        assert_eq!(adapter.check_consensus_limits_reason(), None);
        assert!(adapter.check_consensus_hard_limits());

        // At the limit is still accepted; the check rejects only above it.
        adapter.set_num_inflight_transactions_for_testing(max_pending as u64);
        assert_eq!(adapter.check_consensus_limits_reason(), None);

        adapter.set_num_inflight_transactions_for_testing(max_pending as u64 + 1);
        assert_eq!(
            adapter.check_consensus_limits_reason(),
            Some(ConsensusOverloadReason::MaxPendingTxsExceeded),
        );
        assert!(!adapter.check_consensus_hard_limits());

        // With the in-flight count back under the limit, exhausting the
        // submission permits is reported separately.
        adapter.set_num_inflight_transactions_for_testing(0);
        let _permits = adapter
            .submit_semaphore
            .try_acquire_many(max_pending as u32)
            .expect("all permits should be free");
        assert_eq!(
            adapter.check_consensus_limits_reason(),
            Some(ConsensusOverloadReason::SemaphoreNoPermits),
        );
        assert!(!adapter.check_consensus_hard_limits());

        // The in-flight limit is checked first when both are exceeded.
        adapter.set_num_inflight_transactions_for_testing(max_pending as u64 + 1);
        assert_eq!(
            adapter.check_consensus_limits_reason(),
            Some(ConsensusOverloadReason::MaxPendingTxsExceeded),
        );
    }

    /// With `semaphore_shedding_enabled = false`, an exhausted
    /// `submit_semaphore` no longer rejects up front, while the
    /// `max_pending_transactions` limit still does.
    #[tokio::test]
    async fn test_check_consensus_limits_reason_semaphore_shedding_disabled() {
        let committee = test_committee();
        let max_pending = 10;

        let adapter = ConsensusAdapter::new(
            Arc::new(LazyStarfishClient::new()),
            CheckpointStore::new_for_tests(),
            *committee.authority_by_index(0).unwrap(),
            Arc::new(ConnectionMonitorStatusForTests {}),
            max_pending,
            max_pending,
            None,
            None,
            ConsensusAdapterMetrics::new_test(),
            50,
            100,
            false,
        );

        // Every permit taken, yet no rejection: the semaphore still bounds
        // concurrency through the submit path, it just no longer sheds.
        let _permits = adapter
            .submit_semaphore
            .try_acquire_many(max_pending as u32)
            .expect("all permits should be free");
        assert_eq!(adapter.submit_semaphore.available_permits(), 0);
        assert_eq!(adapter.check_consensus_limits_reason(), None);
        assert!(adapter.check_consensus_hard_limits());

        // The in-flight limit is unaffected by the flag.
        adapter.set_num_inflight_transactions_for_testing(max_pending as u64 + 1);
        assert_eq!(
            adapter.check_consensus_limits_reason(),
            Some(ConsensusOverloadReason::MaxPendingTxsExceeded),
        );
    }

    #[test]
    fn test_consensus_overload_reason_metric_labels() {
        assert_eq!(
            ConsensusOverloadReason::MaxPendingTxsExceeded.metric_label(),
            "consensus_max_pending_exceeded",
        );
        assert_eq!(
            ConsensusOverloadReason::SemaphoreNoPermits.metric_label(),
            "consensus_semaphore_no_permits",
        );
    }
}
