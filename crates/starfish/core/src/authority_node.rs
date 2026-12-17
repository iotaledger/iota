// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

use iota_protocol_config::ProtocolConfig;
use itertools::Itertools;
use parking_lot::RwLock;
use prometheus_filtered::Registry;
use starfish_config::{AuthorityIndex, Committee, NetworkKeyPair, Parameters, ProtocolKeyPair};
use tracing::{info, warn};

use crate::{
    CommitConsumer,
    authority_service::AuthorityService,
    block_manager::BlockManager,
    block_verifier::SignedBlockVerifier,
    commit_observer::CommitObserver,
    commit_syncer::{CommitSyncerHandle, fast::FastCommitSyncer, regular::RegularCommitSyncer},
    commit_vote_monitor::CommitVoteMonitor,
    context::{Clock, Context},
    cordial_knowledge::{CordialKnowledge, CordialKnowledgeHandle},
    core::{Core, CoreSignals},
    core_thread::{ChannelCoreThreadDispatcher, CoreThreadHandle},
    dag_state::DagState,
    header_synchronizer::{HeaderSynchronizer, HeaderSynchronizerHandle},
    leader_schedule::LeaderSchedule,
    leader_timeout::{LeaderTimeoutTask, LeaderTimeoutTaskHandle},
    metrics::initialise_metrics,
    misbehavior_store::MisbehaviorStore,
    network::tonic_network::{TonicClient, TonicManager},
    shard_reconstructor::{ShardReconstructor, ShardReconstructorHandle},
    storage::rocksdb_store::RocksDBStore,
    subscriber::Subscriber,
    transaction::{TransactionClient, TransactionConsumer, TransactionVerifier},
    transactions_synchronizer::{TransactionsSynchronizer, TransactionsSynchronizerHandle},
};

/// When each step of [`ConsensusAuthority::stop`] finished, in order.
#[derive(Clone, Copy, Debug)]
pub struct StopTimings {
    /// The tasks that call into the core thread have stopped.
    pub tasks_stopped: Instant,
    /// The core thread has stopped.
    pub core_stopped: Instant,
    /// The last writes have been flushed to the store.
    pub dag_flushed: Instant,
    /// The network client and server have stopped.
    pub network_stopped: Instant,
}

pub struct ConsensusAuthority {
    context: Arc<Context>,
    transaction_client: Arc<TransactionClient>,
    header_synchronizer: Arc<HeaderSynchronizerHandle>,
    transactions_synchronizer: Arc<TransactionsSynchronizerHandle>,
    shard_reconstructor: Arc<ShardReconstructorHandle>,
    cordial_knowledge: Arc<CordialKnowledgeHandle>,
    regular_commit_syncer_handle: CommitSyncerHandle,
    fast_commit_syncer_handle: Option<CommitSyncerHandle>,
    leader_timeout_handle: LeaderTimeoutTaskHandle,
    core_thread_handle: CoreThreadHandle,
    subscriber: Subscriber<TonicClient, AuthorityService<ChannelCoreThreadDispatcher>>,
    network_manager: TonicManager<AuthorityService<ChannelCoreThreadDispatcher>>,
    #[cfg(msim)]
    store: Arc<RocksDBStore>,
    dag_state: Arc<RwLock<DagState>>,
    #[cfg(test)]
    sync_last_known_own_block: bool,
    #[cfg(feature = "dag-visualizer")]
    dag_visualizer_handle: Option<(
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Sender<()>,
    )>,
}

