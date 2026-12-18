// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use iota_types::committee::EpochId;
use parking_lot::Mutex;
use prometheus_filtered::{
    IntCounter, IntCounterVec, IntGauge, IntGaugeVec, MetricLevel, Registry,
    register_int_counter_vec_with_registry, register_int_counter_with_registry,
    register_int_gauge_vec_with_registry, register_int_gauge_with_registry,
};

pub struct EpochMetrics {
    /// The current epoch ID. This is updated only when the AuthorityState
    /// finishes reconfiguration.
    pub current_epoch: IntGauge,

    /// Current voting right of the validator in the protocol. Updated at the
    /// start of epochs.
    pub current_voting_right: IntGauge,

    /// Total duration of the epoch. This is measured from when the current
    /// epoch store is opened, until the current epoch store is replaced
    /// with the next epoch store.
    pub epoch_total_duration: IntGauge,

    /// Number of checkpoints in the epoch.
    pub epoch_checkpoint_count: IntGauge,

    /// Number of transactions in the epoch.
    pub epoch_transaction_count: IntGauge,

    /// Total amount of gas rewards (i.e. computation gas cost) in the epoch.
    pub epoch_total_gas_reward: IntGauge,

    // An active validator reconfigures through the following steps:
    // 1. Halt validator (a.k.a. close epoch) and stop accepting user transaction certs.
    // 2. Finishes processing all pending certificates and then send EndOfPublish message.
    // 3. Stop accepting messages from consensus after seeing 2f+1 EndOfPublish messages.
    // 4. Creating the last checkpoint of the epoch by augmenting it with AdvanceEpoch transaction.
    // 5. CheckpointExecutor finishes executing the last checkpoint, and triggers reconfiguration.
    // 6. During reconfiguration, we tear down consensus, reconfigure state (at which point we
    //    opens up user certs), and start consensus again.
    // 7. After reconfiguration, and eventually consensus starts successfully, at some point the
    //    first checkpoint of the new epoch will be created.
    // We introduce various metrics to cover the latency of above steps.
    /// The duration from when the epoch is closed (i.e. validator halted) to
    /// when all pending certificates are processed (i.e. ready to send
    /// EndOfPublish message). This is the duration of (1) through (2)
    /// above.
    pub epoch_pending_certs_processed_time_since_epoch_close_ms: IntGauge,

    /// The interval from when the epoch is closed to when we receive 2f+1
    /// EndOfPublish messages. This is the duration of (1) through (3)
    /// above.
    pub epoch_end_of_publish_quorum_time_since_epoch_close_ms: IntGauge,

    /// The interval from when the epoch is closed to when we created the last
    /// checkpoint of the epoch.
    /// This is the duration of (1) through (4) above.
    pub epoch_last_checkpoint_created_time_since_epoch_close_ms: IntGauge,

    /// The interval from when the epoch is closed to when we finished executing
    /// the last transaction of the checkpoint (and hence triggering
    /// reconfiguration process). This is the duration of (1) through (5)
    /// above.
    pub epoch_reconfig_start_time_since_epoch_close_ms: IntGauge,

    /// The total duration when this validator is halted, and hence does not
    /// accept certs from users. This is the duration of (1) through (6)
    /// above, and is the most important latency metric reflecting
    /// reconfiguration delay for each validator.
    pub epoch_validator_halt_duration_ms: IntGauge,

    /// The interval from when the epoch begins (i.e. right after state
    /// reconfigure, when the new epoch_store is created), to when the first
    /// checkpoint of the epoch is ready for creation locally. This is (7)
    /// above, and is a good proxy to how long it takes for the validator to
    /// become useful in the network after reconfiguration.
    // TODO: This needs to be reported properly.
    pub epoch_first_checkpoint_created_time_since_epoch_begin_ms: IntGauge,

    /// Whether we are running in safe mode where reward distribution and
    /// tokenomics are disabled.
    pub is_safe_mode: IntGauge,

    /// When building the last checkpoint of the epoch, we execute advance epoch
    /// transaction once without committing results to the store. It's
    /// useful to know whether this execution leads to safe_mode, since in
    /// theory the result could be different from checkpoint executor.
    pub checkpoint_builder_advance_epoch_is_safe_mode: IntGauge,

    /// Buffer stake current in effect for this epoch
    pub effective_buffer_stake: IntGauge,

    /// Set to 1 while the random beacon DKG protocol is unavailable after its
    /// timeout.
    pub epoch_random_beacon_dkg_failed: IntGauge,

    /// Set to 1 if the random beacon DKG protocol completed after its timeout.
    /// Process-local: not restored after a mid-epoch restart.
    pub epoch_random_beacon_dkg_completed_after_timeout: IntGauge,

    /// The number of shares held by this node after the random beacon DKG
    /// protocol completed.
    pub epoch_random_beacon_dkg_num_shares: IntGauge,

