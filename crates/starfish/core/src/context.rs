// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{sync::Arc, time::SystemTime};

use iota_protocol_config::ProtocolConfig;
use starfish_config::{AuthorityIndex, Committee, Parameters};
#[cfg(test)]
use starfish_config::{NetworkKeyPair, ProtocolKeyPair};
#[cfg(test)]
use tempfile::TempDir;
use tokio::time::Instant;

#[cfg(test)]
use crate::metrics::test_metrics;
use crate::{
    block_header::{
        BlockTimestampMs, CommitmentVerifiedTransactions, Round, TransactionsCommitment,
    },
    metrics::Metrics,
    peer_responsiveness::PeerResponsiveness,
    transaction_ref::TransactionRef,
};

/// Context contains per-epoch configuration and metrics shared by all
/// components of this authority.
#[derive(Clone)]
pub(crate) struct Context {
    /// Timestamp of the start of the current epoch.
    pub epoch_start_timestamp_ms: u64,
    /// Index of this authority in the committee.
    pub own_index: AuthorityIndex,
    /// Committee of the current epoch.
    pub committee: Committee,
    /// Parameters of this authority.
    pub parameters: Parameters,
    /// Protocol configuration of current epoch.
    pub protocol_config: ProtocolConfig,
    /// Metrics of this authority.
    pub metrics: Arc<Metrics>,
    /// Access to local clock
    pub clock: Arc<Clock>,
    /// Tracks per-peer responsiveness to select peers for the transactions
    /// synchronizer, the commit syncer, the header synchronizer, and header
    /// and shard pushes. Shared per epoch.
    pub peer_responsiveness: Arc<PeerResponsiveness>,
    /// Commitment over an empty transaction list for this committee.
    pub(crate) empty_transactions_commitment: TransactionsCommitment,
    /// When this authority started.
    pub start_time: std::time::Instant,
}

impl Context {
    pub(crate) fn new(
        epoch_start_timestamp_ms: u64,
        own_index: AuthorityIndex,
        committee: Committee,
        parameters: Parameters,
        protocol_config: ProtocolConfig,
        metrics: Arc<Metrics>,
        clock: Arc<Clock>,
    ) -> Self {
        let peer_responsiveness = PeerResponsiveness::new(&committee, metrics.clone());
        let empty_transactions_commitment =
            TransactionsCommitment::compute_empty_transactions_commitment(&committee);
        Self {
            epoch_start_timestamp_ms,
            own_index,
            committee,
            parameters,
            protocol_config,
            metrics,
            clock,
            peer_responsiveness,
            empty_transactions_commitment,
            start_time: std::time::Instant::now(),
        }
    }

    /// Records how long after start this authority first reached `stage`.
    /// Callers record only stages that a restart in the middle of the epoch
    /// does not reach again.
    pub(crate) fn record_epoch_start_stage(&self, stage: &str) {
        let gauge = self
            .metrics
            .node_metrics
            .epoch_start_stage_ms
            .with_label_values(&[stage]);
        if gauge.get() == 0 {
            gauge.set(self.start_time.elapsed().as_millis() as i64);
        }
    }

    pub(crate) fn authority_hostname(&self, authority: AuthorityIndex) -> &str {
        self.committee.authority(authority).hostname.as_str()
    }

    pub(crate) fn empty_transactions_for_ref(
        &self,
        transaction_ref: TransactionRef,
    ) -> Option<CommitmentVerifiedTransactions> {
        (transaction_ref.transactions_commitment == self.empty_transactions_commitment)
            .then(|| CommitmentVerifiedTransactions::new_empty_from_ref(transaction_ref, None))
    }

    /// Lower bound (inclusive) on the round of an acknowledgment or non-own
    /// ancestor of a block at `block_round`.
    pub(crate) fn min_ref_round(&self, block_round: Round) -> Round {
        block_round.saturating_sub(self.protocol_config.gc_depth())
    }

    /// Whether leader blocks choose their acknowledgments by what the voters
    /// are expected to hold.
    pub(crate) fn adaptive_acknowledgments_enabled(&self) -> bool {
        self.parameters
            .enable_starfish_speed_adaptive_acknowledgments
    }

    /// Whether leader blocks also leave out our own transactions when the
    /// voters expected to hold them and the acknowledgments not left out weigh
    /// less than a quorum.
    pub(crate) fn adaptive_leader_transactions_enabled(&self) -> bool {
        self.adaptive_acknowledgments_enabled()
            && self
                .parameters
                .enable_starfish_speed_adaptive_leader_transactions
    }

