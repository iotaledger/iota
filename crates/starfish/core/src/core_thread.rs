// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
    sync::Arc,
};

use async_trait::async_trait;
use iota_metrics::{
    monitored_mpsc::{Receiver, Sender, WeakSender, channel},
    monitored_scope, spawn_logged_monitored_task,
};
use starfish_config::AuthorityIndex;
use thiserror::Error;
use tokio::sync::{oneshot, watch};
use tracing::{info, warn};

use crate::{
    VerifiedBlockHeader,
    block_header::{
        BlockRef, CommitmentVerifiedTransactions, Round, VerifiedBlock, VerifiedOwnShard,
    },
    commit_syncer::fast::FastSyncOutput,
    context::Context,
    core::{Core, ReasonToCreateBlock},
    core_thread::CoreError::Shutdown,
    dag_state::DataSource,
    error::{ConsensusError, ConsensusResult},
    transaction_ref::TransactionRef,
};

const CORE_THREAD_COMMANDS_CHANNEL_SIZE: usize = 2000;

enum CoreThreadCommand {
    /// Add blocks to be processed and accepted
    AddBlocks(
        Vec<VerifiedBlock>,
        DataSource,
        oneshot::Sender<(
            BTreeSet<BlockRef>,
            BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        )>,
    ),
    /// Add block headers to be processed and accepted
    AddBlockHeaders(
        Vec<VerifiedBlockHeader>,
        DataSource,
        oneshot::Sender<(
            BTreeSet<BlockRef>,
            BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        )>,
    ),
    /// Add the block headers and transactions of commits fetched by the
    /// regular commit syncer.
    AddCommitSyncHeadersAndTransactions(
        Vec<VerifiedBlockHeader>,
        Vec<CommitmentVerifiedTransactions>,
        oneshot::Sender<(
            BTreeSet<BlockRef>,
            BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        )>,
    ),
    /// Called when the min round has passed or the leader timeout occurred and
    /// a block should be produced. When the command is called with `force =
    /// true`, then the block will be created for `round` skipping
    /// any checks (ex leader existence of previous round). More information can
    /// be found on the `Core` component.
    NewBlock(
        Round,
        oneshot::Sender<BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>>,
        ReasonToCreateBlock,
    ),
    /// Request missing blocks that need to be synced together with authorities
    /// that have these blocks.
    GetMissingBlocks(oneshot::Sender<BTreeMap<BlockRef, BTreeSet<AuthorityIndex>>>),
    /// Add transactions to be processed and accepted
    AddTransactions(
        Vec<CommitmentVerifiedTransactions>,
        oneshot::Sender<()>,
        DataSource,
    ),
    /// Add shards to the dag_state
    AddShards(Vec<VerifiedOwnShard>, oneshot::Sender<()>),
    /// Get missing transaction data that need to be synced
    GetMissingTransactionData(oneshot::Sender<BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>>),
    AddSubdagFromFastSync(FastSyncOutput, oneshot::Sender<()>),
    /// Reinitialize consensus components after fast sync completes.
    /// Stores the block headers on disk (for the cached_rounds window)
    /// and reinitializes DagState, BlockManager, CommitObserver, etc.
    /// After this, regular syncer can take over.
    ///
    /// Block headers are for blocks from commits in the cached_rounds window
    /// (~500 rounds). Commits and transactions are already stored during
    /// fast sync via handle_committed_sub_dags.
    ReinitializeComponents {
        block_headers: Vec<VerifiedBlockHeader>,
        sender: oneshot::Sender<()>,
    },
}

#[derive(Error, Debug)]
pub enum CoreError {
    #[error("Core thread shutdown: {0}")]
    Shutdown(String),
}