impl ConsensusAuthority {
    /// This function initializes and starts the consensus authority node
    /// It ensures that the authority node is fully initialized and
    /// ready to participate in the consensus process.
    pub async fn start(
        epoch_start_timestamp_ms: u64,
        own_index: AuthorityIndex,
        committee: Committee,
        parameters: Parameters,
        protocol_config: ProtocolConfig,
        // To avoid accidentally leaking the private key, the protocol key pair should only be
        // kept in Core.
        protocol_keypair: ProtocolKeyPair,
        network_keypair: NetworkKeyPair,
        clock: Arc<Clock>,
        transaction_verifier: Arc<dyn TransactionVerifier>,
        commit_consumer: CommitConsumer,
        registry: Registry,
        boot_counter: u64,
    ) -> Self {
        assert!(
            committee.is_valid_index(own_index),
            "Invalid own index {own_index}"
        );
        parameters
            .validate()
            .unwrap_or_else(|e| panic!("Invalid consensus parameters: {e}"));
        let own_hostname = &committee.authority(own_index).hostname;
        info!(
            "Starting consensus authority {} {}, {:?}, boot counter {}, last processed commit index {}",
            own_index,
            own_hostname,
            protocol_config.version,
            boot_counter,
            commit_consumer.last_processed_commit_index
        );
        info!(
            "Consensus authorities: {}",
            committee
                .authorities()
                .map(|(i, a)| format!("{}: {}", i, a.hostname))
                .join(", ")
        );
        info!("Consensus parameters: {:?}", parameters);
        info!("Consensus committee: {:?}", committee);
        let context = Arc::new(Context::new(
            epoch_start_timestamp_ms,
            own_index,
            committee,
            parameters,
            protocol_config,
            initialise_metrics(registry),
            clock,
        ));

        let (tx_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let tx_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());

        let (core_signals, signals_receivers) = CoreSignals::new(context.clone());

        let mut network_manager =
            TonicManager::<AuthorityService<ChannelCoreThreadDispatcher>>::new(
                context.clone(),
                network_keypair,
            );
        let network_client = network_manager.client();

        let store_path = context.parameters.db_path.as_path().to_str().unwrap();
        let store = Arc::new(RocksDBStore::new(store_path));
        let misbehavior_store = Arc::new(MisbehaviorStore::new(&context));
        let dag_state = Arc::new(RwLock::new(DagState::new_with_misbehavior_store(
            context.clone(),
            store.clone(),
            misbehavior_store.clone(),
        )));

        let cordial_knowledge = CordialKnowledge::start(context.clone(), dag_state.clone());

        let highest_known_commit_at_startup = dag_state.read().last_commit_index();

        // Sync last known own block is enabled when:
        // 1. This is the first boot of the authority node (e.g. disable if the validator was active
        //    in the previous epoch) and
        // 2. The timeout for syncing last known own block is not set to zero.
        let sync_last_known_own_block = boot_counter == 0
            && !context
                .parameters
                .sync_last_known_own_block_timeout
                .is_zero();
        info!("Sync last known own block: {sync_last_known_own_block}");

        let block_verifier = Arc::new(SignedBlockVerifier::new(
            context.clone(),
            transaction_verifier,
        ));

        let block_manager = BlockManager::new(context.clone(), dag_state.clone());

        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));

        let commit_consumer_monitor = commit_consumer.monitor();
        commit_consumer_monitor
            .set_highest_observed_commit_at_startup(highest_known_commit_at_startup);
        let commit_observer = CommitObserver::new(
            context.clone(),
            commit_consumer,
            dag_state.clone(),
            store.clone(),
            leader_schedule.clone(),
        )
        .await;

        let fast_sync_ongoing = dag_state.read().fast_sync_ongoing();

        // A node that was mid-fast-sync (fast_sync_ongoing persisted) cannot recover
        // without the fast commit syncer: DagState recovery is skipped expecting the
        // syncer to reinitialize, the core thread stays in fast-sync mode awaiting
        // subdags that never arrive, and eviction keeps using the fast-sync strategy
        // because nothing clears the flag. Refuse to start rather than hang in this
        // unrecoverable partial state.
        assert!(
            !fast_sync_ongoing || context.parameters.enable_fast_commit_syncer,
            "Consensus DB has fast_sync_ongoing set but enable_fast_commit_syncer is disabled: \
             no fast commit syncer will run to finish recovery. Re-enable \
             enable_fast_commit_syncer, or delete this epoch's consensus DB, before restarting."
        );

        let commit_vote_monitor = Arc::new(CommitVoteMonitor::new(context.clone()));

        let core = Core::new(
            context.clone(),
            leader_schedule,
            tx_consumer,
            block_manager,
            // For streaming RPC, Core will be notified when consumer is available.
            // For non-streaming RPC, there is no way to know so default to true.
            // When there is only one (this) authority, assume subscriber exists.
            context.committee.size() == 1,
            commit_observer,
            core_signals,
            protocol_keypair,
            dag_state.clone(),
            sync_last_known_own_block,
            commit_vote_monitor.clone(),
        );

        let (core_dispatcher, core_thread_handle) =
            ChannelCoreThreadDispatcher::start(context.clone(), core, fast_sync_ongoing);
        let core_dispatcher = Arc::new(core_dispatcher);

        let transactions_synchronizer = TransactionsSynchronizer::start(
            network_client.clone(),
            context.clone(),
            core_dispatcher.clone(),
            dag_state.clone(),
            block_verifier.clone(),
        );

        let leader_timeout_handle = LeaderTimeoutTask::start(
            core_dispatcher.clone(),
            transactions_synchronizer.clone(),
            &signals_receivers,
            context.clone(),
        );

        let shard_reconstructor = ShardReconstructor::start(
            context.clone(),
            dag_state.clone(),
            core_dispatcher.clone(),
            block_verifier.clone(),
        );

        // `fast_sync_active` is a shared flag used by the fast syncer to
        // signal when it has any work in flight. The regular commit syncer
        // and the header synchronizer both read it to pause their
        // dispatch loops while fast sync is active, avoiding overlapping
        // ancestor fetches. Only created when fast sync will actually run;
        // `None` keeps the gate a no-op when an operator disables fast sync
        // via the local `enable_fast_commit_syncer` config.
        //
        // Seeded from the durable `DagState::fast_sync_ongoing` flag so a
        // restart mid-fast-sync starts in the paused state, without
        // waiting for fast sync's first schedule-loop tick to set it.
        // Afterwards fast sync owns the atomic; the durable flag is not
        // reactive enough for runtime gating.
        let fast_sync_active: Option<Arc<AtomicBool>> = context
            .parameters
            .enable_fast_commit_syncer
            .then(|| Arc::new(AtomicBool::new(fast_sync_ongoing)));
        let (block_stream_reset_sender, _) = tokio::sync::watch::channel(());

        let header_synchronizer = HeaderSynchronizer::start(
            network_client.clone(),
            context.clone(),
            core_dispatcher.clone(),
            commit_vote_monitor.clone(),
            transactions_synchronizer.clone(),
            block_verifier.clone(),
            dag_state.clone(),
            sync_last_known_own_block,
            fast_sync_active.clone(),
            misbehavior_store.clone(),
        );

        // Both commit syncers run, but only one actively fetches based on the gap.
        // CommitSyncer handles small gaps, FastCommitSyncer handles large gaps.

        let regular_commit_syncer_handle = RegularCommitSyncer::new(
            context.clone(),
            core_dispatcher.clone(),
            commit_vote_monitor.clone(),
            commit_consumer_monitor.clone(),
            network_client.clone(),
            block_verifier.clone(),
            dag_state.clone(),
            header_synchronizer.clone(),
            misbehavior_store.clone(),
            fast_sync_active.clone(),
        )
        .start();

        // FastCommitSyncer runs when the local `enable_fast_commit_syncer`
        // config flag is enabled, letting operators disable the syncer.
        let fast_commit_syncer_handle = fast_sync_active.as_ref().map(|flag| {
            FastCommitSyncer::new(
                context.clone(),
                core_dispatcher.clone(),
                commit_vote_monitor.clone(),
                commit_consumer_monitor.clone(),
                network_client.clone(),
                block_verifier.clone(),
                dag_state.clone(),
                header_synchronizer.clone(),
                misbehavior_store.clone(),
                flag.clone(),
                block_stream_reset_sender.clone(),
            )
            .start()
        });

        let network_service = Arc::new(AuthorityService::new(
            context.clone(),
            block_verifier,
            commit_vote_monitor,
            header_synchronizer.clone(),
            transactions_synchronizer.clone(),
            core_dispatcher,
            signals_receivers.block_broadcast_receiver(),
            dag_state.clone(),
            store.clone(),
            misbehavior_store.clone(),
            shard_reconstructor.transaction_message_sender(),
            cordial_knowledge.clone(),
        ));

        let subscriber = Subscriber::new(
            context.clone(),
            network_client,
            network_service.clone(),
            dag_state.clone(),
            block_stream_reset_sender,
        );
        for (peer, _) in context.committee.authorities() {
            if peer != context.own_index {
                subscriber.subscribe(peer);
            }
        }

        network_manager
            .install_service(network_service, misbehavior_store)
            .await;

        // Optionally start the DAG visualizer server.
        #[cfg(feature = "dag-visualizer")]
        let dag_visualizer_handle = if let Some(port) = context.parameters.dag_visualizer_port {
            let (event_tx, _) = tokio::sync::broadcast::channel::<
                crate::dag_visualizer::grpc_streamer::DagVisualizerEvent,
            >(
                crate::dag_visualizer::grpc_streamer::DAG_VISUALIZER_BROADCAST_CAPACITY,
            );
            dag_state
                .write()
                .set_dag_visualizer_sender(event_tx.clone());
            Some(crate::dag_visualizer::grpc_streamer::start_grpc_server(
                port,
                context.clone(),
                dag_state.clone(),
                event_tx,
            ))
        } else {
            None
        };

        info!(
            "Consensus authority started, took {:?}",
            context.start_time.elapsed()
        );

        Self {
            context,
            transaction_client: Arc::new(tx_client),
            header_synchronizer,
            shard_reconstructor,
            cordial_knowledge,
            transactions_synchronizer,
            regular_commit_syncer_handle,
            fast_commit_syncer_handle,
            leader_timeout_handle,
            core_thread_handle,
            subscriber,
            network_manager,
            #[cfg(msim)]
            store,
            dag_state: dag_state.clone(),
            #[cfg(test)]
            sync_last_known_own_block,
            #[cfg(feature = "dag-visualizer")]
            dag_visualizer_handle,
        }
    }

    pub async fn stop(mut self) -> StopTimings {
        info!(
            "Stopping authority. Total run time: {:?}",
            self.context.start_time.elapsed()
        );

        // Gracefully stop DAG visualizer server if running.
        #[cfg(feature = "dag-visualizer")]
        if let Some((handle, shutdown_tx)) = self.dag_visualizer_handle.take() {
            let _ = shutdown_tx.send(());
            let _ = handle.await;
        }

        // First shutdown components calling into Core.
        if let Err(e) = self.header_synchronizer.stop().await {
            if e.is_panic() {
                std::panic::resume_unwind(e.into_panic());
            }
            warn!(
                "Failed to stop synchronizer when shutting down consensus: {:?}",
                e
            );
        };

        if let Err(e) = self.transactions_synchronizer.stop().await {
            if e.is_panic() {
                std::panic::resume_unwind(e.into_panic());
            }
            warn!(
                "Failed to stop transactions synchronizer when shutting down consensus: {:?}",
                e
            );
        };

        if let Err(e) = self.shard_reconstructor.stop().await {
            if e.is_panic() {
                std::panic::resume_unwind(e.into_panic());
            }
            warn!(
                "Failed to stop shard reconstructor when shutting down consensus: {:?}",
                e
            );
        };

        if let Err(e) = self.cordial_knowledge.stop().await {
            if e.is_panic() {
                std::panic::resume_unwind(e.into_panic());
            }
            warn!(
                "Failed to stop cordial knowledge manager when shutting down consensus: {:?}",
                e
            );
        }

        self.regular_commit_syncer_handle.stop().await;
        if let Some(handle) = self.fast_commit_syncer_handle.take() {
            handle.stop().await;
        }
        self.leader_timeout_handle.stop().await;
        let tasks_stopped = Instant::now();
        // Shutdown Core to stop block productions and broadcast.
        // When using streaming, all subscribers to broadcast blocks stop after this.
        self.core_thread_handle.stop().await;
        let core_stopped = Instant::now();
        // Final flush to ensure all buffered data (including pending transactions
        // referenced by not-yet-solid commits) is persisted before shutdown.
        self.dag_state.write().flush();
        let dag_flushed = Instant::now();
        // Stop outgoing long-lived streams before stopping network server.
        self.subscriber.stop();
        self.network_manager.stop().await;
        let network_stopped = Instant::now();

        self.context
            .metrics
            .node_metrics
            .uptime
            .observe(self.context.start_time.elapsed().as_secs_f64());

        StopTimings {
            tasks_stopped,
            core_stopped,
            dag_flushed,
            network_stopped,
        }
    }

    #[cfg(msim)]
    pub async fn stop_and_clear_transactions(self) -> Result<(), String> {
        let store = self.store.clone();
        self.stop().await;
        store
            .delete_all_transactions()
            .map_err(|err| err.to_string())
    }

    pub fn transaction_client(&self) -> Arc<TransactionClient> {
        self.transaction_client.clone()
    }

    #[cfg(test)]
    pub(crate) fn context(&self) -> &Arc<Context> {
        &self.context
    }

    #[cfg(test)]
    fn sync_last_known_own_block_enabled(&self) -> bool {
        self.sync_last_known_own_block
    }

    /// Stop transaction synchronizer for testing pending subdags.
    #[cfg(test)]
    pub(crate) async fn stop_transactions_synchronizer_for_test(
        &self,
    ) -> Result<(), tokio::task::JoinError> {
        self.transactions_synchronizer.stop().await
    }

    /// Stop shard reconstructor for testing pending subdags.
    #[cfg(test)]
    pub(crate) async fn stop_shard_reconstructor_for_test(
        &self,
    ) -> Result<(), tokio::task::JoinError> {
        self.shard_reconstructor.stop().await
    }

    /// Unsubscribe from a specific peer for testing network partition
    /// scenarios.
    #[cfg(test)]
    pub(crate) fn unsubscribe_from_peer_for_test(&self, peer: AuthorityIndex) {
        self.subscriber.unsubscribe(peer);
    }

    /// Access dag_state for testing pending subdags scenarios.
    #[cfg(test)]
    pub(crate) fn dag_state_for_test(&self) -> &Arc<RwLock<DagState>> {
        &self.dag_state
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        cmp::max,
        collections::{BTreeMap, BTreeSet, HashMap},
        sync::Arc,
        time::Duration,
    };

    use iota_metrics::monitored_mpsc::{UnboundedReceiver, unbounded_channel};
    use iota_protocol_config::ProtocolConfig;
    use prometheus_filtered::Registry;
    use rstest::rstest;
    use starfish_config::{Parameters, local_committee_and_keys};
    use tempfile::TempDir;
    use tokio::time::{sleep, timeout};
    use typed_store::DBMetrics;

    use super::*;
    use crate::{
        CommitConsumerMonitor, CommittedSubDag,
        block_header::{BlockRef, GENESIS_ROUND, Round},
        commit::{CommitDigest, CommitIndex},
        storage::{Store, WriteBatch},
        transaction::{NoopTransactionVerifier, Priority},
    };

    #[tokio::test]
    async fn test_authority_start_and_stop() {
        let (committee, keypairs) = local_committee_and_keys(0, vec![1]);
        let registry = Registry::new();

        let temp_dir = TempDir::new().unwrap();
        let parameters = Parameters {
            db_path: temp_dir.keep(),
            enable_peer_responsiveness_ranking: false,
            ..Default::default()
        };
        let txn_verifier = NoopTransactionVerifier {};

        let own_index = committee.to_authority_index(0).unwrap();
        let protocol_keypair = keypairs[own_index].1.clone();
        let network_keypair = keypairs[own_index].0.clone();

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_consumer = CommitConsumer::new(sender, 0);

        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();

        let authority = ConsensusAuthority::start(
            0,
            own_index,
            committee,
            parameters,
            protocol_config,
            protocol_keypair,
            network_keypair,
            Arc::new(Clock::default()),
            Arc::new(txn_verifier),
            commit_consumer,
            registry,
            0,
        )
        .await;

        assert_eq!(authority.context().own_index, own_index);
        assert_eq!(authority.context().committee.epoch(), 0);
        assert_eq!(authority.context().committee.size(), 1);

        authority.stop().await;
    }

    /// Disabling the fast commit syncer locally (protocol flag still on) is a
    /// supported operator escape hatch: the node must start and run on the
    /// regular commit syncer alone.
    #[tokio::test]
    async fn starts_with_fast_commit_syncer_disabled() {
        let (committee, keypairs) = local_committee_and_keys(0, vec![1]);
        let registry = Registry::new();

        let temp_dir = TempDir::new().unwrap();
        let parameters = Parameters {
            db_path: temp_dir.keep(),
            enable_fast_commit_syncer: false,
            enable_peer_responsiveness_ranking: false,
            ..Default::default()
        };
        let txn_verifier = NoopTransactionVerifier {};

        let own_index = committee.to_authority_index(0).unwrap();
        let protocol_keypair = keypairs[own_index].1.clone();
        let network_keypair = keypairs[own_index].0.clone();

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_consumer = CommitConsumer::new(sender, 0);

        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();

        let authority = ConsensusAuthority::start(
            0,
            own_index,
            committee,
            parameters,
            protocol_config,
            protocol_keypair,
            network_keypair,
            Arc::new(Clock::default()),
            Arc::new(txn_verifier),
            commit_consumer,
            registry,
            0,
        )
        .await;

        authority.stop().await;
    }

    /// A node interrupted mid-fast-sync (durable `fast_sync_ongoing` flag set)
    /// that restarts with the fast commit syncer disabled has no way to finish
    /// recovery, so startup must fail loudly instead of hanging silently.
    #[tokio::test]
    #[should_panic(expected = "fast_sync_ongoing set but enable_fast_commit_syncer is disabled")]
    async fn refuses_to_start_when_fast_sync_interrupted_and_syncer_disabled() {
        let (committee, keypairs) = local_committee_and_keys(0, vec![1]);
        let registry = Registry::new();

        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.keep();

        // Seed the durable flag as if the node had crashed mid-fast-sync.
        {
            let store = RocksDBStore::new(db_path.to_str().unwrap());
            store
                .write(WriteBatch {
                    fast_commit_sync_flag: Some(true),
                    ..Default::default()
                })
                .unwrap();
        }

        let parameters = Parameters {
            db_path,
            enable_fast_commit_syncer: false,
            enable_peer_responsiveness_ranking: false,
            ..Default::default()
        };
        let txn_verifier = NoopTransactionVerifier {};

        let own_index = committee.to_authority_index(0).unwrap();
        let protocol_keypair = keypairs[own_index].1.clone();
        let network_keypair = keypairs[own_index].0.clone();

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_consumer = CommitConsumer::new(sender, 0);

        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();

        let _authority = ConsensusAuthority::start(
            0,
            own_index,
            committee,
            parameters,
            protocol_config,
            protocol_keypair,
            network_keypair,
            Arc::new(Clock::default()),
            Arc::new(txn_verifier),
            commit_consumer,
            registry,
            0,
        )
        .await;
    }

    /// This test checks that an authority can be restarted and still get synced
    /// with the rest of the committee.
    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_restart_authority_committee(#[values(4, 6)] num_of_authorities: usize) {
        telemetry_subscribers::init_for_testing();
        let db_registry = Registry::new();
        DBMetrics::init(&db_registry);

        let (committee, keypairs) =
            local_committee_and_keys(0, vec![1; num_of_authorities].to_vec());
        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();

        let temp_dirs = (0..num_of_authorities)
            .map(|_| TempDir::new().unwrap())
            .collect::<Vec<_>>();

        let mut output_receivers = Vec::with_capacity(committee.size());
        let mut authorities = Vec::with_capacity(committee.size());
        let mut boot_counters = vec![0; num_of_authorities];
        let mut consumer_monitors = Vec::with_capacity(committee.size());

        for (index, _authority_info) in committee.authorities() {
            let (authority, receiver, monitor) = make_authority(
                index,
                &temp_dirs[index.value()],
                committee.clone(),
                keypairs.clone(),
                boot_counters[index],
                protocol_config.clone(),
            )
            .await;
            boot_counters[index] += 1;
            output_receivers.push(receiver);
            consumer_monitors.push(monitor);
            authorities.push(authority);
        }

        const NUM_TRANSACTIONS: u8 = 24;
        let mut submitted_transactions = BTreeSet::<Vec<u8>>::new();
        for i in 0..NUM_TRANSACTIONS {
            let txn = vec![i; 16];
            submitted_transactions.insert(txn.clone());
            authorities[i as usize % authorities.len()]
                .transaction_client()
                .submit(vec![txn], Priority::Normal)
                .await
                .unwrap();
        }

        let total_timeout = Duration::from_secs(30);
        let start = Instant::now();
        for (index, receiver) in output_receivers.iter_mut().enumerate() {
            let mut expected_transactions = submitted_transactions.clone();
            loop {
                if start.elapsed() > total_timeout {
                    panic!(
                        "Test failed: Not all transactions were committed after {total_timeout:?}. Missing: {expected_transactions:?}"
                    );
                }
                let committed_subdag =
                    tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                        .await
                        .unwrap()
                        .unwrap();
                let commit_index = committed_subdag.commit_ref.index;
                consumer_monitors[index].set_highest_handled_commit(commit_index);
                for txns in committed_subdag.transactions {
                    for txn in txns.transactions().iter().map(|t| t.data().to_vec()) {
                        assert!(
                            expected_transactions.remove(&txn),
                            "Transaction not submitted or already seen: {txn:?}"
                        );
                    }
                }

                if expected_transactions.is_empty() {
                    break;
                }
            }
        }

        // Stop authority 0.
        let stopped_authority_index = committee.to_authority_index(0).unwrap();
        authorities
            .remove(stopped_authority_index.value())
            .stop()
            .await;

        // Add some new transactions while authority 0 is down.
        const BIG_NUM_TRANSACTIONS: u8 = 120;
        for i in NUM_TRANSACTIONS..BIG_NUM_TRANSACTIONS {
            let txn = vec![i; 16];
            submitted_transactions.insert(txn.clone());
            authorities[i as usize % authorities.len()]
                .transaction_client()
                .submit(vec![txn], Priority::Normal)
                .await
                .unwrap();
        }

        sleep(Duration::from_secs(5)).await;

        // After a long sleep, add some new transactions while authority 0 is down.
        // We expect that the transaction synchronizer of authority 0 will kick in to
        // download the transactions that were submitted while it was down.
        for i in BIG_NUM_TRANSACTIONS..2 * BIG_NUM_TRANSACTIONS {
            let txn = vec![i; 16];
            submitted_transactions.insert(txn.clone());
            authorities[i as usize % authorities.len()]
                .transaction_client()
                .submit(vec![txn], Priority::Normal)
                .await
                .unwrap();
        }

        // Restart authority 0 and let it run.
        let (authority, receiver, monitor) = make_authority(
            stopped_authority_index,
            &temp_dirs[stopped_authority_index.value()],
            committee.clone(),
            keypairs.clone(),
            boot_counters[stopped_authority_index],
            protocol_config.clone(),
        )
        .await;
        boot_counters[stopped_authority_index] += 1;
        output_receivers[stopped_authority_index] = receiver;
        consumer_monitors[stopped_authority_index] = monitor;
        authorities.insert(stopped_authority_index.value(), authority);

        let mut expected_transactions = submitted_transactions.clone();

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut last_committed_index = vec![0; num_of_authorities];
        let mut last_round_committed_blocks = vec![0; num_of_authorities];
        let spread = |values: &[u32]| values.iter().max().unwrap() - values.iter().min().unwrap();
        loop {
            let mut record_commit = |index: usize, committed_subdag: CommittedSubDag| {
                for block_ref in &committed_subdag.base.committed_header_refs {
                    if block_ref.round > GENESIS_ROUND {
                        let author_index = block_ref.author;
                        last_round_committed_blocks[author_index] =
                            max(last_round_committed_blocks[author_index], block_ref.round);
                    }
                }

                if index == stopped_authority_index.value() {
                    for txns in &committed_subdag.transactions {
                        for txn in txns.transactions().iter().map(|t| t.data().to_vec()) {
                            assert!(
                                expected_transactions.remove(&txn),
                                "Transaction not submitted or already seen: {txn:?}"
                            );
                        }
                    }
                }
                let commit_index = committed_subdag.commit_ref.index;
                assert!(last_committed_index[index] < commit_index);
                last_committed_index[index] = commit_index;
                // Manually update the commit consumer monitor with the highest handled commit
                consumer_monitors[index].set_highest_handled_commit(commit_index);
            };
            for (index, receiver) in output_receivers.iter_mut().enumerate() {
                let pass_deadline = Instant::now() + Duration::from_millis(25);
                while Instant::now() < pass_deadline {
                    let remaining = pass_deadline - Instant::now();
                    if let Ok(Some(committed_subdag)) =
                        tokio::time::timeout(remaining, receiver.recv()).await
                    {
                        record_commit(index, committed_subdag);
                    } else {
                        // If we time out, we assume that no new dags were committed.
                        break;
                    }
                }
            }

            // The pass above reads the receivers one after another while authorities keep
            // committing; draining them without awaiting reads all of them at one moment.
            for (index, receiver) in output_receivers.iter_mut().enumerate() {
                while let Ok(committed_subdag) = receiver.try_recv() {
                    record_commit(index, committed_subdag);
                }
            }

            // Stop as soon as the asserts below hold.
            let synced = expected_transactions.is_empty()
                && spread(&last_committed_index) < 5
                && spread(&last_round_committed_blocks) < 5;
            if synced || Instant::now() >= deadline {
                break;
            }
        }

        // Stop all authorities and exit.
        for authority in authorities {
            authority.stop().await;
        }

        // Expect that authorities get synced and commit indices are close enough.
        let min_commit_index = last_committed_index.iter().min().unwrap();
        let max_commit_index = last_committed_index.iter().max().unwrap();
        assert!(
            max_commit_index - min_commit_index < 5,
            "Commit indices are not close enough: min = {min_commit_index}, max = {max_commit_index}, all = {last_committed_index:?}"
        );

        // Expect that all transactions were submitted and processed.
        assert!(
            expected_transactions.is_empty(),
            "Not all transactions were submitted and processed: {expected_transactions:?}",
        );

        // Expect that all authorities have committed blocks in rounds that are close
        // enough.
        let min_round = last_round_committed_blocks.iter().min().unwrap();
        let max_round = last_round_committed_blocks.iter().max().unwrap();
        assert!(
            max_round - min_round < 5,
            "Committed block rounds are not close enough: min = {min_round}, max = {max_round}, all = {last_round_committed_blocks:?}"
        );
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_small_committee(#[values(1, 2, 3)] num_authorities: usize) {
        let db_registry = Registry::new();
        DBMetrics::init(&db_registry);

        let (committee, keypairs) = local_committee_and_keys(0, vec![1; num_authorities]);
        let protocol_config: ProtocolConfig = ProtocolConfig::get_for_max_version_UNSAFE();

        let temp_dirs = (0..num_authorities)
            .map(|_| TempDir::new().unwrap())
            .collect::<Vec<_>>();

        let mut output_receivers = Vec::with_capacity(committee.size());
        let mut authorities: Vec<ConsensusAuthority> = Vec::with_capacity(committee.size());
        let mut boot_counters = vec![0; num_authorities];

        for (index, _authority_info) in committee.authorities() {
            let (authority, receiver, _) = make_authority(
                index,
                &temp_dirs[index.value()],
                committee.clone(),
                keypairs.clone(),
                boot_counters[index],
                protocol_config.clone(),
            )
            .await;
            boot_counters[index] += 1;
            output_receivers.push(receiver);
            authorities.push(authority);
        }

        const NUM_TRANSACTIONS: u8 = 15;
        let mut submitted_transactions = BTreeSet::<Vec<u8>>::new();
        for i in 0..NUM_TRANSACTIONS {
            let txn = vec![i; 16];
            submitted_transactions.insert(txn.clone());
            authorities[i as usize % authorities.len()]
                .transaction_client()
                .submit(vec![txn], Priority::Normal)
                .await
                .unwrap();
        }

        let total_timeout = Duration::from_secs(30);
        let start = Instant::now();
        for receiver in output_receivers.iter_mut() {
            let mut expected_transactions = submitted_transactions.clone();
            loop {
                if start.elapsed() > total_timeout {
                    panic!(
                        "Test failed: Not all transactions were committed after {total_timeout:?}. Missing: {expected_transactions:?}",
                    );
                }
                let committed_subdag =
                    tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                        .await
                        .unwrap()
                        .unwrap();
                for txns in committed_subdag.transactions {
                    for txn in txns.transactions().iter().map(|t| t.data().to_vec()) {
                        assert!(
                            expected_transactions.remove(&txn),
                            "Transaction not submitted or already seen: {txn:?}"
                        );
                    }
                }

                if expected_transactions.is_empty() {
                    break;
                }
            }
        }

        // Stop authority 0.
        let index = committee.to_authority_index(0).unwrap();
        authorities.remove(index.value()).stop().await;

        // Restart authority 0 and let it run until it commits a leader above its
        // last block. A quorum needs every authority of a committee this small, so
        // that commit needs new blocks of authority 0.
        let (authority, receiver, _) = make_authority(
            index,
            &temp_dirs[index.value()],
            committee.clone(),
            keypairs.clone(),
            boot_counters[index],
            protocol_config.clone(),
        )
        .await;
        let last_own_round = authority
            .dag_state_for_test()
            .read()
            .get_last_proposed_block_header()
            .reference()
            .round;
        boot_counters[index] += 1;
        output_receivers[index] = receiver;
        authorities.insert(index.value(), authority);
        timeout(Duration::from_secs(30), async {
            loop {
                let committed_subdag = output_receivers[index]
                    .recv()
                    .await
                    .expect("a running authority keeps its output open");
                if committed_subdag.leader.round > last_own_round {
                    break;
                }
            }
        })
        .await
        .expect("the restarted authority committed no leader above its last block");

        // Stop all authorities and exit.
        for authority in authorities {
            authority.stop().await;
        }
    }

    /// This test checks that an authority can recover from amnesia
    /// successfully.
    #[tokio::test(flavor = "current_thread")]
    async fn test_amnesia_recovery_success() {
        telemetry_subscribers::init_for_testing();
        let db_registry = Registry::new();
        DBMetrics::init(&db_registry);

        const NUM_OF_AUTHORITIES: usize = 4;
        let (committee, keypairs) = local_committee_and_keys(0, [1; NUM_OF_AUTHORITIES].to_vec());
        let mut output_receivers = vec![];
        let mut authorities = BTreeMap::new();
        let mut temp_dirs = BTreeMap::new();
        let mut boot_counters = [0; NUM_OF_AUTHORITIES];

        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();

        for (index, _authority_info) in committee.authorities() {
            let dir = TempDir::new().unwrap();
            let (authority, receiver, _) = make_authority(
                index,
                &dir,
                committee.clone(),
                keypairs.clone(),
                boot_counters[index],
                protocol_config.clone(),
            )
            .await;
            assert!(
                authority.sync_last_known_own_block_enabled(),
                "Expected syncing of last known own block to be enabled as all authorities are of empty db and boot for first time."
            );
            boot_counters[index] += 1;
            output_receivers.push(receiver);
            authorities.insert(index, authority);
            temp_dirs.insert(index, dir);
        }

        // Now we take the receiver of authority 1 and we wait until we see at least one
        // block committed from this authority. That way we'll be 100% sure
        // that at least one block has been proposed and successfully received
        // by a quorum of nodes.
        let index_1 = committee.to_authority_index(1).unwrap();
        'outer: while let Some(result) =
            timeout(Duration::from_secs(10), output_receivers[index_1].recv())
                .await
                .expect("Timed out while waiting for at least one committed block from authority 1")
        {
            for block_ref in &result.base.committed_header_refs {
                if block_ref.round > GENESIS_ROUND && block_ref.author == index_1 {
                    break 'outer;
                }
            }
        }

        // Stop authorities 1, 2 & 3.
        // * Authority 1 will be used to wipe out their DB and practically "force" the amnesia
        //   recovery.
        // * Authorities 2 and 3 are stopped to simulate less than 2f+1 availability, which will
        //   make authority 1 retry during amnesia recovery until it has finally managed to
        //   successfully get back 2f+1 responses, once authority 2 is up and running again.
        sleep(Duration::from_secs(1)).await;
        authorities.remove(&index_1).unwrap().stop().await;
        // We wait for the rest of the authorities to create some blocks without
        // authority 1.
        sleep(Duration::from_secs(5)).await;
        let index_2 = committee.to_authority_index(2).unwrap();
        authorities.remove(&index_2).unwrap().stop().await;
        let index_3 = committee.to_authority_index(3).unwrap();
        authorities.remove(&index_3).unwrap().stop().await;
        sleep(Duration::from_secs(5)).await;

        // Drain any remaining messages from the receiver of the last working authority
        // before restarting authority 1 and remember the last commit index
        let index_0 = committee.to_authority_index(0).unwrap();
        let mut last_commit_before_restart = 0u32;
        while let Ok(Some(committed_subdag)) =
            timeout(Duration::from_millis(100), output_receivers[index_0].recv()).await
        {
            last_commit_before_restart = committed_subdag.commit_ref.index;
        }

        // Authority 1: create a new directory to simulate amnesia. The node will
        // attempt to synchronize the last own block and recover from there. It
        // won't be able to do that successfully as authority 2 is still down.
        // We don't expect any output while there is no quorum.
        let dir = TempDir::new().unwrap();
        // We do reset the boot counter for this one to simulate a "binary" restart
        boot_counters[index_1] = 0;
        let (authority, receiver_1, _) = make_authority(
            index_1,
            &dir,
            committee.clone(),
            keypairs.clone(),
            boot_counters[index_1],
            protocol_config.clone(),
        )
        .await;
        assert!(
            authority.sync_last_known_own_block_enabled(),
            "Authority should have the sync of last own block enabled"
        );
        output_receivers[index_1] = receiver_1;
        boot_counters[index_1] += 1;
        authorities.insert(index_1, authority);
        temp_dirs.insert(index_1, dir);
        // let it run for some time
        sleep(Duration::from_secs(5)).await;

        // Drain any messages from the new receiver and verify there are no NEW commits.
        // The new authority may receive CommittedSubDags via block subscription for
        // blocks that were committed BEFORE the restart (commit index <=
        // last_commit_before_restart). However, it should NOT create any NEW
        // commits since there's no quorum (only 2/4).
        while let Ok(Some(committed_subdag)) =
            timeout(Duration::from_millis(100), output_receivers[index_1].recv()).await
        {
            if committed_subdag.commit_ref.index > last_commit_before_restart {
                panic!(
                    "Expected no new commits after restart, but received commit index {} (last before restart was {})",
                    committed_subdag.commit_ref.index, last_commit_before_restart
                );
            }
        }

        // Now spin up authority 2 using its earlier directory - so no amnesia recovery
        // should be forced here. Authority 1 should be able to recover from
        // amnesia successfully.
        let (authority, _receiver, _) = make_authority(
            index_2,
            &temp_dirs[&index_2],
            committee.clone(),
            keypairs,
            boot_counters[index_2],
            protocol_config.clone(),
        )
        .await;
        assert!(
            !authority.sync_last_known_own_block_enabled(),
            "Authority should not have attempted to sync the last own block"
        );
        boot_counters[index_2] += 1;
        authorities.insert(index_2, authority);
        sleep(Duration::from_secs(5)).await;

        // We wait until we see at least one committed block authored from this
        // authority
        let received_from_authority_1 = timeout(Duration::from_secs(10), async {
            'outer: while let Some(result) = output_receivers[index_1].recv().await {
                for block_ref in &result.base.committed_header_refs {
                    if block_ref.round > GENESIS_ROUND && block_ref.author == index_1 {
                        break 'outer;
                    }
                }
            }
        })
        .await;

        if received_from_authority_1.is_err() {
            panic!(
                "Timed out while waiting for at least one committed block from authority {index_1}"
            );
        }

        // Stop all authorities and exit.
        for (_, authority) in authorities {
            authority.stop().await;
        }
    }

    // TODO: create a fixture
    async fn make_authority(
        index: AuthorityIndex,
        db_dir: &TempDir,
        committee: Committee,
        keypairs: Vec<(NetworkKeyPair, ProtocolKeyPair)>,
        boot_counter: u64,
        protocol_config: ProtocolConfig,
    ) -> (
        ConsensusAuthority,
        UnboundedReceiver<CommittedSubDag>,
        Arc<CommitConsumerMonitor>,
    ) {
        let registry = Registry::new();

        // Cache less blocks to exercise commit sync.
        let parameters = Parameters {
            db_path: db_dir.path().to_path_buf(),
            dag_state_cached_rounds: 5,
            commit_sync_parallel_fetches: 2,
            commit_sync_batch_size: 10,
            sync_last_known_own_block_timeout: Duration::from_millis(2_000),
            enable_fast_commit_syncer: true,
            enable_peer_responsiveness_ranking: false,
            ..Default::default()
        };
        let txn_verifier = NoopTransactionVerifier {};

        let protocol_keypair = keypairs[index].1.clone();
        let network_keypair = keypairs[index].0.clone();

        let (sender, receiver) = unbounded_channel("consensus_output");
        let commit_consumer = CommitConsumer::new(sender, 0);

        let consensus_consumer_monitor = commit_consumer.monitor();

        let authority = ConsensusAuthority::start(
            0,
            index,
            committee,
            parameters,
            protocol_config,
            protocol_keypair,
            network_keypair,
            Arc::new(Clock::default()),
            Arc::new(txn_verifier),
            commit_consumer,
            registry,
            boot_counter,
        )
        .await;

        (authority, receiver, consensus_consumer_monitor)
    }

    // Helper with custom parameters for fast commit syncer testing
    pub(crate) async fn make_authority_with_params(
        index: AuthorityIndex,
        _db_dir: &TempDir,
        committee: Committee,
        keypairs: Vec<(NetworkKeyPair, ProtocolKeyPair)>,
        boot_counter: u64,
        protocol_config: ProtocolConfig,
        parameters: Parameters,
        last_processed_commit_index: CommitIndex,
    ) -> (
        ConsensusAuthority,
        UnboundedReceiver<CommittedSubDag>,
        Arc<CommitConsumerMonitor>,
    ) {
        let registry = Registry::new();
        let txn_verifier = NoopTransactionVerifier {};

        let protocol_keypair = keypairs[index].1.clone();
        let network_keypair = keypairs[index].0.clone();

        let (sender, receiver) = unbounded_channel("consensus_output");
        let commit_consumer = CommitConsumer::new(sender, last_processed_commit_index);

        let consensus_consumer_monitor = commit_consumer.monitor();

        let authority = ConsensusAuthority::start(
            0,
            index,
            committee,
            parameters,
            protocol_config,
            protocol_keypair,
            network_keypair,
            Arc::new(Clock::default()),
            Arc::new(txn_verifier),
            commit_consumer,
            registry,
            boot_counter,
        )
        .await;

        (authority, receiver, consensus_consumer_monitor)
    }

    /// Parameters of every authority in the fast-sync tests.
    fn fast_sync_parameters(db_dir: &TempDir) -> Parameters {
        Parameters {
            db_path: db_dir.path().to_path_buf(),
            dag_state_cached_rounds: 5,
            commit_sync_parallel_fetches: 2,
            commit_sync_batch_size: 10,
            commit_sync_gap_threshold: 50,
            fast_commit_sync_batch_size: 20,
            enable_fast_commit_syncer: true,
            sync_last_known_own_block_timeout: Duration::from_millis(2_000),
            enable_peer_responsiveness_ranking: false,
            ..Default::default()
        }
    }

    /// Authorities running with the fast commit syncer, and the commits they
    /// output.
    struct FastSyncFixture {
        committee: Committee,
        keypairs: Vec<(NetworkKeyPair, ProtocolKeyPair)>,
        protocol_config: ProtocolConfig,
        temp_dirs: Vec<TempDir>,
        /// `None` while the authority is stopped.
        authorities: Vec<Option<ConsensusAuthority>>,
        boot_counters: Vec<u64>,
        consumer_monitors: Vec<Arc<CommitConsumerMonitor>>,
        output_receivers: Vec<UnboundedReceiver<CommittedSubDag>>,
        authority_commits: Vec<HashMap<CommitIndex, (CommitDigest, BlockRef)>>,
        last_committed_index: Vec<CommitIndex>,
        last_round_committed_blocks: Vec<Round>,
    }

    impl FastSyncFixture {
        const CATCH_UP_THRESHOLD: u32 = 50;
        const SECOND_RECOVERY_THRESHOLD: u32 = 200;
        const STABLE_WORK_DURATION: Duration = Duration::from_secs(30);

        async fn start(num_authorities: usize) -> Self {
            let db_registry = Registry::new();
            DBMetrics::init(&db_registry);
            let (committee, keypairs) = local_committee_and_keys(0, vec![1; num_authorities]);
            let mut fixture = Self {
                committee,
                keypairs,
                protocol_config: ProtocolConfig::get_for_max_version_UNSAFE(),
                temp_dirs: (0..num_authorities)
                    .map(|_| TempDir::new().unwrap())
                    .collect(),
                authorities: Vec::with_capacity(num_authorities),
                boot_counters: vec![0; num_authorities],
                consumer_monitors: Vec::with_capacity(num_authorities),
                output_receivers: Vec::with_capacity(num_authorities),
                authority_commits: vec![HashMap::new(); num_authorities],
                last_committed_index: vec![0; num_authorities],
                last_round_committed_blocks: vec![0; num_authorities],
            };
            for index in 0..num_authorities {
                let (authority, receiver, monitor) = fixture.start_authority(index, 0).await;
                fixture.authorities.push(Some(authority));
                fixture.output_receivers.push(receiver);
                fixture.consumer_monitors.push(monitor);
            }
            fixture
        }

        async fn start_authority(
            &mut self,
            index: usize,
            last_processed_commit_index: CommitIndex,
        ) -> (
            ConsensusAuthority,
            UnboundedReceiver<CommittedSubDag>,
            Arc<CommitConsumerMonitor>,
        ) {
            let started = make_authority_with_params(
                self.committee.to_authority_index(index).unwrap(),
                &self.temp_dirs[index],
                self.committee.clone(),
                self.keypairs.clone(),
                self.boot_counters[index],
                self.protocol_config.clone(),
                fast_sync_parameters(&self.temp_dirs[index]),
                last_processed_commit_index,
            )
            .await;
            self.boot_counters[index] += 1;
            started
        }

        /// Records the commits every running authority outputs for `duration`.
        async fn drain_for(&mut self, duration: Duration) {
            let start_time = Instant::now();
            while start_time.elapsed() < duration {
                for index in 0..self.output_receivers.len() {
                    if self.authorities[index].is_none() {
                        continue;
                    }
                    while let Ok(committed_subdag) = self.output_receivers[index].try_recv() {
                        self.record_output(index, &committed_subdag);
                    }
                }
                sleep(Duration::from_millis(50)).await;
            }
        }

        async fn stop(&mut self, index: usize) {
            self.authorities[index].take().unwrap().stop().await;
        }

        /// Restarts the stopped authority at `index` after the last commit its
        /// consumer handled.
        async fn restart(&mut self, index: usize) {
            let last_processed = self.consumer_monitors[index].highest_handled_commit();
            let (authority, receiver, monitor) = self.start_authority(index, last_processed).await;
            self.authorities[index] = Some(authority);
            self.output_receivers[index] = receiver;
            self.consumer_monitors[index] = monitor;
            self.last_committed_index[index] = 0;
        }

        /// Records the commits every authority outputs until a committed
        /// block of the authority at `index` is above the round recorded for
        /// it on entry and within `Self::CATCH_UP_THRESHOLD` rounds of the
        /// highest recorded round, or until `max_wait` passes.
        async fn wait_until_caught_up(&mut self, index: usize, max_wait: Duration) {
            let round_before = self.last_round_committed_blocks[index];
            let start_time = Instant::now();
            loop {
                if start_time.elapsed() > max_wait {
                    break;
                }
                for receiver_index in 0..self.output_receivers.len() {
                    let deadline = Instant::now() + Duration::from_millis(25);
                    while Instant::now() < deadline {
                        let remaining = deadline - Instant::now();
                        let Ok(Some(committed_subdag)) =
                            timeout(remaining, self.output_receivers[receiver_index].recv()).await
                        else {
                            break;
                        };
                        self.record_output(receiver_index, &committed_subdag);
                    }
                }

                let round = self.last_round_committed_blocks[index];
                if round > round_before
                    && round + Self::CATCH_UP_THRESHOLD >= self.highest_committed_round()
                {
                    break;
                }
            }
        }

        async fn stop_all(&mut self) {
            for authority in self.authorities.iter_mut().filter_map(Option::take) {
                authority.stop().await;
            }
        }

        /// Highest round of a recorded committed block authored by the
        /// authority at `author`.
        fn highest_committed_round_of(&self, author: usize) -> Round {
            self.last_round_committed_blocks[author]
        }

        /// Highest round of a recorded committed block of any authority.
        fn highest_committed_round(&self) -> Round {
            *self.last_round_committed_blocks.iter().max().unwrap()
        }

        /// Asserts that all authorities that recorded a commit index agree on
        /// its digest and leader.
        fn assert_commit_sequences_match(&self) {
            let authority_commits = &self.authority_commits;
            let overall_min = authority_commits
                .iter()
                .filter_map(|commits| commits.keys().min())
                .min()
                .copied()
                .unwrap_or(0);
            let overall_max = authority_commits
                .iter()
                .filter_map(|commits| commits.keys().max())
                .max()
                .copied()
                .unwrap_or(0);

            let mut mismatches = Vec::new();
            let mut mismatch_details = Vec::new();

            for commit_idx in overall_min..=overall_max {
                // Collect all (authority -> values) observations for this commit.
                let mut commit_data: Vec<(usize, CommitDigest, BlockRef)> = Vec::new();
                let mut missing = Vec::new();
                for (auth_idx, commits) in authority_commits.iter().enumerate() {
                    if let Some((digest, leader)) = commits.get(&commit_idx) {
                        commit_data.push((auth_idx, *digest, *leader));
                    } else {
                        missing.push(auth_idx);
                    }
                }

                // If fewer than 2 authorities have data for this commit index, we can't
                // establish divergence (current test semantics). Still record missing
                // for debugging if we later find mismatches elsewhere.
                if commit_data.len() < 2 {
                    continue;
                }

                // Group authorities by digest and leader for better diagnostics.
                let mut by_digest: BTreeMap<CommitDigest, Vec<usize>> = BTreeMap::new();
                let mut by_leader: BTreeMap<BlockRef, Vec<usize>> = BTreeMap::new();
                for (auth_idx, digest, leader) in &commit_data {
                    by_digest.entry(*digest).or_default().push(*auth_idx);
                    by_leader.entry(*leader).or_default().push(*auth_idx);
                }

                // Preserve the old pairwise mismatch summarization, but also attach
                // full observed values.
                if commit_data.len() >= 2 {
                    let (first_auth, first_digest, first_leader) = commit_data[0];
                    for &(auth_idx, digest, leader) in &commit_data[1..] {
                        if digest != first_digest {
                            mismatches.push(format!(
                                "Commit {commit_idx} digest mismatch: authority {first_auth} vs {auth_idx}"
                            ));
                        }
                        if leader != first_leader {
                            mismatches.push(format!(
                                "Commit {commit_idx} leader mismatch: authority {first_auth} vs {auth_idx}"
                            ));
                        }
                    }
                }

                if by_digest.len() > 1 || by_leader.len() > 1 {
                    let mut detail = String::new();
                    detail.push_str(&format!("Commit {commit_idx} mismatch details:\n"));

                    if by_digest.len() > 1 {
                        detail.push_str("  Digests observed:\n");
                        for (digest, auths) in &by_digest {
                            detail.push_str(&format!("    {digest:?}: authorities {auths:?}\n"));
                        }
                    } else {
                        // Keep a single-line summary for consistency.
                        let (digest, auths) = by_digest.iter().next().unwrap();
                        detail.push_str(&format!(
                            "  Digest consistent: {digest:?} (authorities {auths:?})\n"
                        ));
                    }

                    if by_leader.len() > 1 {
                        detail.push_str("  Leaders observed:\n");
                        for (leader, auths) in &by_leader {
                            detail.push_str(&format!("    {leader:?}: authorities {auths:?}\n"));
                        }
                    } else {
                        let (leader, auths) = by_leader.iter().next().unwrap();
                        detail.push_str(&format!(
                            "  Leader consistent: {leader:?} (authorities {auths:?})\n"
                        ));
                    }

                    // Helpful to see who didn't report this commit index at all.
                    if !missing.is_empty() {
                        detail.push_str(&format!("  Missing authorities: {missing:?}\n"));
                    }

                    mismatch_details.push(detail);
                }
            }

            // Print all mismatch details (if any) before the assert so failures are
            // actionable in CI logs.
            if !mismatch_details.is_empty() {
                eprintln!("\n=== COMMIT SEQUENCE DIVERGENCE DETAILS ===");
                for d in &mismatch_details {
                    eprintln!("{d}");
                }
            }

            assert!(
                mismatches.is_empty(),
                "Commit sequence divergence detected - {} mismatches found. \
                This indicates the fast sync authority has a different leader schedule than other authorities.\n\n{}",
                mismatches.len(),
                mismatches.join("\n")
            );
        }

        /// Records a sub-dag output by the authority at `index`: the rounds of
        /// its committed blocks and its commit, which is then marked handled.
        fn record_output(&mut self, index: usize, committed_subdag: &CommittedSubDag) {
            for block_ref in &committed_subdag.base.committed_header_refs {
                if block_ref.round > GENESIS_ROUND {
                    let author_index = block_ref.author;
                    self.last_round_committed_blocks[author_index] = max(
                        self.last_round_committed_blocks[author_index],
                        block_ref.round,
                    );
                }
            }

            let commit_index = committed_subdag.commit_ref.index;
            self.authority_commits[index].insert(
                commit_index,
                (committed_subdag.commit_ref.digest, committed_subdag.leader),
            );

            if commit_index > self.last_committed_index[index] {
                self.last_committed_index[index] = commit_index;
                self.consumer_monitors[index].set_highest_handled_commit(commit_index);
            }
        }
    }

    /// Test that FastCommitSyncer does not cause consensus divergence after
    /// restart. Verifies that all authorities agree on the same commit
    /// sequence (digest and leader) even when one authority uses fast sync
    /// to catch up after crashes.
    #[tokio::test(flavor = "current_thread")]
    async fn test_fast_commit_syncer_on_restart() {
        telemetry_subscribers::init_for_testing();
        let mut nodes = FastSyncFixture::start(7).await;
        nodes.drain_for(FastSyncFixture::STABLE_WORK_DURATION).await;

        // First stop and restart of authority 0
        nodes.stop(0).await;
        nodes.drain_for(FastSyncFixture::STABLE_WORK_DURATION).await;
        nodes.restart(0).await;
        let round_before_first_sync = nodes.highest_committed_round_of(0);
        nodes
            .wait_until_caught_up(0, Duration::from_secs(120))
            .await;
        assert!(
            nodes.highest_committed_round_of(0) > round_before_first_sync,
            "Authority should have created new blocks after first fast sync"
        );
        assert!(
            nodes.highest_committed_round_of(0) + FastSyncFixture::CATCH_UP_THRESHOLD
                >= nodes.highest_committed_round(),
            "Authority should be caught up after first fast sync"
        );
        nodes.drain_for(FastSyncFixture::STABLE_WORK_DURATION).await;

        // Second stop and restart of authority 0
        nodes.stop(0).await;
        nodes.drain_for(FastSyncFixture::STABLE_WORK_DURATION).await;
        nodes.restart(0).await;
        let round_before_second_sync = nodes.highest_committed_round_of(0);
        nodes
            .wait_until_caught_up(0, Duration::from_secs(120))
            .await;
        nodes.stop_all().await;

        assert!(
            nodes.highest_committed_round_of(0) > round_before_second_sync,
            "Authority should have created new blocks after second fast sync"
        );
        assert!(
            nodes.highest_committed_round_of(0) + FastSyncFixture::SECOND_RECOVERY_THRESHOLD
                >= nodes.highest_committed_round(),
            "Authority should be caught up after second fast sync"
        );
        nodes.assert_commit_sequences_match();
    }

    /// Test that FastCommitSyncer can recover if it crashes before finishing.
    #[tokio::test(flavor = "current_thread")]
    async fn test_fast_commit_syncer_fail_on_unfinished_fast_sync_restart() {
        telemetry_subscribers::init_for_testing();
        let mut nodes = FastSyncFixture::start(7).await;
        nodes.drain_for(FastSyncFixture::STABLE_WORK_DURATION).await;

        // First stop and restart of authority 0
        nodes.stop(0).await;
        nodes.drain_for(FastSyncFixture::STABLE_WORK_DURATION).await;
        nodes.restart(0).await;
        // Wait only 500ms for the fast sync to start up and not let it finish
        nodes
            .wait_until_caught_up(0, Duration::from_millis(500))
            .await;

        // Second stop and restart of authority 0
        nodes.stop(0).await;
        nodes.drain_for(FastSyncFixture::STABLE_WORK_DURATION).await;
        nodes.restart(0).await;
        let round_before_second_sync = nodes.highest_committed_round_of(0);
        nodes
            .wait_until_caught_up(0, Duration::from_secs(120))
            .await;
        nodes.stop_all().await;

        assert!(
            nodes.highest_committed_round_of(0) > round_before_second_sync,
            "Authority should have created new blocks after second fast sync"
        );
        assert!(
            nodes.highest_committed_round_of(0) + FastSyncFixture::SECOND_RECOVERY_THRESHOLD
                >= nodes.highest_committed_round(),
            "Authority should be caught up after second fast sync"
        );
        nodes.assert_commit_sequences_match();
    }
}