    /// The amount of time taken from epoch start to completion of random beacon
    /// DKG protocol, for the most recent epoch.
    pub epoch_random_beacon_dkg_epoch_start_completion_time_ms: IntGauge,

    /// The amount of time taken to complete random beacon DKG protocol from the
    /// time it was started (which may be a bit after the epcoh began), for
    /// the most recent epoch.
    pub epoch_random_beacon_dkg_completion_time_ms: IntGauge,

    /// The amount of time taken to start first phase of the random beacon DKG
    /// protocol, at which point the node has submitted a DKG Message, for
    /// the most recent epoch.
    pub epoch_random_beacon_dkg_message_time_ms: IntGauge,

    /// The amount of time taken to complete first phase of the random beacon
    /// DKG protocol, at which point the node has submitted a DKG
    /// Confirmation, for the most recent epoch.
    pub epoch_random_beacon_dkg_confirmation_time_ms: IntGauge,

    /// The number of consensus output items in the quarantine.
    pub consensus_quarantine_queue_size: IntGauge,

    /// The highest commit index such that it and every commit below it is
    /// fully executed. Its lag behind consensus is `last_commit_index` minus
    /// this.
    pub handler_object_state_highest_fully_executed_commit: IntGauge,

    /// The number of handler-processed rows held in memory, not yet durable.
    pub handler_object_state_handler_processed_overlay_entries: IntGauge,

    /// The number of shared inputs, package inputs, dynamic fields and coin
    /// types of shared inputs post-consensus validation answered from an
    /// earlier read at the same commit, by kind.
    pub consensus_handler_validation_reader_reused_verdicts: IntCounterVec,

    /// The number of consensus commits that injected deny-rule update
    /// transactions.
    pub deny_rule_updates_injected: IntCounter,

    /// The number of injected deny-rule update transactions (one per chunk
    /// of the delta).
    pub deny_rule_update_transactions_injected: IntCounter,

    /// Set to 1, and never cleared, when the `TransactionDenyRules` object
    /// diverged from the mirrored state at an epoch boundary.
    pub deny_rule_mirror_divergence: IntGauge,

    /// The number of injected deny-rule update transactions whose execution
    /// failed — always an invariant violation.
    pub deny_rule_update_execution_failures: IntCounter,

    /// Milliseconds from the start of the last epoch change to each stage;
    /// negative for the EndOfPublish quorum before it.
    pub epoch_change_stage_ms: IntGaugeVec,

    /// Unix time in milliseconds at which the last epoch change started.
    pub epoch_change_start_timestamp_ms: IntGauge,

    /// The epoch entered by the change being recorded, and when it started.
    epoch_change: Mutex<Option<(EpochId, Instant)>>,

    /// The epoch whose EndOfPublish quorum this process committed, and when.
    end_of_publish_quorum: Mutex<Option<(EpochId, Instant)>>,
}