/// The interface to dispatch commands to CoreThread and Core.
/// Also this allows the easier mocking during unit tests.
#[async_trait]
pub trait CoreThreadDispatcher: Sync + Send + 'static {
    async fn add_blocks(
        &self,
        blocks: Vec<VerifiedBlock>,
        source: DataSource,
    ) -> Result<
        (
            BTreeSet<BlockRef>,
            BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        ),
        CoreError,
    >;

    async fn add_block_headers(
        &self,
        blocks: Vec<VerifiedBlockHeader>,
        source: DataSource,
    ) -> Result<
        (
            BTreeSet<BlockRef>,
            BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        ),
        CoreError,
    >;

    async fn add_transactions(
        &self,
        transactions: Vec<CommitmentVerifiedTransactions>,
        source: DataSource,
    ) -> Result<(), CoreError>;

    async fn add_shards(&self, shards: Vec<VerifiedOwnShard>) -> Result<(), CoreError>;

    async fn get_missing_transaction_data(
        &self,
    ) -> Result<BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>, CoreError>;

    async fn add_commit_sync_headers_and_transactions(
        &self,
        block_headers: Vec<VerifiedBlockHeader>,
        transactions: Vec<CommitmentVerifiedTransactions>,
    ) -> Result<
        (
            BTreeSet<BlockRef>,
            BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        ),
        CoreError,
    >;

    async fn add_subdags_from_fast_sync(&self, output: FastSyncOutput) -> Result<(), CoreError>;

    /// Reinitialize consensus components after fast sync completes.
    /// Stores block headers and reinitializes DagState, BlockManager,
    /// CommitObserver, etc.
    async fn reinitialize_components(
        &self,
        block_headers: Vec<VerifiedBlockHeader>,
    ) -> Result<(), CoreError>;

    async fn new_block(
        &self,
        round: Round,
        reason: ReasonToCreateBlock,
    ) -> Result<BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>, CoreError>;

    async fn get_missing_block_headers(
        &self,
    ) -> Result<BTreeMap<BlockRef, BTreeSet<AuthorityIndex>>, CoreError>;

    /// Informs the core whether consumer of produced blocks exists.
    /// This is only used by core to decide if it should propose new blocks.
    /// It is not a guarantee that produced blocks will be accepted by peers.
    fn set_quorum_subscribers_exists(&self, exists: bool) -> Result<(), CoreError>;

    fn set_last_known_proposed_round(&self, round: Round) -> Result<(), CoreError>;
}

pub(crate) struct CoreThreadHandle {
    sender: Sender<CoreThreadCommand>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl CoreThreadHandle {
    pub async fn stop(self) {
        // drop the sender, that will force all the other weak senders to not able to
        // upgrade.
        drop(self.sender);
        self.join_handle.await.ok();
    }
}

struct CoreThread {
    core: Core,
    receiver: Receiver<CoreThreadCommand>,
    rx_quorum_subscribers_exists: watch::Receiver<bool>,
    rx_last_known_proposed_round: watch::Receiver<Round>,
    context: Arc<Context>,
    /// True if fast sync was/is ongoing
    fast_sync_ongoing: bool,
}

impl CoreThread {
    #[cfg_attr(test,tracing::instrument(skip_all, name ="",fields(authority = %self.context.own_index)))]
    pub async fn run(mut self) -> ConsensusResult<()> {
        tracing::debug!(
            "Started core thread, fast_sync_ongoing={}",
            self.fast_sync_ongoing
        );

        // The per-command `Core::*` scopes nest, so they cannot be summed; this
        // times the whole dispatch instead.
        let handle_command = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["CoreThread::handle_command"]);

