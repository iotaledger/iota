// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use prometheus_filtered::{
    Histogram, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, MetricLevel, Registry,
    register_histogram_with_registry, register_int_counter_vec_with_registry,
    register_int_counter_with_registry, register_int_gauge_vec_with_registry,
    register_int_gauge_with_registry,
};

pub struct CheckpointExecutorMetrics {
    pub checkpoint_exec_sync_tps: IntGauge,
    pub last_executed_checkpoint: IntGauge,
    pub last_executed_checkpoint_timestamp_ms: IntGauge,
    pub checkpoint_exec_errors: IntCounter,
    pub checkpoint_exec_attestation_verdict_mismatches: IntCounter,
    /// The attestation totals that the last executed checkpoint certifies, by
    /// attestor's hostname: the sum of the squared units of the attestor's
    /// `Refuted` verdicts since the epoch started. An attestor without such
    /// a verdict in the epoch has no value.
    pub attestation_certified_totals: IntGaugeVec,
    pub checkpoint_exec_epoch: IntGauge,
    pub checkpoint_exec_inflight: IntGauge,
    pub checkpoint_exec_latency: Histogram,
    pub checkpoint_prepare_latency: Histogram,
    pub checkpoint_transaction_count: Histogram,
    pub checkpoint_contents_age: Histogram,
    pub last_executed_checkpoint_age: Histogram,
    pub checkpoint_executor_validator_path: IntGauge,

    pub stage_wait_duration_ns: IntCounterVec,
    pub stage_active_duration_ns: IntCounterVec,
}

impl CheckpointExecutorMetrics {
    pub fn new(registry: &Registry) -> Arc<Self> {
        let this = Self {
            checkpoint_exec_sync_tps: register_int_gauge_with_registry!(
                "checkpoint_exec_sync_tps",
                "Checkpoint sync estimated transactions per second",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            last_executed_checkpoint: register_int_gauge_with_registry!(
                "last_executed_checkpoint",
                "Last executed checkpoint",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            last_executed_checkpoint_timestamp_ms: register_int_gauge_with_registry!(
                "last_executed_checkpoint_timestamp_ms",
                "Last executed checkpoint timestamp ms",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            checkpoint_exec_errors: register_int_counter_with_registry!(
                "checkpoint_exec_errors",
                "Checkpoint execution errors count",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            checkpoint_exec_attestation_verdict_mismatches: register_int_counter_with_registry!(
                "checkpoint_exec_attestation_verdict_mismatches",
                "Executed transactions whose locally recorded attestation verdict differs from the certified one",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            attestation_certified_totals: register_int_gauge_vec_with_registry!(
                "attestation_certified_totals",
                "Sum of the squared units of an attestor's refuted verdicts since the epoch started, as the last executed checkpoint certifies it, by attestor's hostname",
                &["authority"],
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            checkpoint_exec_epoch: register_int_gauge_with_registry!(
                "checkpoint_exec_epoch",
                "Current epoch number in the checkpoint executor",
                registry
            )
            .unwrap(),
            checkpoint_exec_inflight: register_int_gauge_with_registry!(
                "checkpoint_exec_inflight",
                "Current number of inflight checkpoints being executed",
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            checkpoint_exec_latency: register_histogram_with_registry!(
                "checkpoint_exec_latency",
                "Latency of executing a checkpoint from enqueue to all effects available",
                iota_metrics::SUBSECOND_LATENCY_SEC_BUCKETS.to_vec(),
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            checkpoint_prepare_latency: register_histogram_with_registry!(
                "checkpoint_prepare_latency",
                "Latency of preparing a checkpoint to enqueue for execution",
                iota_metrics::SUBSECOND_LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            checkpoint_transaction_count: register_histogram_with_registry!(
                "checkpoint_transaction_count",
                "Number of transactions in the checkpoint",
                iota_metrics::COUNT_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            checkpoint_contents_age: register_histogram_with_registry!(
                "checkpoint_contents_age",
                "Age of checkpoints when they arrive for execution",
                iota_metrics::LATENCY_SEC_BUCKETS.to_vec(),
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            last_executed_checkpoint_age: register_histogram_with_registry!(
                "last_executed_checkpoint_age",
                "Age of the last executed checkpoint",
                iota_metrics::LATENCY_SEC_BUCKETS.to_vec(),
                registry;
                MetricLevel::Warn,
            )
            .unwrap(),
            checkpoint_executor_validator_path: register_int_gauge_with_registry!(
                "checkpoint_executor_validator_path",
                "Number of checkpoints executed using the validator path",
                registry
            )
            .unwrap(),
            stage_wait_duration_ns: register_int_counter_vec_with_registry!(
                "checkpoint_executor_pipeline_stage_wait_duration_ns",
                "Pipeline stage wait duration in nanoseconds",
                &["stage"],
                registry,
            )
            .unwrap(),
            stage_active_duration_ns: register_int_counter_vec_with_registry!(
                "checkpoint_executor_pipeline_stage_active_duration_ns",
                "Pipeline stage active duration in nanoseconds",
                &["stage"],
                registry,
            )
            .unwrap(),
        };
        Arc::new(this)
    }

    pub fn new_for_tests() -> Arc<Self> {
        Self::new(&Registry::new())
    }
}
