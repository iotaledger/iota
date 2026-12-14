// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

mod effects_certifier;
mod error;
mod metrics;
mod request_retrier;
mod transaction_submitter;

use std::{
    collections::BTreeSet,
    net::SocketAddr,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use effects_certifier::*;
/// Exports
pub use error::{AggregatedEffectsDigests, AggregatedRequestErrors, TransactionDriverError};
use iota_common::{backoff::ExponentialBackoff, debug_fatal};
use iota_metrics::{monitored_future, spawn_logged_monitored_task};
use iota_sdk_types::{TransactionDigest, TransactionEvents};
use iota_types::{
    base_types::AuthorityName, committee::EpochId, messages_grpc::TxStatusUpdate,
    transaction::TransactionEnvelope,
};
pub use metrics::*;
use parking_lot::Mutex;
use rand::RngExt;
use tokio::{
    task::JoinSet,
    time::{interval, sleep},
};
use tracing::instrument;
use transaction_submitter::*;

// `ValidatorClientMetrics` is used in public `TransactionDriver::new`
pub use crate::validator_client_monitor::ValidatorClientMetrics;
use crate::{
    authority_aggregator::AuthorityAggregator,
    authority_client::AuthorityAPI,
    validator_client_monitor::{OperationFeedback, OperationType, ValidatorClientMonitor},
};

pub mod reconfig_observer;
pub use reconfig_observer::ReconfigObserver;

/// Trait for components that can update their AuthorityAggregator during
/// reconfiguration. Used by ReconfigObserver to notify components of epoch
/// changes.
pub trait AuthorityAggregatorUpdatable<A>: Send + Sync + 'static {
    fn epoch(&self) -> EpochId;
    fn authority_aggregator(&self) -> Arc<AuthorityAggregator<A>>;
    fn update_authority_aggregator(&self, new_authorities: Arc<AuthorityAggregator<A>>);
}

use iota_config::validator_client_monitor_config::ValidatorClientMonitorConfig;

/// Options for submitting a transaction.
#[derive(Clone, Default, Debug)]
pub struct SubmitTransactionOptions {
    /// When forwarding transactions on behalf of a client, this is the client's
    /// address specified for ddos protection.
    pub forwarded_client_addr: Option<SocketAddr>,

    /// When submitting a transaction, only the validators in the allowed
    /// validator list can be used to submit the transaction to.
    /// When the allowed validator list is empty, any validator can be used.
    pub allowed_validators: Vec<String>,

    /// When submitting a transaction, the validators in the blocked validator
    /// list cannot be used to submit the transaction to. When the blocked
    /// validator list is empty, no restrictions are applied.
    pub blocked_validators: Vec<String>,

    /// Attestors whose attested transactions are dropped for the rest of the
    /// epoch; never chosen as submission targets.
    pub cut_off_attestors: BTreeSet<AuthorityName>,
}

#[derive(Clone, Debug)]
pub struct QuorumTransactionResponse {
    pub effects: iota_types::transaction_driver_types::FinalizedEffects,

    pub events: Option<TransactionEvents>,
    // Input objects will only be populated in the happy path
    pub input_objects: Option<Vec<iota_types::object::Object>>,
    // Output objects will only be populated in the happy path
    pub output_objects: Option<Vec<iota_types::object::Object>>,
    pub auxiliary_data: Option<Vec<u8>>,
}