        loop {
            tokio::select! {
                command = self.receiver.recv() => {
                    let Some(command) = command else {
                        break;
                    };
                    self.context.metrics.node_metrics.core_lock_dequeued.inc();
                    let _scope = handle_command.start_timer();

                    // During fast sync, ignore all commands except AddSubdagFromFastSync and ReinitializeComponents
                    if self.fast_sync_ongoing && !matches!(command, CoreThreadCommand::AddSubdagFromFastSync(..) | CoreThreadCommand::ReinitializeComponents { .. }) {
                        match command {
                            CoreThreadCommand::AddBlocks(_, _, sender) |
                            CoreThreadCommand::AddBlockHeaders(_, _, sender) |
                            CoreThreadCommand::AddCommitSyncHeadersAndTransactions(_, _, sender) => {
                                sender.send((Default::default(), Default::default())).ok();
                            }
                            CoreThreadCommand::NewBlock(_, sender, _) => {
                                sender.send(Default::default()).ok();
                            }
                            CoreThreadCommand::GetMissingBlocks(sender) => {
                                sender.send(Default::default()).ok();
                            }
                            CoreThreadCommand::AddTransactions(_, sender, _) |
                            CoreThreadCommand::AddShards(_, sender) => {
                                sender.send(()).ok();
                            }
                            CoreThreadCommand::GetMissingTransactionData(sender) => {
                                sender.send(Default::default()).ok();
                            }
                            CoreThreadCommand::AddSubdagFromFastSync(..) |
                            CoreThreadCommand::ReinitializeComponents { .. } => unreachable!(),
                        }
                        continue;
                    }

                    match command {
                        CoreThreadCommand::AddSubdagFromFastSync(output, sender) => {
                            info!("Adding subdags from fast sync, entering fast sync mode; {} index_start and {} index_end", output.committed_subdags.first().map(|sd| sd.base.leader.round).unwrap_or(0), output.committed_subdags.last().map(|sd| sd.base.leader.round).unwrap_or(0));
                            self.fast_sync_ongoing = true;
                            let _scope = monitored_scope("CoreThread::loop::add_subdags_from_fast_sync");
                            self.core.handle_committed_sub_dags_from_fast_sync(output)?;
                            sender.send(()).ok();
                        }
                        CoreThreadCommand::AddBlocks(blocks, source, sender) => {
                            let _scope = monitored_scope("CoreThread::loop::add_blocks");
                            let (missing_block_refs, missing_committed_txns) = self.core.add_blocks(blocks, source)?;
                            sender.send((missing_block_refs, missing_committed_txns)).ok();
                        }
                        CoreThreadCommand::AddBlockHeaders(block_headers, source, sender) => {
                            let _scope = monitored_scope("CoreThread::loop::add_block_headers");
                            let (missing_block_refs, missing_committed_txns) =
                                self.core.add_block_headers(block_headers, source)?;
                            sender.send((missing_block_refs, missing_committed_txns)).ok();
                        }
                        CoreThreadCommand::AddCommitSyncHeadersAndTransactions(block_headers, transactions, sender) => {
                            let _scope = monitored_scope("CoreThread::loop::add_commit_sync_headers_and_transactions");
                            let (missing_block_refs, missing_committed_txns) = self.core.add_commit_sync_headers_and_transactions(block_headers, transactions)?;
                            sender.send((missing_block_refs, missing_committed_txns)).ok();
                        }
                        CoreThreadCommand::NewBlock(round, sender, reason) => {
                            let _scope = monitored_scope("CoreThread::loop::new_block");
                            let (_new_block_opt, missing_committed_txns) = self.core.new_block(round, reason)?;
                            sender.send(missing_committed_txns).ok();
                        }
                        CoreThreadCommand::GetMissingBlocks(sender) => {
                            let _scope = monitored_scope("CoreThread::loop::get_missing_blocks");
                            sender.send(self.core.get_missing_blocks()).ok();
                        }
                        CoreThreadCommand::AddTransactions(transactions, sender, source) => {
                            let _scope = monitored_scope("CoreThread::loop::add_transactions");
                            self.core.add_transactions(transactions, source)?;
                            sender.send(()).ok();
                        }
                        CoreThreadCommand::AddShards(serialized_shards, sender) => {
                            let _scope = monitored_scope("CoreThread::loop::add_shards");
                            self.core.add_shards(serialized_shards)?;
                            sender.send(()).ok();
                        }
                        CoreThreadCommand::GetMissingTransactionData(sender) => {
                            let _scope = monitored_scope("CoreThread::loop::get_missing_transaction_data");
                            sender.send(self.core.get_missing_transaction_data()).ok();
                        }
                        CoreThreadCommand::ReinitializeComponents { block_headers, sender } => {
                            let _scope = monitored_scope("CoreThread::loop::reinitialize_components");
                            info!(
                                "Reinitializing components with {} block headers, exiting fast sync mode",
                                block_headers.len()
                            );
                            self.core.reinitialize_components(block_headers).await?;
                            self.fast_sync_ongoing = false;
                            sender.send(()).ok();
                        }
                    }
                }
                _ = self.rx_last_known_proposed_round.changed() => {
                    let _scope = monitored_scope("CoreThread::loop::set_last_known_proposed_round");
                    let round = *self.rx_last_known_proposed_round.borrow();
                    self.core.set_last_known_proposed_round(round);
                    if !self.fast_sync_ongoing {
                        // The locally stored last proposed block may already be at a higher
                        // round than the synced `round` (e.g. after a crash where the block
                        // was persisted but not yet broadcast). Passing `Round::MAX` defers
                        // the actual round choice to the threshold clock inside `Core`, so
                        // we always propose at the highest available round instead of
                        // skipping the call because `last_proposed_round() >= round + 1`.
                        self.core.new_block(Round::MAX, ReasonToCreateBlock::KnownLastBlock)?;
                    }
                }
                _ = self.rx_quorum_subscribers_exists.changed() => {
                    let _scope = monitored_scope("CoreThread::loop::set_quorum_subscribers_exists");
                    let should_propose_before = self.core.should_propose();
                    let exists = *self.rx_quorum_subscribers_exists.borrow();
                    self.core.set_quorum_subscribers_exists(exists);
                    if !should_propose_before && self.core.should_propose() && !self.fast_sync_ongoing {
                        // If core cannot propose before but can propose now, try to produce a new block to ensure liveness,
                        // because block proposal could have been skipped.
                        self.core.new_block(Round::MAX, ReasonToCreateBlock::QuorumSubscribersExist)?;
                    }
                }
            }
        }

        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct ChannelCoreThreadDispatcher {
    context: Arc<Context>,
    sender: WeakSender<CoreThreadCommand>,
    tx_quorum_subscribers_exists: Arc<watch::Sender<bool>>,
    tx_last_known_proposed_round: Arc<watch::Sender<Round>>,
}

impl ChannelCoreThreadDispatcher {
    /// Starts the core thread for the consensus authority and returns a
    /// dispatcher and handle for managing the core thread.
    pub(crate) fn start(
        context: Arc<Context>,
        core: Core,
        fast_sync_ongoing: bool,
    ) -> (Self, CoreThreadHandle) {
        let (sender, receiver) =
            channel("consensus_core_commands", CORE_THREAD_COMMANDS_CHANNEL_SIZE);
        let (tx_quorum_subscribers_exists, mut rx_quorum_subscribers_exists) =
            watch::channel(false);
        let (tx_last_known_proposed_round, mut rx_last_known_proposed_round) = watch::channel(0);
        rx_quorum_subscribers_exists.mark_unchanged();
        rx_last_known_proposed_round.mark_unchanged();
        let core_thread = CoreThread {
            core,
            receiver,
            rx_quorum_subscribers_exists,
            rx_last_known_proposed_round,
            context: context.clone(),
            fast_sync_ongoing,
        };

        let join_handle = spawn_logged_monitored_task!(
            async move {
                if let Err(err) = core_thread.run().await {
                    if !matches!(err, ConsensusError::Shutdown) {
                        panic!("Fatal error occurred: {err}");
                    }
                }
            },
            "ConsensusCoreThread"
        );

        // Explicitly using downgraded sender in order to allow sharing the
        // CoreThreadDispatcher but able to shutdown the CoreThread by dropping
        // the original sender.
        let dispatcher = ChannelCoreThreadDispatcher {
            context,
            sender: sender.downgrade(),
            tx_quorum_subscribers_exists: Arc::new(tx_quorum_subscribers_exists),
            tx_last_known_proposed_round: Arc::new(tx_last_known_proposed_round),
        };
        let handle = CoreThreadHandle {
            join_handle,
            sender,
        };
        (dispatcher, handle)
    }