impl EpochMetrics {
    pub fn new(registry: &Registry) -> Arc<Self> {
        let this = Self {
            current_epoch: register_int_gauge_with_registry!(
                "current_epoch",
                "Current epoch ID",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            current_voting_right: register_int_gauge_with_registry!(
                "current_voting_right",
                "Current voting right of the validator",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            epoch_checkpoint_count: register_int_gauge_with_registry!(
                "epoch_checkpoint_count",
                "Number of checkpoints in the epoch",
                registry
            ).unwrap(),
            epoch_total_duration: register_int_gauge_with_registry!(
                "epoch_total_duration",
                "Total duration of the epoch",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            epoch_transaction_count: register_int_gauge_with_registry!(
                "epoch_transaction_count",
                "Number of transactions in the epoch",
                registry
            ).unwrap(),
            epoch_total_gas_reward: register_int_gauge_with_registry!(
                "epoch_total_gas_reward",
                "Total amount of gas rewards (i.e. computation gas cost) in the epoch",
                registry;
                MetricLevel::Warn,
            ).unwrap(),
            epoch_pending_certs_processed_time_since_epoch_close_ms: register_int_gauge_with_registry!(
                "epoch_pending_certs_processed_time_since_epoch_close_ms",
                "Time interval from when epoch was closed to when all pending certificates are processed",
                registry
            ).unwrap(),
            epoch_end_of_publish_quorum_time_since_epoch_close_ms: register_int_gauge_with_registry!(
                "epoch_end_of_publish_quorum_time_since_epoch_close_ms",
                "Time interval from when epoch was closed to when 2f+1 EndOfPublish messages are received",
                registry
            ).unwrap(),
            epoch_last_checkpoint_created_time_since_epoch_close_ms: register_int_gauge_with_registry!(
                "epoch_last_checkpoint_created_time_since_epoch_close_ms",
                "Time interval from when epoch was closed to when the last checkpoint of the epoch is created",
                registry
            ).unwrap(),
            epoch_reconfig_start_time_since_epoch_close_ms: register_int_gauge_with_registry!(
                "epoch_reconfig_start_time_since_epoch_close_ms",
                "Total time duration from when epoch was closed to when we begin to reconfigure the validator",
                registry
            ).unwrap(),
            epoch_validator_halt_duration_ms: register_int_gauge_with_registry!(
                "epoch_validator_halt_duration_ms",
                "Total time duration when the validator was halted (i.e. epoch closed)",
                registry
            ).unwrap(),
            epoch_first_checkpoint_created_time_since_epoch_begin_ms: register_int_gauge_with_registry!(
                "epoch_first_checkpoint_created_time_since_epoch_begin_ms",
                "Time interval from when the epoch opens at new epoch to the first checkpoint is created locally",
                registry
            ).unwrap(),
            is_safe_mode: register_int_gauge_with_registry!(
                "is_safe_mode",
                "Whether we are running in safe mode",
                registry;
                MetricLevel::Info,
            ).unwrap(),
            checkpoint_builder_advance_epoch_is_safe_mode: register_int_gauge_with_registry!(
                "checkpoint_builder_advance_epoch_is_safe_mode",
                "Whether the advance epoch execution leads to safe mode while building the last checkpoint",
                registry,
            ).unwrap(),
            effective_buffer_stake: register_int_gauge_with_registry!(
                "effective_buffer_stake",
                "Buffer stake current in effect for this epoch",
                registry,
            ).unwrap(),
            epoch_random_beacon_dkg_failed: register_int_gauge_with_registry!(
                "epoch_random_beacon_dkg_failed",
                "Set to 1 while the random beacon DKG protocol is unavailable after its timeout.",
                registry
            )
            .unwrap(),
            epoch_random_beacon_dkg_completed_after_timeout: register_int_gauge_with_registry!(
                "epoch_random_beacon_dkg_completed_after_timeout",
                "Set to 1 if the random beacon DKG protocol completed after its timeout.",
                registry
            )
            .unwrap(),
            epoch_random_beacon_dkg_num_shares: register_int_gauge_with_registry!(
                "epoch_random_beacon_dkg_num_shares",
                "The number of shares held by this node after the random beacon DKG protocol completed",
                registry
            )
            .unwrap(),
            epoch_random_beacon_dkg_epoch_start_completion_time_ms: register_int_gauge_with_registry!(
                "epoch_random_beacon_dkg_epoch_start_completion_time_ms",
                "The amount of time taken from epoch start to completion of random beacon DKG protocol, for the most recent epoch",
                registry
            )
            .unwrap(),
            epoch_random_beacon_dkg_completion_time_ms: register_int_gauge_with_registry!(
                "epoch_random_beacon_dkg_completion_time_ms",
                "The amount of time taken to complete random beacon DKG protocol from the time it was started (which may be a bit after the epoch began), for the most recent epoch",
                registry
            )
            .unwrap(),
            epoch_random_beacon_dkg_message_time_ms: register_int_gauge_with_registry!(
                "epoch_random_beacon_dkg_message_time_ms",
                "The amount of time taken to start first phase of the random beacon DKG protocol, at which point the node has submitted a DKG Message, for the most recent epoch",
                registry
            )
            .unwrap(),
            epoch_random_beacon_dkg_confirmation_time_ms: register_int_gauge_with_registry!(
                "epoch_random_beacon_dkg_confirmation_time_ms",
                "The amount of time taken to complete first phase of the random beacon DKG protocol, at which point the node has submitted a DKG Confirmation, for the most recent epoch",
                registry
            )
            .unwrap(),
            consensus_quarantine_queue_size: register_int_gauge_with_registry!(
                "consensus_quarantine_queue_size",
                "The number of consensus output items in the quarantine",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            handler_object_state_highest_fully_executed_commit: register_int_gauge_with_registry!(
                "handler_object_state_highest_fully_executed_commit",
                "The highest commit index such that it and every commit below it is fully executed",
                registry
            )
            .unwrap(),
            handler_object_state_handler_processed_overlay_entries: register_int_gauge_with_registry!(
                "handler_object_state_handler_processed_overlay_entries",
                "The number of handler-processed rows held in memory, not yet durable",
                registry
            )
            .unwrap(),
            consensus_handler_validation_reader_reused_verdicts: register_int_counter_vec_with_registry!(
                "consensus_handler_validation_reader_reused_verdicts",
                "The number of shared inputs, package inputs, dynamic fields and coin types of shared inputs post-consensus validation answered from an earlier read at the same commit, by kind",
                &["kind"],
                registry
            )
            .unwrap(),
            deny_rule_updates_injected: register_int_counter_with_registry!(
                "deny_rule_updates_injected",
                "The number of consensus commits that injected deny-rule update transactions",
                registry
            )
            .unwrap(),
            deny_rule_update_transactions_injected: register_int_counter_with_registry!(
                "deny_rule_update_transactions_injected",
                "The number of injected deny-rule update transactions",
                registry
            )
            .unwrap(),
            deny_rule_mirror_divergence: register_int_gauge_with_registry!(
                "deny_rule_mirror_divergence",
                "Set to 1 when the TransactionDenyRules object diverged from the mirrored state \
                 at an epoch boundary",
                registry
            )
            .unwrap(),
            deny_rule_update_execution_failures: register_int_counter_with_registry!(
                "deny_rule_update_execution_failures",
                "The number of injected deny-rule update transactions whose execution failed",
                registry
            )
            .unwrap(),
            epoch_change_stage_ms: register_int_gauge_vec_with_registry!(
                "epoch_change_stage_ms",
                "Milliseconds from the execution of the last checkpoint of the epoch to each stage of the epoch change, negative for the EndOfPublish quorum before it",
                &["stage"],
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            epoch_change_start_timestamp_ms: register_int_gauge_with_registry!(
                "epoch_change_start_timestamp_ms",
                "Unix time in milliseconds at which the last epoch change started",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            epoch_change: Mutex::new(None),
            end_of_publish_quorum: Mutex::new(None),
        };
        Arc::new(this)
    }

    /// Starts recording the stages of the change to `target_epoch`, measured
    /// from now, and clears the stages of the previous change. Call it once
    /// the last checkpoint of the previous epoch has been executed. The
    /// EndOfPublish quorum of the previous epoch, if this process committed
    /// it, is recorded with a negative value.
    pub fn begin_epoch_change(&self, target_epoch: EpochId) {
        let start_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let start = Instant::now();
        let mut epoch_change = self.epoch_change.lock();
        self.epoch_change_stage_ms.reset();
        self.epoch_change_start_timestamp_ms
            .set(start_unix_ms as i64);
        *epoch_change = Some((target_epoch, start));
        if let Some((_, at)) = self
            .end_of_publish_quorum
            .lock()
            .take()
            .filter(|(epoch, _)| epoch + 1 == target_epoch)
        {
            self.epoch_change_stage_ms
                .with_label_values(&["end_of_publish_quorum"])
                .set(-(start.saturating_duration_since(at).as_millis() as i64));
        }
    }

    /// Records that this process committed the sub-dag that reached the
    /// EndOfPublish quorum of `epoch` at `at`.
    pub(crate) fn record_end_of_publish_quorum(&self, epoch: EpochId, at: Instant) {
        *self.end_of_publish_quorum.lock() = Some((epoch, at));
    }

    /// Records that the change to `target_epoch` reached `stage` at `at`.
    /// Ignored unless that change was begun in this process, so a restart or
    /// a later call from an older epoch never overwrites a newer value.
    pub(crate) fn record_epoch_change_stage(
        &self,
        target_epoch: EpochId,
        stage: &'static str,
        at: Instant,
    ) {
        let epoch_change = self.epoch_change.lock();
        let Some((_, start)) = epoch_change
            .as_ref()
            .filter(|(epoch, _)| *epoch == target_epoch)
        else {
            return;
        };
        self.epoch_change_stage_ms
            .with_label_values(&[stage])
            .set(at.saturating_duration_since(*start).as_millis() as i64);
    }

    /// Records that the change to `target_epoch` reached `stage` now.
    pub fn record_epoch_change_stage_now(&self, target_epoch: EpochId, stage: &'static str) {
        self.record_epoch_change_stage(target_epoch, stage, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn epoch_change_stages_need_a_begun_change_of_the_same_epoch() {
        let metrics = EpochMetrics::new(&Registry::new());
        let stage = |name| {
            metrics
                .epoch_change_stage_ms
                .with_label_values(&[name])
                .get()
        };
        metrics.record_epoch_change_stage_now(5, "no_change");
        metrics.begin_epoch_change(4);
        metrics.record_epoch_change_stage(
            4,
            "previous_change",
            Instant::now() + Duration::from_millis(1),
        );
        assert!(stage("previous_change") >= 1);

        metrics.record_end_of_publish_quorum(4, Instant::now() - Duration::from_millis(20));
        metrics.begin_epoch_change(5);
        metrics.record_epoch_change_stage_now(4, "other_epoch");
        metrics.record_epoch_change_stage(5, "stage", Instant::now() + Duration::from_millis(30));

        assert!(stage("stage") >= 30);
        assert!(stage("end_of_publish_quorum") <= -20);
        assert!(metrics.epoch_change_start_timestamp_ms.get() > 0);
        // Beginning a change clears the stages of the previous one.
        for ignored in ["no_change", "previous_change", "other_epoch"] {
            assert_eq!(stage(ignored), 0);
        }
    }
}