pub struct TransactionDriver<A> {
    authority_aggregator: Arc<ArcSwap<AuthorityAggregator<A>>>,
    state: Mutex<State>,
    metrics: Arc<TransactionDriverMetrics>,
    submitter: TransactionSubmitter,
    certifier: EffectsCertifier,
    client_monitor: Arc<ValidatorClientMonitor>,
    /// Whether the P-COOL flow is enabled in the current epoch; latency-ping
    /// and health-check rounds are skipped while false.
    pcool_flow_enabled: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl<A> TransactionDriver<A>
where
    A: AuthorityAPI + Send + Sync + 'static,
{
    pub fn new(
        authority_aggregator: Arc<AuthorityAggregator<A>>,
        reconfig_observer: Arc<dyn ReconfigObserver<A> + Sync + Send>,
        metrics: Arc<TransactionDriverMetrics>,
        validator_client_monitor_config: Option<ValidatorClientMonitorConfig>,
        client_metrics: Arc<ValidatorClientMetrics>,
        pcool_flow_enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Arc<Self> {
        let shared_swap = Arc::new(ArcSwap::new(authority_aggregator));

        let monitor_config = validator_client_monitor_config.unwrap_or_default();
        let client_monitor = Arc::new(ValidatorClientMonitor::new(monitor_config, client_metrics));
        client_monitor.spawn_health_checks(&shared_swap, pcool_flow_enabled.clone());

        let driver = Arc::new(Self {
            authority_aggregator: shared_swap,
            state: Mutex::new(State::new()),
            metrics: metrics.clone(),
            submitter: TransactionSubmitter::new(metrics.clone()),
            certifier: EffectsCertifier::new(metrics),
            client_monitor,
            pcool_flow_enabled,
        });

        let driver_weak = Arc::downgrade(&driver);
        spawn_logged_monitored_task!(Self::run_latency_checks(driver_weak));

        driver.enable_reconfig(reconfig_observer);
        driver
    }

    /// Returns the authority aggregator wrapper which upgrades on epoch
    /// changes.
    pub fn authority_aggregator(&self) -> &Arc<ArcSwap<AuthorityAggregator<A>>> {
        &self.authority_aggregator
    }

    /// Drives transaction to finalization.
    ///
    /// Internally, retries the attempt to finalize a transaction until:
    /// - The transaction is finalized.
    /// - The transaction observes a non-retriable error.
    /// - Timeout is reached.
    #[instrument(level = "error", skip_all, fields(tx_digest = ?transaction.as_ref().map(|t| *t.digest())))]
    pub async fn drive_transaction(
        &self,
        transaction: Option<TransactionEnvelope>,
        options: SubmitTransactionOptions,
        timeout_duration: Option<Duration>,
        skip_certification: bool,
    ) -> Result<QuorumTransactionResponse, TransactionDriverError> {
        const MAX_DRIVE_TRANSACTION_RETRY_DELAY: Duration = Duration::from_secs(10);

        // The amplification factor controls how many validators to submit to
        // simultaneously. For the initial IOTA port, always use 1. TODO:
        // Implement proper amplification factor based on gas_price /
        // reference_gas_price.
        let amplification_factor: u64 = 1;

        let timer = Instant::now();

        self.metrics.total_transactions_submitted.inc();

        let mut backoff = ExponentialBackoff::new(
            Duration::from_millis(100),
            MAX_DRIVE_TRANSACTION_RETRY_DELAY,
        );
        let mut attempts = 0;
        let mut latest_retriable_error = None;

        let retry_loop = async {
            loop {
                let overload = match self
                    .drive_transaction_once(
                        amplification_factor,
                        transaction.clone(),
                        &options,
                        skip_certification,
                    )
                    .await
                {
                    Ok(resp) => {
                        let settlement_finality_latency = timer.elapsed().as_secs_f64();
                        self.metrics
                            .settlement_finality_latency
                            .observe(settlement_finality_latency);
                        // Record the number of retries for successful transaction
                        self.metrics
                            .transaction_retries
                            .with_label_values(&["success"])
                            .observe(attempts as f64);
                        return Ok(resp);
                    }
                    Err(e) => {
                        let error_category: &str = e.categorize().into();
                        self.metrics
                            .drive_transaction_errors
                            .with_label_values(&[error_category])
                            .inc();
                        if !e.is_submission_retriable() {
                            // Record the number of retries for failed transaction
                            self.metrics
                                .transaction_retries
                                .with_label_values(&["failure"])
                                .observe(attempts as f64);
                            if transaction.is_some() {
                                tracing::info!(
                                    "User transaction failed to finalize (attempt {}), with non-retriable error: {}",
                                    attempts,
                                    e
                                );
                            }
                            return Err(e);
                        }
                        if transaction.is_some() {
                            tracing::info!(
                                "User transaction failed to finalize (attempt {}): {}. Retrying ...",
                                attempts,
                                e
                            );
                        }
                        let overload = e.is_overload_dominated();
                        // A timeout returns this error, so an earlier error
                        // that names a cause is not replaced by an attempt
                        // with some overload refusals, which name none. An
                        // overload-dominated attempt still replaces it, so the
                        // client gets the validators' retry hint.
                        if !e.has_overloaded_validators()
                            || overload
                            || latest_retriable_error
                                .as_ref()
                                .is_none_or(TransactionDriverError::has_overloaded_validators)
                        {
                            latest_retriable_error = Some(e);
                        }
                        overload
                    }
                };

                let delay = if overload {
                    // Increase delay during overload.
                    const OVERLOAD_ADDITIONAL_DELAY: Duration = Duration::from_secs(10);
                    backoff.next().unwrap() + OVERLOAD_ADDITIONAL_DELAY
                } else {
                    backoff.next().unwrap()
                };
                sleep(delay).await;

                attempts += 1;
            }
        };

        match timeout_duration {
            Some(duration) => {
                tokio::time::timeout(duration, retry_loop)
                    .await
                    .unwrap_or_else(|_| {
                        // Timeout occurred, return with latest retriable error if available
                        let e = TransactionDriverError::TimeoutWithLastRetriableError {
                            last_error: latest_retriable_error.map(Box::new),
                            attempts,
                            timeout: duration,
                        };
                        if transaction.is_some() {
                            tracing::info!(
                                "User transaction timed out after {} attempts. Last error: {}",
                                attempts,
                                e
                            );
                        }
                        Err(e)
                    })
            }
            None => retry_loop.await,
        }
    }

    /// Run only the effects-certification step for a transaction that is
    /// already submitted to consensus (e.g. by a concurrent submission of the
    /// same digest): collect the 2f+1 effects-acknowledgment quorum and
    /// return the certified finalized effects, without submitting the
    /// transaction again. Unlike `drive_transaction` there is no
    /// resubmission retry loop, but the certifier retries the full-effects
    /// fetch across validators, so in the worst case the call is bounded
    /// only by committee size times the per-request timeout — callers
    /// needing a tighter bound must wrap the call in their own timeout.
    ///
    /// # Panics
    ///
    /// Panics if the current committee is empty.
    #[instrument(level = "error", skip_all, err(level = "debug"), fields(tx_digest = ?tx_digest))]
    pub async fn certify_transaction(
        &self,
        tx_digest: TransactionDigest,
        options: SubmitTransactionOptions,
    ) -> Result<QuorumTransactionResponse, TransactionDriverError> {
        let auth_agg = self.authority_aggregator.load();

        // `get_certified_finalized_effects` reads the initial target only
        // when full effects are pre-supplied; on this path it selects the
        // fetch targets internally, so any committee member serves as the
        // placeholder.
        let target = *auth_agg
            .committee
            .names()
            .next()
            .expect("committee has at least one member");

        self.certifier
            .get_certified_finalized_effects(
                &auth_agg,
                &self.client_monitor,
                Some(tx_digest),
                target,
                TxStatusUpdate::Submitted,
                &options,
            )
            .await
    }

    #[instrument(level = "error", skip_all, err(level = "debug"))]
    async fn drive_transaction_once(
        &self,
        amplification_factor: u64,
        transaction: Option<TransactionEnvelope>,
        options: &SubmitTransactionOptions,
        skip_certification: bool,
    ) -> Result<QuorumTransactionResponse, TransactionDriverError> {
        let auth_agg = self.authority_aggregator.load();
        let auth_agg = auth_agg.as_ref();
        let client_monitor = self.client_monitor.as_ref();
        let amplification_factor =
            amplification_factor.min(auth_agg.committee.num_members() as u64);
        let start_time = Instant::now();
        let tx_digest = transaction.as_ref().map(|t| *t.digest());

        let (name, submit_txn_result) = self
            .submitter
            .submit_transaction(
                auth_agg,
                client_monitor,
                amplification_factor,
                transaction,
                options,
            )
            .await?;
        // `submit_transaction` is contracted to convert `Rejected`, `Expired`
        // and `TimedOut` into `Err` before returning; reaching them here
        // means that contract was broken upstream. Surface loudly in
        // debug/test, hide the implementation detail from the client.
        match &submit_txn_result {
            TxStatusUpdate::Rejected { .. }
            | TxStatusUpdate::Expired { .. }
            | TxStatusUpdate::TimedOut => {
                debug_fatal!(
                    "submit_transaction returned non-actionable status: {submit_txn_result:?}"
                );
                return Err(TransactionDriverError::ClientInternal {
                    error: "internal driver error".to_string(),
                });
            }
            _ => {}
        }

        // When the caller plans to wait for local checkpoint execution, the 2f+1
        // effects certification broadcast is redundant — finality comes from the
        // certified checkpoint. In that case fetch effects from the submitting
        // validator only. Otherwise run the full certification flow.
        let result = if skip_certification {
            self.certifier
                .get_effects_without_certification(
                    auth_agg,
                    &self.client_monitor,
                    tx_digest,
                    name,
                    submit_txn_result,
                    options,
                )
                .await
        } else {
            self.certifier
                .get_certified_finalized_effects(
                    auth_agg,
                    client_monitor,
                    tx_digest,
                    name,
                    submit_txn_result,
                    options,
                )
                .await
        };

        // This operation feedback may be imprecise since submit_transaction
        // queries multiple validators and may return the name of a malicious validator.
        // Also, consensus operation results depend on the quorum of validators.
        // Randomized validator selection by ValidatorClientMonitor should minimize
        // negative effects.
        let feedback_builder = OperationFeedback::builder(
            name,
            auth_agg.get_display_name(&name),
            OperationType::Consensus,
        );
        if result.is_ok() {
            let latency = start_time.elapsed();
            client_monitor.record_interaction_result(feedback_builder.ok_now(latency));
        } else {
            client_monitor.record_interaction_result(feedback_builder.err_now());
        }
        result
    }

    // Runs a background task that pings every validator for latency checks.
    async fn run_latency_checks(driver: Weak<Self>) {
        const INTERVAL_BETWEEN_RUNS: Duration = Duration::from_secs(15);
        const MAX_JITTER: Duration = Duration::from_secs(10);
        const PING_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

        let mut interval = interval(INTERVAL_BETWEEN_RUNS);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            interval.tick().await;

            // Weak, so this detached task cannot keep the driver alive.
            let Some(driver) = driver.upgrade() else {
                break;
            };

            // Validators reject pings while the P-COOL flow is disabled.
            if !(driver.pcool_flow_enabled)() {
                continue;
            }

            let mut tasks = JoinSet::new();

            Self::ping(driver, &mut tasks, MAX_JITTER, PING_REQUEST_TIMEOUT);

            while let Some(result) = tasks.join_next().await {
                if let Err(e) = result {
                    tracing::debug!("Error while pinging a validator: {}", e);
                }
            }
        }
    }

    /// Pings every validator with a submit request that carries no
    /// transaction, so the client monitor gets a submit latency sample from
    /// each validator even while no client submits transactions. The sample
    /// is the submit RPC's round trip; see [`TransactionSubmitter::ping`].
    fn ping(
        self: Arc<Self>,
        tasks: &mut JoinSet<()>,
        max_jitter: Duration,
        ping_timeout: Duration,
    ) {
        let auth_agg = self.authority_aggregator.load().clone();

        self.metrics.latency_check_runs.inc();

        for (name, client) in auth_agg.authority_clients.iter() {
            let name = *name;
            let client = client.clone();
            let display_name = auth_agg.get_display_name(&name);
            let delay_ms = rand::rng().random_range(0..max_jitter.as_millis()) as u64;
            let driver = self.clone();

            tasks.spawn(async move {
                // Spread the pings out so they do not all run at the same time.
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                match driver
                    .submitter
                    .ping(
                        client,
                        &driver.client_monitor,
                        name,
                        display_name.clone(),
                        ping_timeout,
                    )
                    .await
                {
                    Ok(latency) => {
                        tracing::debug!(
                            "Ping to validator {} answered in {} seconds",
                            display_name,
                            latency.as_secs_f64()
                        );
                    }
                    Err(err) => {
                        tracing::debug!("Ping to validator {} failed: {}", display_name, err);
                    }
                }
            });
        }
    }

    fn enable_reconfig(
        self: &Arc<Self>,
        reconfig_observer: Arc<dyn ReconfigObserver<A> + Sync + Send>,
    ) {
        let driver = self.clone();
        self.state.lock().tasks.spawn(monitored_future!(async move {
            let mut reconfig_observer = reconfig_observer.clone_boxed();
            reconfig_observer.run(driver).await;
        }));
    }
}

impl<A> AuthorityAggregatorUpdatable<A> for TransactionDriver<A>
where
    A: AuthorityAPI + Send + Sync + 'static,
{
    fn epoch(&self) -> EpochId {
        self.authority_aggregator.load().committee.epoch
    }

    fn authority_aggregator(&self) -> Arc<AuthorityAggregator<A>> {
        self.authority_aggregator.load_full()
    }

    fn update_authority_aggregator(&self, new_authorities: Arc<AuthorityAggregator<A>>) {
        tracing::info!(
            "Transaction Driver updating AuthorityAggregator with committee {}",
            new_authorities.committee
        );

        self.authority_aggregator.store(new_authorities);
    }
}

// Inner state of TransactionDriver.
struct State {
    tasks: JoinSet<()>,
}

impl State {
    fn new() -> Self {
        Self {
            tasks: JoinSet::new(),
        }
    }
}