    async fn send(&self, command: CoreThreadCommand) {
        self.context.metrics.node_metrics.core_lock_enqueued.inc();
        if let Some(sender) = self.sender.upgrade() {
            // Sampled here rather than on dequeue so a stalled core thread,
            // which stops dequeuing entirely, still reports its backlog.
            self.context
                .metrics
                .node_metrics
                .core_thread_command_queue_peak
                .observe((CORE_THREAD_COMMANDS_CHANNEL_SIZE - sender.capacity()) as u64);
            if let Err(err) = sender.send(command).await {
                warn!(
                    "Couldn't send command to core thread, probably is shutting down: {}",
                    err
                );
            }
        }
    }
}

#[async_trait]
impl CoreThreadDispatcher for ChannelCoreThreadDispatcher {
    async fn add_blocks(
        &self,
        blocks: Vec<VerifiedBlock>,
        source: DataSource,
    ) -> Result<
        (
            BTreeSet<BlockRef>,
            BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        ),
        CoreError,
    > {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::AddBlocks(blocks, source, sender))
            .await;
        Ok(receiver.await.map_err(|e| Shutdown(e.to_string()))?)
    }

    async fn add_block_headers(
        &self,
        block_headers: Vec<VerifiedBlockHeader>,
        source: DataSource,
    ) -> Result<
        (
            BTreeSet<BlockRef>,
            BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        ),
        CoreError,
    > {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::AddBlockHeaders(
            block_headers,
            source,
            sender,
        ))
        .await;
        Ok(receiver.await.map_err(|e| Shutdown(e.to_string()))?)
    }