    /// Create a test context with a committee of given size and even stake
    #[cfg(test)]
    pub(crate) fn new_for_test(
        committee_size: usize,
    ) -> (Self, Vec<(NetworkKeyPair, ProtocolKeyPair)>) {
        let (committee, keypairs) =
            starfish_config::local_committee_and_keys(0, vec![1; committee_size]);
        let metrics = test_metrics();
        let temp_dir = TempDir::new().unwrap();
        let clock = Arc::new(Clock::default());

        let context = Context::new(
            0,
            AuthorityIndex::new_for_test(0),
            committee,
            Parameters {
                db_path: temp_dir.keep(),
                commit_recovery_batch_size: 3,
                // Keep peer selection deterministic (no responsiveness ranking)
                // for the many tests that rely on stable peer order; tests that
                // exercise ranking opt in explicitly.
                enable_peer_responsiveness_ranking: false,
                // Tests enable bounded peer selection explicitly when needed.
                enable_bounded_header_advertisement: false,
                // Preserve ask-every-peer behavior in tests without stream samples.
                enable_shard_peer_selection: false,
                ..Default::default()
            },
            ProtocolConfig::get_for_max_version_UNSAFE(),
            metrics,
            clock,
        );
        (context, keypairs)
    }

    #[cfg(test)]
    pub(crate) fn with_epoch_start_timestamp_ms(mut self, epoch_start_timestamp_ms: u64) -> Self {
        self.epoch_start_timestamp_ms = epoch_start_timestamp_ms;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_authority_index(mut self, authority: AuthorityIndex) -> Self {
        self.own_index = authority;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_committee(mut self, committee: Committee) -> Self {
        self.empty_transactions_commitment =
            TransactionsCommitment::compute_empty_transactions_commitment(&committee);
        self.committee = committee;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_parameters(mut self, parameters: Parameters) -> Self {
        self.parameters = parameters;
        self
    }
}

/// A clock that allows to derive the current UNIX system timestamp while
/// guaranteeing that timestamp will be monotonically incremented, tolerating
/// ntp and system clock changes and corrections. Explicitly avoid to make
/// `[Clock]` cloneable to ensure that a single instance is shared behind an
/// `[Arc]` wherever is needed in order to make sure that consecutive calls to
/// receive the system timestamp will remain monotonically increasing.
pub struct Clock {
    initial_instant: Instant,
    initial_system_time: SystemTime,
    // `clock_drift` should be used only for testing
    #[cfg(any(test, msim))]
    clock_drift: BlockTimestampMs,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            initial_instant: Instant::now(),
            initial_system_time: SystemTime::now(),
            #[cfg(any(test, msim))]
            clock_drift: 0,
        }
    }
}

impl Clock {
    #[cfg(any(test, msim))]
    pub fn new_for_test(clock_drift: BlockTimestampMs) -> Self {
        Self {
            initial_instant: Instant::now(),
            initial_system_time: SystemTime::now(),
            clock_drift,
        }
    }

    // Returns the current time expressed as a UNIX timestamp in milliseconds.
    // Calculated with Tokio Instant to ensure monotonicity
    // and to allow testing with a tokio clock.
    pub(crate) fn timestamp_utc_ms(&self) -> BlockTimestampMs {
        let now: Instant = Instant::now();
        let monotonic_system_time = self
            .initial_system_time
            .checked_add(
                now.checked_duration_since(self.initial_instant)
                    .unwrap_or_else(|| {
                        panic!(
                            "current instant ({:?}) < initial instant ({:?})",
                            now, self.initial_instant
                        )
                    }),
            )
            .expect("Computing system time should not overflow");
        let timestamp = monotonic_system_time
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_else(|_| {
                panic!(
                    "system time ({:?}) < UNIX_EPOCH ({:?})",
                    monotonic_system_time,
                    SystemTime::UNIX_EPOCH,
                )
            })
            .as_millis() as BlockTimestampMs;
        // Apply clock drift only in test/msim environments to simulate clock skew
        // between nodes. In production builds, the clock_drift field doesn't exist,
        // and this returns the timestamp directly.
        #[cfg(any(test, msim))]
        {
            timestamp + self.clock_drift
        }
        #[cfg(not(any(test, msim)))]
        {
            timestamp
        }
    }
}