    async fn add_transactions(
        &self,
        transactions: Vec<CommitmentVerifiedTransactions>,
        source: DataSource,
    ) -> Result<(), CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::AddTransactions(
            transactions,
            sender,
            source,
        ))
        .await;
        receiver.await.map_err(|e| Shutdown(e.to_string()))
    }

    async fn add_shards(&self, shards: Vec<VerifiedOwnShard>) -> Result<(), CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::AddShards(shards, sender))
            .await;
        receiver.await.map_err(|e| Shutdown(e.to_string()))
    }

    async fn get_missing_transaction_data(
        &self,
    ) -> Result<BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>, CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::GetMissingTransactionData(sender))
            .await;
        receiver.await.map_err(|e| Shutdown(e.to_string()))
    }

    async fn add_commit_sync_headers_and_transactions(
        &self,
        block_headers: Vec<VerifiedBlockHeader>,
        transactions: Vec<CommitmentVerifiedTransactions>,
    ) -> Result<
        (
            BTreeSet<BlockRef>,
            BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        ),
        CoreError,
    > {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::AddCommitSyncHeadersAndTransactions(
            block_headers,
            transactions,
            sender,
        ))
        .await;
        Ok(receiver.await.map_err(|e| Shutdown(e.to_string()))?)
    }

    async fn add_subdags_from_fast_sync(&self, output: FastSyncOutput) -> Result<(), CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::AddSubdagFromFastSync(output, sender))
            .await;
        Ok(receiver.await.map_err(|e| Shutdown(e.to_string()))?)
    }

    async fn reinitialize_components(
        &self,
        block_headers: Vec<VerifiedBlockHeader>,
    ) -> Result<(), CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::ReinitializeComponents {
            block_headers,
            sender,
        })
        .await;
        receiver.await.map_err(|e| Shutdown(e.to_string()))
    }

    async fn new_block(
        &self,
        round: Round,
        reason: ReasonToCreateBlock,
    ) -> Result<BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>, CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::NewBlock(round, sender, reason))
            .await;
        receiver.await.map_err(|e| Shutdown(e.to_string()))
    }

    async fn get_missing_block_headers(
        &self,
    ) -> Result<BTreeMap<BlockRef, BTreeSet<AuthorityIndex>>, CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::GetMissingBlocks(sender)).await;
        receiver.await.map_err(|e| Shutdown(e.to_string()))
    }

    fn set_quorum_subscribers_exists(&self, exists: bool) -> Result<(), CoreError> {
        self.tx_quorum_subscribers_exists
            .send(exists)
            .map_err(|e| Shutdown(e.to_string()))
    }

    fn set_last_known_proposed_round(&self, round: Round) -> Result<(), CoreError> {
        self.tx_last_known_proposed_round
            .send(round)
            .map_err(|e| Shutdown(e.to_string()))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    use iota_metrics::monitored_mpsc::unbounded_channel;
    use parking_lot::{Mutex, RwLock};
    use tokio::{
        sync::Notify,
        time::{Instant, timeout},
    };

    use super::*;
    use crate::{
        CommitConsumer, VerifiedBlockHeader,
        block_header::{BlockHeaderAPI, TestBlockHeader, VerifiedBlock, genesis_blocks},
        block_manager::BlockManager,
        commit_observer::CommitObserver,
        commit_vote_monitor::CommitVoteMonitor,
        context::Context,
        core::{Core, CoreSignals},
        dag_state::DagState,
        leader_schedule::LeaderSchedule,
        storage::{Store, WriteBatch, mem_store::MemStore},
        transaction::{TransactionClient, TransactionConsumer},
        transaction_ref::TransactionRef,
    };

    // TODO: complete the Mock for thread dispatcher to be used from several tests
    #[derive(Default)]
    pub(crate) struct MockCoreThreadDispatcher {
        blocks: Mutex<Vec<VerifiedBlock>>,
        block_headers: Mutex<Vec<VerifiedBlockHeader>>,
        missing_block_headers: parking_lot::Mutex<BTreeMap<BlockRef, BTreeSet<AuthorityIndex>>>,
        last_known_proposed_round: Mutex<Vec<Round>>,
        new_block_calls: Arc<Mutex<Vec<(Round, ReasonToCreateBlock, Instant)>>>,
        quorum_subscribers_exists: Mutex<bool>,
        reinitialize_components_calls: Mutex<usize>,
        reinitialize_components_should_fail: Mutex<bool>,
        transactions: Mutex<BTreeMap<TransactionRef, CommitmentVerifiedTransactions>>,
        /// Reported by `get_missing_transaction_data` until delivered.
        missing_transactions: Mutex<BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>>,
        /// When set, `get_missing_transaction_data` never answers.
        block_missing_transactions_queries: AtomicBool,
        /// Notified on every `get_missing_transaction_data` call.
        missing_transactions_query_entered: Notify,
        /// When set, `get_missing_block_headers` never answers.
        block_missing_block_headers_queries: AtomicBool,
        /// Notified on every `get_missing_block_headers` call.
        missing_block_headers_query_entered: Notify,
    }

    impl MockCoreThreadDispatcher {
        pub(crate) fn added_transactions(&self) -> Vec<CommitmentVerifiedTransactions> {
            self.transactions.lock().values().cloned().collect()
        }

        pub(crate) fn stub_missing_transactions(
            &self,
            missing_transactions: BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
        ) {
            *self.missing_transactions.lock() = missing_transactions;
        }

        /// Makes every `get_missing_transaction_data` call block forever, as
        /// a core thread with a long queue would.
        pub(crate) fn block_missing_transactions_queries(&self) {
            self.block_missing_transactions_queries
                .store(true, Ordering::Relaxed);
        }

        /// Waits until `get_missing_transaction_data` is called; a call made
        /// since the last wait counts.
        pub(crate) async fn missing_transactions_query_entered(&self) {
            self.missing_transactions_query_entered.notified().await;
        }

        /// Makes every `get_missing_block_headers` call block forever, as a
        /// core thread with a long queue would.
        pub(crate) fn block_missing_block_headers_queries(&self) {
            self.block_missing_block_headers_queries
                .store(true, Ordering::Relaxed);
        }

        /// Waits until `get_missing_block_headers` is called; a call made since
        /// the last wait counts.
        pub(crate) async fn missing_block_headers_query_entered(&self) {
            self.missing_block_headers_query_entered.notified().await;
        }

        pub(crate) async fn get_and_drain_block_headers(&self) -> Vec<VerifiedBlockHeader> {
            let mut block_headers = self.block_headers.lock();
            block_headers.drain(0..).collect()
        }

        pub(crate) fn get_blocks(&self) -> Vec<VerifiedBlock> {
            self.blocks.lock().clone()
        }

        pub(crate) fn get_block_headers(&self) -> Vec<VerifiedBlockHeader> {
            self.block_headers.lock().clone()
        }

        pub(crate) async fn stub_missing_block_headers(&self, block_refs: BTreeSet<BlockRef>) {
            let mut missing_block_headers = self.missing_block_headers.lock();
            for block_ref in &block_refs {
                missing_block_headers.insert(*block_ref, BTreeSet::from([block_ref.author]));
            }
        }

        pub(crate) async fn get_last_own_proposed_round(&self) -> Vec<Round> {
            let last_known_proposed_round = self.last_known_proposed_round.lock();
            last_known_proposed_round.clone()
        }

        pub(crate) async fn get_new_block_calls(
            &self,
        ) -> Vec<(Round, ReasonToCreateBlock, Instant)> {
            let mut binding = self.new_block_calls.lock();
            let all_calls = binding.drain(0..);
            all_calls.into_iter().collect()
        }

        pub(crate) fn set_reinitialize_components_should_fail(&self, should_fail: bool) {
            *self.reinitialize_components_should_fail.lock() = should_fail;
        }

        pub(crate) fn reinitialize_components_calls(&self) -> usize {
            *self.reinitialize_components_calls.lock()
        }
    }

    #[async_trait]
    impl CoreThreadDispatcher for MockCoreThreadDispatcher {
        async fn add_blocks(
            &self,
            blocks: Vec<VerifiedBlock>,
            _source: DataSource,
        ) -> Result<
            (
                BTreeSet<BlockRef>,
                BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
            ),
            CoreError,
        > {
            self.blocks.lock().extend(blocks);
            Ok((BTreeSet::default(), BTreeMap::new()))
        }

        async fn add_block_headers(
            &self,
            block_headers: Vec<VerifiedBlockHeader>,
            _source: DataSource,
        ) -> Result<
            (
                BTreeSet<BlockRef>,
                BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
            ),
            CoreError,
        > {
            let mut missing_block_headers = self.missing_block_headers.lock();
            for header in &block_headers {
                missing_block_headers.remove(&header.reference());
            }

            self.block_headers.lock().extend(block_headers);

            Ok((BTreeSet::default(), BTreeMap::new()))
        }

        async fn add_transactions(
            &self,
            transactions: Vec<CommitmentVerifiedTransactions>,
            _source: DataSource,
        ) -> Result<(), CoreError> {
            let mut missing = self.missing_transactions.lock();
            let mut added = self.transactions.lock();
            for transaction in transactions {
                let transaction_ref = transaction.transaction_ref();
                missing.remove(&transaction_ref);
                added.entry(transaction_ref).or_insert(transaction);
            }
            Ok(())
        }

        async fn add_shards(&self, _shards: Vec<VerifiedOwnShard>) -> Result<(), CoreError> {
            unimplemented!("Unimplemented")
        }

        async fn get_missing_transaction_data(
            &self,
        ) -> Result<BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>, CoreError> {
            self.missing_transactions_query_entered.notify_one();
            if self
                .block_missing_transactions_queries
                .load(Ordering::Relaxed)
            {
                std::future::pending::<()>().await;
            }
            Ok(self.missing_transactions.lock().clone())
        }

        async fn add_commit_sync_headers_and_transactions(
            &self,
            _block_headers: Vec<VerifiedBlockHeader>,
            _transactions: Vec<CommitmentVerifiedTransactions>,
        ) -> Result<
            (
                BTreeSet<BlockRef>,
                BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
            ),
            CoreError,
        > {
            Ok((BTreeSet::new(), BTreeMap::new()))
        }

        async fn add_subdags_from_fast_sync(
            &self,
            _output: FastSyncOutput,
        ) -> Result<(), CoreError> {
            unimplemented!()
        }

        async fn reinitialize_components(
            &self,
            _block_headers: Vec<VerifiedBlockHeader>,
        ) -> Result<(), CoreError> {
            *self.reinitialize_components_calls.lock() += 1;
            if *self.reinitialize_components_should_fail.lock() {
                Err(CoreError::Shutdown("test failure".to_owned()))
            } else {
                Ok(())
            }
        }

        async fn new_block(
            &self,
            round: Round,
            reason: ReasonToCreateBlock,
        ) -> Result<BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>, CoreError> {
            self.new_block_calls
                .lock()
                .push((round, reason, Instant::now()));
            Ok(BTreeMap::new())
        }

        async fn get_missing_block_headers(
            &self,
        ) -> Result<BTreeMap<BlockRef, BTreeSet<AuthorityIndex>>, CoreError> {
            self.missing_block_headers_query_entered.notify_one();
            if self
                .block_missing_block_headers_queries
                .load(Ordering::Relaxed)
            {
                std::future::pending::<()>().await;
            }
            let missing_blocks = self.missing_block_headers.lock();
            let result = missing_blocks.clone();
            Ok(result)
        }

        fn set_quorum_subscribers_exists(&self, exists: bool) -> Result<(), CoreError> {
            *self.quorum_subscribers_exists.lock() = exists;
            Ok(())
        }

        fn set_last_known_proposed_round(&self, round: Round) -> Result<(), CoreError> {
            self.last_known_proposed_round.lock().push(round);
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_core_thread() {
        telemetry_subscribers::init_for_testing();
        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));
        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        let _block_receiver = signal_receivers.block_broadcast_receiver();
        let (sender, _receiver) = unbounded_channel("consensus_output");
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));
        let commit_observer = CommitObserver::new(
            context.clone(),
            CommitConsumer::new(sender.clone(), 0),
            dag_state.clone(),
            store,
            leader_schedule.clone(),
        )
        .await;
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));
        let core = Core::new(
            context.clone(),
            leader_schedule,
            transaction_consumer,
            block_manager,
            true,
            commit_observer,
            signals,
            key_pairs.remove(context.own_index.value()).1,
            dag_state.clone(),
            false,
            Arc::new(CommitVoteMonitor::new(context.clone())),
        );

        let (core_dispatcher, handle) = ChannelCoreThreadDispatcher::start(context, core, false);

        // Now create some clones of the dispatcher
        let dispatcher_1 = core_dispatcher.clone();
        let dispatcher_2 = core_dispatcher.clone();

        // Try to send some commands
        assert!(
            dispatcher_1
                .add_blocks(vec![], DataSource::Test)
                .await
                .is_ok()
        );
        assert!(
            dispatcher_2
                .add_blocks(vec![], DataSource::Test)
                .await
                .is_ok()
        );

        assert!(
            dispatcher_1
                .add_block_headers(vec![], DataSource::Test)
                .await
                .is_ok()
        );
        assert!(
            dispatcher_2
                .add_block_headers(vec![], DataSource::Test)
                .await
                .is_ok()
        );

        // Now shutdown the dispatcher
        handle.stop().await;

        // Try to send some commands
        assert!(
            dispatcher_1
                .add_blocks(vec![], DataSource::Test)
                .await
                .is_err()
        );
        assert!(
            dispatcher_2
                .add_blocks(vec![], DataSource::Test)
                .await
                .is_err()
        );
        assert!(
            dispatcher_1
                .add_block_headers(vec![], DataSource::Test)
                .await
                .is_err()
        );
        assert!(
            dispatcher_2
                .add_block_headers(vec![], DataSource::Test)
                .await
                .is_err()
        );
    }

    // Regression test for the restart-liveness fix in the
    // `rx_last_known_proposed_round.changed()` handler.
    //
    // Scenario: validator restarts with a local last-proposed block at round 2
    // (persisted to disk before broadcast). The synced last-known-proposed-round
    // value the network reports is lower than the local round. The buggy handler
    // called `core.new_block(synced + 1, ...)` which short-circuited because
    // `last_proposed_round() >= synced + 1`, leaving the validator idle when
    // it should be proposing at the threshold-clock round. The fix passes
    // `Round::MAX` so `Core` defers the round choice to the threshold clock.
    #[tokio::test]
    async fn test_last_known_sync_wakes_threshold_clock_round() {
        telemetry_subscribers::init_for_testing();

        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());

        // Build blocks at rounds 1 and 2 for ALL authorities, including own_index.
        // Own_index having a block at round 2 is the precondition of the bug.
        let mut last_round_blocks = genesis_blocks(&context);
        let mut all_blocks = last_round_blocks.clone();
        for round in 1..=2 {
            let mut this_round_blocks = Vec::new();
            for (index, _authority) in context.committee.authorities() {
                let block = TestBlockHeader::new(round, index.value() as u8)
                    .set_ancestors(last_round_blocks.iter().map(|b| b.reference()).collect())
                    .build();
                this_round_blocks.push(VerifiedBlock::new_for_test(block));
            }
            all_blocks.extend(this_round_blocks.clone());
            last_round_blocks = this_round_blocks;
        }
        let (block_headers, block_transactions) = all_blocks
            .into_iter()
            .map(|b| (b.verified_block_header, b.verified_transactions))
            .unzip();
        store
            .write(
                WriteBatch::default()
                    .block_headers(block_headers)
                    .transactions(block_transactions),
            )
            .expect("Storage error");

        // After loading the store, DagState should report local last proposed at 2
        // and threshold clock at 3 (round 2 has a quorum from all 4 authorities).
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));
        assert_eq!(dag_state.read().get_last_proposed_block_header().round(), 2);
        assert_eq!(dag_state.read().threshold_clock_round(), 3);

        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));
        let (sender, _commit_receiver) = unbounded_channel("consensus_output");
        let commit_observer = CommitObserver::new(
            context.clone(),
            CommitConsumer::new(sender.clone(), 0),
            dag_state.clone(),
            store.clone(),
            leader_schedule.clone(),
        )
        .await;

        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        let mut block_receiver = signal_receivers.block_broadcast_receiver();

        // `sync_last_known_own_block = true` gates proposing on
        // `set_last_known_proposed_round`, which is the runtime condition this
        // test simulates.
        let core = Core::new(
            context.clone(),
            leader_schedule,
            transaction_consumer,
            block_manager,
            true,
            commit_observer,
            signals,
            key_pairs.remove(context.own_index.value()).1,
            dag_state.clone(),
            true,
            Arc::new(CommitVoteMonitor::new(context.clone())),
        );

        let (core_dispatcher, handle) =
            ChannelCoreThreadDispatcher::start(context.clone(), core, false);

        // Before the last-known sync arrives, no new block should be proposed
        // (the validator is waiting on the gate). A round-3 block leaking through
        // here would mean `sync_last_known_own_block` isn't actually gating.
        assert!(
            timeout(Duration::from_millis(200), async {
                loop {
                    let block = block_receiver.recv().await.expect("block broadcast closed");
                    if block.round() == 3 {
                        return block;
                    }
                }
            })
            .await
            .is_err(),
            "round 3 must not be proposed before last-known sync completes",
        );

        // Network reports synced round = 1; locally we are at round 2. The buggy
        // handler would call `core.new_block(1 + 1 = 2, ...)` which short-circuits
        // because `last_proposed_round() >= 2`. The fix passes `Round::MAX` so
        // `Core` runs `try_propose` at the threshold-clock round (3).
        core_dispatcher
            .set_last_known_proposed_round(1)
            .expect("core thread should be running");

        let proposed_block = timeout(Duration::from_secs(5), async {
            loop {
                let block = block_receiver.recv().await.expect("block broadcast closed");
                if block.round() == 3 {
                    return block;
                }
            }
        })
        .await
        .expect("timed out waiting for threshold-clock proposal at round 3");
        assert_eq!(proposed_block.author(), context.own_index);

        handle.stop().await;
    }
}
