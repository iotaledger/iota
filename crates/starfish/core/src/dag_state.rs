// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    cmp::{max, min},
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Included, Unbounded},
    panic,
    sync::Arc,
    vec,
};

use bytes::Bytes;
use iota_metrics::monitored_mpsc::Sender;
use itertools::Itertools as _;
use starfish_config::AuthorityIndex;
use tokio::{
    sync::{mpsc::error::TrySendError, watch},
    time::Instant,
};
use tracing::{debug, error, info, trace, warn};

#[cfg(feature = "dag-visualizer")]
use crate::dag_visualizer::grpc_streamer::DagVisualizerEvent;
use crate::{
    block_header::{
        BlockHeaderAPI, BlockHeaderDigest, BlockRef, BlockTimestampMs,
        CommitmentVerifiedTransactions, GENESIS_ROUND, Round, Slot, TransactionsCommitment,
        VerifiedBlock, VerifiedBlockHeader, VerifiedOwnShard, genesis_blocks,
    },
    commit::{
        CommitAPI as _, CommitDigest, CommitIndex, CommitInfo, CommitRange, CommitRef, CommitVote,
        GENESIS_COMMIT_INDEX, SubDagBase, TrustedCommit, load_pending_subdag_from_store,
    },
    context::Context,
    cordial_knowledge::{CordialKnowledgeMessage, EvictionRounds},
    error::ConsensusResult,
    leader_scoring::ReputationScores,
    misbehavior_store::{MisbehaviorCounts, MisbehaviorStore},
    storage::{Store, WriteBatch},
    threshold_clock::ThresholdClock,
    transaction_ref::TransactionRef,
};

/// Represents the source from which data (block headers or transactions) was
/// received and added to the DAG state. Used for metrics tracking and
/// debugging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DataSource {
    // Transaction-specific sources
    /// Transactions received via the transaction synchronizer component.
    /// This synchronizer periodically fetches missing transactions to ensure
    /// nodes stay up-to-date.
    TransactionSynchronizer,

    /// Transactions reconstructed from erasure-coded shards.
    /// Used when full transaction data isn't available, but enough shards
    /// have been collected to reconstruct it.
    ShardReconstructor,

    // Block header-specific sources
    /// Block headers received in bundles via block bundle streaming.
    BlockBundleStream,

    /// Block headers the live/periodic header synchronizer requested by
    /// reference and the peer returned.
    HeaderSynchronizerRequested,

    /// Block headers loaded from persistent storage during node recovery.
    Recover,

    // Shared sources (used for both block headers and transactions)
    /// Block created by this node itself. Used when accepting our own
    /// newly-created block into the DAG before broadcasting it.
    OwnBlock,

    /// Data received via block streaming from peers in the network.
    /// This is the primary method for receiving real-time blocks and
    /// transactions as they're created.
    BlockStreaming,

    /// Data received via commit synchronization. Block headers and transactions
    /// are fetched for all the committed blocks in synced commits.
    CommitSyncer,

    /// Transactions received via fast commit synchronization.
    FastCommitSyncer,

    /// Block headers a header-sync response volunteered beyond the refs we
    /// requested (the server's gap-fill below our requested rounds). These were
    /// not asked for by digest, so they are subject to the one-header-per-slot
    /// cap.
    HeaderSynchronizerAdditional,

    /// Data added during testing.
    /// Only used in test code.
    #[cfg(test)]
    Test,
}

impl DataSource {
    /// Whether headers from this source are subject to the far-future round
    /// bound — the live header-ingress paths, as opposed to certified catch-up,
    /// locally produced, or transaction/shard sources.
    pub(crate) fn is_subject_to_far_future_bound(&self) -> bool {
        match self {
            DataSource::BlockStreaming
            | DataSource::BlockBundleStream
            | DataSource::HeaderSynchronizerRequested
            | DataSource::HeaderSynchronizerAdditional => true,
            DataSource::TransactionSynchronizer
            | DataSource::ShardReconstructor
            | DataSource::Recover
            | DataSource::OwnBlock
            | DataSource::CommitSyncer
            | DataSource::FastCommitSyncer => false,
            #[cfg(test)]
            DataSource::Test => false,
        }
    }

    /// Whether the `quorum_receive_latency` metric should be recorded for
    /// headers from this source. That metric is `now - proposal_timestamp`, so
    /// only live network ingress reflects real propagation timing; recovery and
    /// commit/fast sync replay stored headers whose old timestamps would skew
    /// it.
    pub(crate) fn records_receive_latency(&self) -> bool {
        match self {
            DataSource::BlockStreaming
            | DataSource::BlockBundleStream
            | DataSource::HeaderSynchronizerRequested
            | DataSource::HeaderSynchronizerAdditional => true,
            DataSource::TransactionSynchronizer
            | DataSource::ShardReconstructor
            | DataSource::Recover
            | DataSource::OwnBlock
            | DataSource::CommitSyncer
            | DataSource::FastCommitSyncer => false,
            #[cfg(test)]
            DataSource::Test => false,
        }
    }

    /// Returns the string label used for metrics reporting.
    /// This ensures consistency with existing metrics that may be monitored.
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            DataSource::TransactionSynchronizer => "Transactions synchronizer",
            DataSource::ShardReconstructor => "Shard reconstructor",
            DataSource::BlockBundleStream => "Block headers in streaming",
            DataSource::HeaderSynchronizerRequested => "Header synchronizer requested",
            DataSource::Recover => "Recover",
            DataSource::OwnBlock => "Own block",
            DataSource::BlockStreaming => "Block streaming",
            DataSource::CommitSyncer => "Commit syncer",
            DataSource::FastCommitSyncer => "Fast commit syncer",
            DataSource::HeaderSynchronizerAdditional => "Header synchronizer additional",
            #[cfg(test)]
            DataSource::Test => "Test",
        }
    }

    /// Whether headers from this source are subject to the one-header-per-slot
    /// cap. Only the live ingress paths, whose content a peer chooses freely,
    /// are capped. The rest are exempt for different reasons: headers requested
    /// by digest cannot be inflated by the peer serving them, and refusing a
    /// requested ancestor would stall linearization; commit-sync headers arrive
    /// with a commit carrying a quorum of votes; recovery reads our own store
    /// and our own proposals are already one per slot by construction; and the
    /// transaction sources carry no headers at all.
    pub(crate) fn is_subject_to_slot_cap(&self) -> bool {
        match self {
            DataSource::BlockStreaming
            | DataSource::BlockBundleStream
            | DataSource::HeaderSynchronizerAdditional => true,
            DataSource::HeaderSynchronizerRequested
            | DataSource::TransactionSynchronizer
            | DataSource::ShardReconstructor
            | DataSource::Recover
            | DataSource::OwnBlock
            | DataSource::CommitSyncer
            | DataSource::FastCommitSyncer => false,
            #[cfg(test)]
            DataSource::Test => false,
        }
    }
}

impl std::fmt::Display for DataSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// DagState provides the API to write and read accepted blocks from the DAG.
/// Only uncommitted and last committed blocks are cached in memory.
/// The rest of blocks are stored on disk.
/// Refs to cached blocks and additional refs are cached as well, to speed up
/// existence checks.
///
/// Note: DagState should be wrapped with Arc<parking_lot::RwLock<_>>, to allow
/// concurrent access from multiple components.
pub(crate) struct DagState {
    context: Arc<Context>,

    /// The genesis blocks
    genesis: BTreeMap<BlockRef, VerifiedBlock>,

    /// Contains the block headers above the evicted header round of their
    /// authority.
    recent_block_headers: BTreeMap<BlockRef, VerifiedBlockHeader>,

    /// Contains recent verified transactions per authority. To access a
    /// transaction with a given transaction_ref, one needs to read first the
    /// entry with index transaction_ref.author. Evicted using the minimum
    /// between GC round for the last solid leader round evicted rounds by
    /// authority.
    recent_transactions_by_authority: Vec<BTreeMap<TransactionRef, CommitmentVerifiedTransactions>>,
    /// Contains recent own serialized shards with their Merkle proofs per
    /// authority. To access own shard for a given transaction_ref, one
    /// needs to read first the entry with index transaction_ref.author.
    /// Evicted at the GC round of the last commit.
    recent_shards_by_authority: Vec<BTreeMap<TransactionRef, Bytes>>,
    /// Indexes recent block headers refs by their authorities.
    /// Vec position corresponds to the authority index.
    recent_headers_refs_by_authority: Vec<BTreeSet<BlockRef>>,

    /// Maps (round, transactions_commitment) -> digests of every accepted
    /// header with that round and commitment, per authority. Used to look up
    /// block digests from TransactionRef components. Evicted based on solid
    /// commits, same as transactions.
    tx_ref_to_block_digests_by_authority:
        Vec<BTreeMap<(Round, TransactionsCommitment), Vec<BlockHeaderDigest>>>,

    /// Keeps track of the threshold clock for proposing blocks.
    threshold_clock: ThresholdClock,

    /// Highest round evicted from `recent_block_headers`, per authority.
    /// Accepted headers above it are all held in `recent_block_headers`, so
    /// reads above it skip the store. Those at or below it are in the store.
    /// This can be violated while `new` or `reinitialize` runs.
    evicted_header_rounds: Vec<Round>,

    /// Highest round evicted from `recent_transactions_by_authority`, per
    /// authority. Payloads this node has above it are all held in
    /// `recent_transactions_by_authority`, so reads above it skip the store.
    /// Those at or below it are in the store, except one added after its round
    /// was evicted, until the next flush writes it. This can be violated while
    /// `new` or `reinitialize` runs.
    evicted_transaction_rounds: Vec<Round>,

    /// Highest round of blocks accepted.
    highest_accepted_round: Round,

    /// Last pending consensus commit of the dag.
    last_commit: Option<TrustedCommit>,

    /// Last wall time when commit round advanced. Does not persist across
    /// restarts.
    last_commit_round_advancement_time: Option<std::time::Instant>,

    /// The last solid SubDagBase - a commit where all transactions are locally
    /// available. Does not persist across restarts and after recovery.
    /// All transactions below this round minus MAX_TRANSACTIONS_ACK_DEPTH
    /// (protocol_config.gc_depth) minus MAX_LINEARIZER_DEPTH
    /// (protocol_config.gc_depth) are evicted from memory.
    /// Used for GC calculations and as a starting point for fast sync.
    last_solid_subdag_base: Option<SubDagBase>,

    /// Rounds for latest blocks traversed by linearizer per authority.
    last_committed_rounds: Vec<Round>,

    /// Commit index of the last leader schedule update, including one whose
    /// `CommitInfo` is not flushed yet.
    last_schedule_update_index: CommitIndex,

    /// Commit votes pending to be included in new blocks. Ordered by
    /// `(index, digest)` so eviction below a threshold uses `split_off`.
    pending_commit_votes: BTreeSet<CommitVote>,

    /// Latest quorum commit index
    last_known_quorum_commit_index: CommitIndex,

    /// Acknowledgments pending to be included in new blocks. These represent
    /// votes indicating the availability of transaction data from the
    /// corresponding blocks
    pending_acknowledgments: BTreeSet<BlockRef>,

    /// Transactions to be flushed to storage.
    transactions_to_write: Vec<CommitmentVerifiedTransactions>,
    block_headers_to_write: Vec<VerifiedBlockHeader>,
    commits_to_write: Vec<TrustedCommit>,

    /// Voting block headers to be flushed to storage. These are block headers
    /// received during fast sync that contain commit votes used to certify
    /// commits.
    voting_block_headers_to_write: Vec<VerifiedBlockHeader>,

    /// Fast sync ongoing flag to be flushed to storage.
    fast_sync_ongoing_flag_to_write: Option<bool>,

    /// Buffer the reputation scores & last_committed_rounds to be flushed with
    /// the next dag state flush. This is okay because we can recover
    /// reputation scores & last_committed_rounds from the commits as
    /// needed.
    /// Each entry is a `CommitInfo` keyed by the last commit at the time it was
    /// written. Its `committed_rounds` field holds, for each authority, the
    /// highest round of its blocks committed up to that commit. Its
    /// `reputation_scores` field holds the scores taken at the end of a commit
    /// range. They are aggregated over a window ending `MAX_PENDING_COMMITS`
    /// commits before that range end, since a commit is scored only after
    /// `MAX_PENDING_COMMITS` more commits follow it. The leader schedule built
    /// from them applies from the end of that range + 1 to the end of the next
    /// range. The key is that range end, except after a recovered backlog, where
    /// it is a later commit inside the next range.
    commit_info_to_write: Vec<(CommitRef, CommitInfo)>,

    /// Misbehavior scoring metrics (in-memory + persisted buckets).
    misbehavior_store: Arc<MisbehaviorStore>,

    /// Persistent storage for blocks, commits and other consensus data.
    store: Arc<dyn Store>,

    /// The number of cached rounds
    cached_rounds: Round,

    /// Cordial Knowledge senders (main updates, eviction rounds).
    cordial_knowledge_senders: Option<(
        Sender<CordialKnowledgeMessage>,
        watch::Sender<EvictionRounds>,
    )>,

    /// Broadcast sender for DAG visualizer events.
    #[cfg(feature = "dag-visualizer")]
    dag_visualizer_sender: Option<tokio::sync::broadcast::Sender<DagVisualizerEvent>>,
}

impl DagState {
    /// Initializes DagState from storage with a freshly constructed
    /// `MisbehaviorStore`. Production code uses `new_with_misbehavior_store`
    /// to share the store with other components; this constructor exists
    /// for tests that don't need the shared instance.
    #[cfg(test)]
    pub(crate) fn new(context: Arc<Context>, store: Arc<dyn Store>) -> Self {
        let misbehavior_store = Arc::new(MisbehaviorStore::new(&context));
        Self::new_with_misbehavior_store(context, store, misbehavior_store)
    }

    /// Initializes DagState from storage with an externally-provided
    /// MisbehaviorStore, allowing it to be shared with other components.
    pub(crate) fn new_with_misbehavior_store(
        context: Arc<Context>,
        store: Arc<dyn Store>,
        misbehavior_store: Arc<MisbehaviorStore>,
    ) -> Self {
        let cached_rounds = context.parameters.dag_state_cached_rounds as Round;
        let num_authorities = context.committee.size();

        let genesis = genesis_blocks(&context)
            .into_iter()
            .map(|block| (block.reference(), block))
            .collect();

        let threshold_clock = ThresholdClock::new(1, context.clone());

        let last_commit = store
            .read_last_commit()
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"));

        let commit_info = store
            .read_last_commit_info()
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"));
        let (mut last_committed_rounds, last_schedule_update_index) =
            if let Some((commit_ref, commit_info)) = commit_info {
                tracing::info!("Recovering committed state from {commit_ref} {commit_info:?}");
                let index = commit_info.reputation_scores.commit_range.end();
                (commit_info.committed_rounds, index)
            } else {
                tracing::info!("Found no stored CommitInfo to recover from");
                (vec![0; num_authorities], GENESIS_COMMIT_INDEX)
            };

        // Read fast sync flag from storage
        let fast_sync_ongoing = store
            .read_fast_sync_ongoing()
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"));

        // Catch up from the commits stored after the last `CommitInfo`. Only their
        // block refs are read, which fast sync stores too.
        if let Some(last_commit) = last_commit.as_ref() {
            let recovery_start = last_schedule_update_index.saturating_add(1);
            store
                .scan_commits((recovery_start..=last_commit.index()).into())
                .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"))
                .iter()
                .for_each(|commit| {
                    for block_ref in commit.block_headers() {
                        last_committed_rounds[block_ref.author] =
                            max(last_committed_rounds[block_ref.author], block_ref.round);
                    }
                });
        }

        info!(
            "DagState initialized: {last_commit:?}; {last_committed_rounds:?}; \
            last_schedule_update_index={last_schedule_update_index}; \
            fast_sync_ongoing={fast_sync_ongoing}"
        );

        let mut state = Self {
            context,
            genesis,
            recent_block_headers: BTreeMap::new(),
            recent_transactions_by_authority: vec![BTreeMap::new(); num_authorities],
            recent_shards_by_authority: vec![BTreeMap::new(); num_authorities],
            recent_headers_refs_by_authority: vec![BTreeSet::new(); num_authorities],
            tx_ref_to_block_digests_by_authority: vec![BTreeMap::new(); num_authorities],
            threshold_clock,
            highest_accepted_round: 0,
            last_commit,
            last_commit_round_advancement_time: None,
            last_committed_rounds,
            last_solid_subdag_base: None, /* Later the commit observer might update
                                           * this value during recovery process. */
            pending_commit_votes: BTreeSet::new(),
            last_known_quorum_commit_index: GENESIS_COMMIT_INDEX,
            transactions_to_write: vec![],
            block_headers_to_write: vec![],
            commits_to_write: vec![],
            voting_block_headers_to_write: vec![],
            fast_sync_ongoing_flag_to_write: None,
            commit_info_to_write: vec![],
            pending_acknowledgments: BTreeSet::new(),
            last_schedule_update_index,
            misbehavior_store,
            store: store.clone(),
            cached_rounds,
            evicted_header_rounds: vec![0; num_authorities],
            evicted_transaction_rounds: vec![0; num_authorities],
            cordial_knowledge_senders: None,
            #[cfg(feature = "dag-visualizer")]
            dag_visualizer_sender: None,
        };

        // Load cached data for each authority from storage
        state.load_cached_data(DataSource::Recover);

        // Restore persisted counts from storage and compute in-memory counts
        // from the block refs already loaded into the cache.
        let recovered_misbehavior_counts = store
            .scan_misbehavior_counts()
            .expect("reading misbehavior counts from storage should not fail");
        state.misbehavior_store.initialize_misbehavior_counts(
            recovered_misbehavior_counts,
            &state.recent_headers_refs_by_authority,
            state.gc_round_for_last_commit(),
            state.threshold_clock_round(),
            &state.context,
        );

        state
    }

    pub fn set_cordial_knowledge_senders(
        &mut self,
        sender: Sender<CordialKnowledgeMessage>,
        eviction_sender: watch::Sender<EvictionRounds>,
    ) {
        self.cordial_knowledge_senders = Some((sender, eviction_sender));
    }

    /// Sets the broadcast sender for DAG visualizer events.
    #[cfg(feature = "dag-visualizer")]
    pub fn set_dag_visualizer_sender(
        &mut self,
        sender: tokio::sync::broadcast::Sender<DagVisualizerEvent>,
    ) {
        if self.context.committee.size() > u8::MAX as usize + 1 {
            warn!(
                "DAG visualizer disabled: authority indices are encoded as u8 but committee \
                 size {} exceeds 256",
                self.context.committee.size()
            );
            return;
        }
        self.dag_visualizer_sender = Some(sender);
    }

    /// Emits a DAG visualizer event if the sender is configured and has
    /// subscribers.
    #[cfg(feature = "dag-visualizer")]
    pub(crate) fn emit_dag_visualizer_event(&self, event: DagVisualizerEvent) {
        if let Some(sender) = &self.dag_visualizer_sender {
            if sender.receiver_count() > 0 {
                let _ = sender.send(event);
            }
        }
    }

    /// Returns true if there are active DAG visualizer subscribers.
    /// Use this to skip expensive event construction when nobody is listening.
    #[cfg(feature = "dag-visualizer")]
    pub(crate) fn has_dag_visualizer_subscribers(&self) -> bool {
        self.dag_visualizer_sender
            .as_ref()
            .is_some_and(|s| s.receiver_count() > 0)
    }

    /// Emits a [`DagVisualizerEvent::LeaderSkipped`] event for the given slot.
    #[cfg(feature = "dag-visualizer")]
    pub(crate) fn emit_leader_skipped_event(&self, slot: Slot) {
        self.emit_dag_visualizer_event(DagVisualizerEvent::LeaderSkipped(slot));
    }

    /// Emits a [`DagVisualizerEvent::LeaderCommitted`] event for the given
    /// leader block reference.
    #[cfg(feature = "dag-visualizer")]
    pub(crate) fn emit_leader_committed_event(&self, leader: &BlockRef) {
        self.emit_dag_visualizer_event(DagVisualizerEvent::LeaderCommitted(*leader));
    }

    /// Sets each authority's evicted rounds and loads the block headers and
    /// transactions above them from storage into the in-memory caches.
    fn load_cached_data(&mut self, data_source: DataSource) {
        let mut block_headers = Vec::new();
        let mut transactions = Vec::new();
        for i in 0..self.context.committee.size() {
            let authority_index = self.context.committee.to_authority_index(i).unwrap();
            // Cut where live header eviction does. The committed round covers
            // fast sync, which stores payloads and commits without their
            // headers.
            let last_header_round = self
                .store
                .read_last_block_header_round(authority_index)
                .expect("Database error")
                .unwrap_or(GENESIS_ROUND);
            let committed_round = self.last_committed_rounds[authority_index];
            let eviction_round = self.eviction_round(max(last_header_round, committed_round));
            self.evicted_header_rounds[authority_index] = eviction_round;
            self.evicted_transaction_rounds[authority_index] = eviction_round;

            let authority_block_headers = self
                .store
                .scan_block_headers_by_author(authority_index, eviction_round + 1)
                .expect("Database error");
            let authority_transactions = self
                .store
                .scan_transactions_by_author(authority_index, eviction_round + 1)
                .expect("Database error");
            info!(
                "Loaded cached data for authority {}: {} block headers, {} transactions",
                authority_index,
                authority_block_headers.len(),
                authority_transactions.len()
            );
            block_headers.extend(authority_block_headers);
            transactions.extend(authority_transactions);
        }

        // Ancestors and acknowledgments are in earlier rounds, so in round order
        // each header is processed after the headers it references.
        block_headers.sort_unstable_by_key(VerifiedBlockHeader::reference);
        for block_header in &block_headers {
            self.update_block_header_metadata(block_header, data_source);
        }
        for txn in &transactions {
            self.update_transaction_metadata(txn, data_source);
        }
    }

    /// Reinitialize DagState after fast sync completes.
    /// This clears in-memory caches and reloads from storage for the
    /// cached_rounds window. Must be called right after block headers have been
    /// stored via accept_block_headers() and flush().
    pub(crate) fn reinitialize(&mut self) {
        let num_authorities = self.context.committee.size();

        info!(
            "Reinitializing DagState with cached_rounds={}, last_committed_rounds={:?}",
            self.cached_rounds, self.last_committed_rounds
        );

        // 1. Clear all in-memory caches
        self.recent_block_headers.clear();
        self.recent_transactions_by_authority = vec![BTreeMap::new(); num_authorities];
        self.recent_shards_by_authority = vec![BTreeMap::new(); num_authorities];
        self.recent_headers_refs_by_authority = vec![BTreeSet::new(); num_authorities];
        self.tx_ref_to_block_digests_by_authority = vec![BTreeMap::new(); num_authorities];
        self.pending_commit_votes.clear();
        self.pending_acknowledgments.clear();

        // 2. Reinitialize threshold_clock with current round
        let current_round = self.threshold_clock.get_round();
        self.threshold_clock = ThresholdClock::new(current_round, self.context.clone());

        // 3. Reload cached data for each authority
        self.load_cached_data(DataSource::FastCommitSyncer);

        info!("DagState reinitialized successfully");
    }

    /// Accepts a block header into DagState and keeps it in memory.
    pub(crate) fn accept_block_header(
        &mut self,
        block_header: VerifiedBlockHeader,
        source: DataSource,
    ) {
        assert_ne!(
            block_header.round(),
            GENESIS_ROUND,
            "Genesis header should not be accepted into DAG."
        );

        let block_ref = block_header.reference();
        if self.contains_block_header(&block_ref) {
            self.context
                .metrics
                .node_metrics
                .core_skipped_headers
                .with_label_values(&[
                    self.context.authority_hostname(block_ref.author),
                    source.as_str(),
                ])
                .inc();
            return;
        }

        let now = self.context.clock.timestamp_utc_ms();
        if block_header.timestamp_ms() > now {
            // blocks can have timestamps in the future, just log it
            trace!(
                "Block header {block_header:?} with timestamp {} is greater than local timestamp {now}.",
                block_header.timestamp_ms(),
            );
        }
        // Record the time drift metric
        let hostname = &self.context.committee.authority(block_ref.author).hostname;
        self.context
            .metrics
            .node_metrics
            .accepted_block_header_time_drift_ms
            .with_label_values(&[hostname])
            .inc_by(block_header.timestamp_ms().saturating_sub(now));

        // TODO: Move this check to core
        // Ensure we don't write multiple blocks per slot for our own index
        if block_ref.author == self.context.own_index {
            let existing_blocks = self.get_recent_block_headers_at_slot(block_ref.into());
            assert!(
                existing_blocks.is_empty(),
                "Block header Rejected! Attempted to add block header {block_header:#?} to own slot where \
                block header(s) {existing_blocks:#?} already exists."
            );
        }
        self.update_block_header_metadata(&block_header, source);
        debug!(
            "block header {} pushed to write to store batch by {}",
            block_header, self.context.own_index
        );

        // Emit DAG visualizer event before moving block_header.
        #[cfg(feature = "dag-visualizer")]
        if self.has_dag_visualizer_subscribers() {
            use std::sync::Arc;
            self.emit_dag_visualizer_event(DagVisualizerEvent::BlockAccepted {
                block_ref,
                timestamp_ms: block_header.timestamp_ms(),
                ancestors: Arc::from(block_header.ancestors()),
                acknowledgments: Arc::from(block_header.acknowledgments()),
            });
        }

        self.block_headers_to_write.push(block_header);
        let author_label = if self.context.own_index == block_ref.author {
            "own"
        } else {
            "others"
        };

        self.context
            .metrics
            .node_metrics
            .accepted_block_headers
            .with_label_values(&[author_label])
            .inc();
    }

    pub(crate) fn add_transactions(
        &mut self,
        transactions: CommitmentVerifiedTransactions,
        source: DataSource,
    ) {
        let transaction_ref = transactions.transaction_ref();
        if self.recent_transactions_by_authority[transaction_ref.author]
            .contains_key(&transaction_ref)
        {
            if transactions.has_transactions() {
                self.context
                    .metrics
                    .node_metrics
                    .core_skipped_transactions
                    .with_label_values(&[
                        self.context.authority_hostname(transaction_ref.author),
                        source.as_str(),
                    ])
                    .inc();
            }
            return;
        }
        self.update_transaction_metadata(&transactions, source);
        self.transactions_to_write.push(transactions);
    }

    pub(crate) fn add_shard(&mut self, shard: VerifiedOwnShard) {
        let transaction_ref = shard.transaction_ref;
        if self.recent_shards_by_authority[transaction_ref.author]
            .insert(transaction_ref, shard.serialized_shard)
            .is_none()
        {
            debug!("Adding shard for transaction ref: {}", transaction_ref);
            if let Some((sender, _)) = &self.cordial_knowledge_senders {
                let cordial_message = CordialKnowledgeMessage::NewShard(transaction_ref);
                if let Err(TrySendError::Closed(_)) = sender.try_send(cordial_message) {
                    warn!("Failed to send cordial knowledge update: channel closed");
                }
            }
        }
    }

    /// Adds voting block headers to be flushed to storage. These are block
    /// headers received during fast sync that contain commit votes used to
    /// certify commits.
    pub(crate) fn add_voting_block_headers(&mut self, headers: Vec<VerifiedBlockHeader>) {
        self.voting_block_headers_to_write.extend(headers);
    }

    pub(crate) fn set_fast_sync_ongoing_flag(&mut self, flag: bool) {
        self.fast_sync_ongoing_flag_to_write = Some(flag);
    }

    pub(crate) fn fast_sync_ongoing(&self) -> bool {
        self.store
            .read_fast_sync_ongoing()
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"))
    }

    /// Returns the leader round of the last solid commit.
    pub(crate) fn last_solid_commit_leader_round(&self) -> Option<Round> {
        self.last_solid_subdag_base.as_ref().map(|s| s.leader.round)
    }

    /// Returns the commit index of the last solid commit.
    /// Used by fast sync to determine the starting point for fetching.
    pub(crate) fn last_solid_commit_index(&self) -> CommitIndex {
        self.last_solid_subdag_base
            .as_ref()
            .map(|s| s.commit_ref.index)
            .unwrap_or(0)
    }

    /// Updates the last solid SubDagBase - the most recent commit where all
    /// transactions are locally available.
    pub(crate) fn update_last_solid_subdag_base(&mut self, subdag_base: SubDagBase) {
        let last_solid_commit_leader_round = subdag_base.leader.round;
        let max_commit_round = self
            .last_committed_rounds
            .iter()
            .max()
            .expect("There should be at least one last committed round");
        debug!(
            "Last solid commit has leader at round {last_solid_commit_leader_round}; last commit has leader at round {max_commit_round}",
        );
        let gap = (*max_commit_round).saturating_sub(last_solid_commit_leader_round);
        self.context
            .metrics
            .node_metrics
            .gap_to_available_commit
            .set(gap as i64);
        self.last_solid_subdag_base = Some(subdag_base);
    }
    pub(crate) fn update_pending_commit_votes(&mut self, solid_commit_refs: Vec<CommitRef>) {
        self.pending_commit_votes.extend(solid_commit_refs);
    }

    /// Updates internal metadata for accepted block header.
    fn update_block_header_metadata(
        &mut self,
        block_header: &VerifiedBlockHeader,
        source: DataSource,
    ) {
        let block_ref = block_header.reference();
        self.recent_block_headers
            .insert(block_ref, block_header.clone());
        self.recent_headers_refs_by_authority[block_ref.author].insert(block_ref);
        let digests = self.tx_ref_to_block_digests_by_authority[block_ref.author]
            .entry((block_ref.round, block_header.transactions_commitment()))
            .or_default();
        if !digests.contains(&block_ref.digest) {
            digests.push(block_ref.digest);
        }
        #[cfg(feature = "dag-visualizer")]
        let clock_before = self.threshold_clock.get_round();
        if self.threshold_clock.add_block_header(block_ref) {
            // Quorum latency is `now - proposal_timestamp`, so it only makes sense
            // for live network ingress. Recovery and commit/fast sync replay stored
            // headers whose old timestamps would record `now - old_proposal_ts`.
            //
            // Also only measure when the local node proposed in the round that just
            // reached quorum, to avoid skewing the metric during idle rounds.
            if source.records_receive_latency() {
                let last_proposed = self.get_last_proposed_block_header();
                if last_proposed.round() == block_ref.round {
                    let quorum_delay_ms = self
                        .context
                        .clock
                        .timestamp_utc_ms()
                        .saturating_sub(last_proposed.timestamp_ms());
                    self.context
                        .metrics
                        .node_metrics
                        .quorum_receive_latency
                        .observe((quorum_delay_ms as f64) / 1000.0);
                }
            }
        }
        #[cfg(feature = "dag-visualizer")]
        {
            let clock_after = self.threshold_clock.get_round();
            if clock_after > clock_before {
                self.emit_dag_visualizer_event(DagVisualizerEvent::RoundAdvanced {
                    round: clock_after,
                });
            }
        }
        self.highest_accepted_round = max(self.highest_accepted_round, block_header.round());
        self.context
            .metrics
            .node_metrics
            .highest_accepted_round
            .set(self.highest_accepted_round as i64);

        let highest_accepted_round_for_author = self.recent_headers_refs_by_authority
            [block_ref.author]
            .last()
            .map(|block_ref| block_ref.round)
            .expect("There should be by now at least one block ref");
        let hostname = &self.context.committee.authority(block_ref.author).hostname;
        self.context
            .metrics
            .node_metrics
            .highest_accepted_authority_round
            .with_label_values(&[hostname])
            .set(highest_accepted_round_for_author as i64);
        self.context
            .metrics
            .node_metrics
            .accepted_block_headers_source
            .with_label_values(&[source.as_str(), hostname])
            .inc();
        let clock_round = self.threshold_clock_round();
        let clock_round_gap = clock_round.saturating_sub(block_ref.round);
        self.context
            .metrics
            .node_metrics
            .accepted_block_headers_round_gap
            .with_label_values(&[source.as_str()])
            .observe(clock_round_gap as f64);
        if source != DataSource::CommitSyncer && source != DataSource::Recover {
            if let Some((sender, _)) = &self.cordial_knowledge_senders {
                // Fetch transaction commitments for all acknowledged blocks in batch
                let acknowledgments = block_header.acknowledgments();
                let ack_transactions_commitments =
                    self.get_transactions_commitments_batch(acknowledgments);

                let cordial_message = CordialKnowledgeMessage::NewHeader {
                    header: block_header.clone(),
                    ack_transactions_commitments,
                };
                if let Err(TrySendError::Closed(_)) = sender.try_send(cordial_message) {
                    warn!("Failed to send cordial knowledge update: channel closed");
                }
            }
        }
    }

    fn update_transaction_metadata(
        &mut self,
        transactions: &CommitmentVerifiedTransactions,
        source: DataSource,
    ) {
        let transaction_ref = transactions.transaction_ref();
        self.recent_transactions_by_authority[transaction_ref.author]
            .insert(transaction_ref, transactions.clone());
        tracing::debug!("Adding transactions for {transaction_ref}");

        // Handle pending acknowledgments for recent blocks
        let has_transactions = transactions.has_transactions();
        let block_digest = transactions.block_ref().map(|br| br.digest);
        let clock_round = self.threshold_clock_round();
        let min_round: Round = clock_round.saturating_sub(self.context.protocol_config.gc_depth());

        let hostname = self
            .context
            .committee
            .authority(transaction_ref.author)
            .hostname
            .as_str();
        let clock_round_gap = clock_round.saturating_sub(transaction_ref.round);

        if has_transactions {
            // Record metrics
            self.context
                .metrics
                .node_metrics
                .accepted_transactions_source
                .with_label_values(&[source.as_str(), hostname])
                .inc();
            self.context
                .metrics
                .node_metrics
                .accepted_transactions_round_gap
                .with_label_values(&[source.as_str()])
                .observe(clock_round_gap as f64);
            if transaction_ref.round >= min_round
                && source != DataSource::FastCommitSyncer
                && source != DataSource::CommitSyncer
                && source != DataSource::Recover
            {
                self.add_pending_acknowledgment(transaction_ref, block_digest, source);
            }
        } else {
            self.context
                .metrics
                .node_metrics
                .skipped_empty_transaction_acknowledgments
                .with_label_values(&[hostname])
                .inc()
        }
    }

    /// Finds a genesis block matching the given TransactionRef. Uses a range
    /// query on (round, author) with transactions_commitment filtering.
    fn get_genesis_block(&self, tx_ref: &TransactionRef) -> Option<&VerifiedBlock> {
        let author = tx_ref.author;
        let round = tx_ref.round;
        let min_ref = BlockRef {
            round,
            author,
            digest: BlockHeaderDigest::MIN,
        };
        let max_ref = BlockRef {
            round,
            author,
            digest: BlockHeaderDigest::MAX,
        };

        let matching: Vec<_> = self
            .genesis
            .range(min_ref..=max_ref)
            .filter(|(_, block)| block.transactions_commitment() == tx_ref.transactions_commitment)
            .collect();

        match matching.len() {
            1 => Some(matching[0].1),
            0 => None,
            n => {
                error!(
                    "Found {} genesis items matching slot ({}, {}) and transactions_commitment, expected 1 or 0",
                    n, round, author
                );
                None
            }
        }
    }

    /// Accepts block headers into DagState and keeps it in memory.
    pub(crate) fn accept_block_headers(
        &mut self,
        block_headers: Vec<VerifiedBlockHeader>,
        source: DataSource,
    ) {
        debug!(
            "Accepting block headers: {}",
            block_headers
                .iter()
                .map(|b| b.reference().to_string())
                .join(",")
        );
        for block_header in block_headers {
            self.accept_block_header(block_header, source);
        }
    }

    /// Gets transactions by checking cached recent transactions in memory, then
    /// storage. An element is None when the corresponding transaction is not
    /// found.
    pub(crate) fn get_verified_transactions(
        &self,
        transactions_refs: &[TransactionRef],
    ) -> Vec<Option<CommitmentVerifiedTransactions>> {
        self.try_get_verified_transactions(transactions_refs)
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"))
    }

    /// Returns verified transactions held by the DAG state, reading the store
    /// only for those at or below the evicted transaction round of their
    /// author.
    ///
    /// # Errors
    /// Returns a storage error when persisted transactions cannot be read.
    pub(crate) fn try_get_verified_transactions(
        &self,
        transactions_refs: &[TransactionRef],
    ) -> ConsensusResult<Vec<Option<CommitmentVerifiedTransactions>>> {
        let mut transactions = vec![None; transactions_refs.len()];
        let mut missing = Vec::new();

        for (index, transactions_ref) in transactions_refs.iter().enumerate() {
            if transactions_ref.round == GENESIS_ROUND {
                if let Some(genesis_block) = self.get_genesis_block(transactions_ref) {
                    transactions[index] = Some(genesis_block.verified_transactions.clone());
                }
                continue;
            }
            if let Some(transaction) =
                self.recent_transactions_by_authority[transactions_ref.author].get(transactions_ref)
            {
                transactions[index] = Some(transaction.clone());
                continue;
            }
            if let Some(empty) = self.context.empty_transactions_for_ref(*transactions_ref) {
                transactions[index] = Some(empty);
                continue;
            }
            if transactions_ref.round <= self.evicted_transaction_rounds[transactions_ref.author] {
                missing.push((index, transactions_ref));
            }
        }

        if missing.is_empty() {
            return Ok(transactions);
        }

        let missing_refs = missing
            .iter()
            .map(|(_, block_ref)| **block_ref)
            .collect::<Vec<_>>();
        let store_results = self.store.read_verified_transactions(&missing_refs)?;
        self.context
            .metrics
            .node_metrics
            .dag_state_store_read_count
            .with_label_values(&["get_verified_transactions"])
            .inc();

        for ((index, _), result) in missing.into_iter().zip(store_results) {
            transactions[index] = result;
        }

        Ok(transactions)
    }

    /// Gets a block header by checking cached recent blocks then storage.
    /// Returns None when the block is not found.
    pub(crate) fn get_verified_block_header(
        &self,
        reference: &BlockRef,
    ) -> Option<VerifiedBlockHeader> {
        self.get_verified_block_headers(&[*reference])
            .pop()
            .expect("Exactly one element should be returned")
    }

    /// Checks if verified block headers exist for the given transaction refs,
    /// reading the store only for headers the DAG state lacks at or below the
    /// evicted header round of their author.
    pub(crate) fn contains_verified_block_headers_for_transaction_refs(
        &self,
        tx_refs: &[TransactionRef],
    ) -> Vec<bool> {
        let mut results = vec![false; tx_refs.len()];

        for (index, tx_ref) in tx_refs.iter().enumerate() {
            let round = tx_ref.round;

            // Check genesis blocks
            if round == GENESIS_ROUND {
                results[index] = self.get_genesis_block(tx_ref).is_some();
                continue;
            }

            // Check recent block headers. We are guaranteed to have the block
            // digest in tx_ref_to_block_digests_by_authority if the header is
            // still in recent_block_headers, because both are inserted together
            // and headers are evicted first.
            results[index] = self
                .resolve_block_refs(tx_ref)
                .iter()
                .any(|block_ref| self.recent_block_headers.contains_key(block_ref));
        }

        let missing: Vec<(usize, TransactionRef)> = tx_refs
            .iter()
            .enumerate()
            .filter(|(i, tx_ref)| {
                !results[*i] && tx_ref.round <= self.evicted_header_rounds[tx_ref.author]
            })
            .map(|(i, tx)| (i, *tx))
            .collect();

        if !missing.is_empty() {
            // Every resolved ref belongs to a stored header: an accepted header
            // leaves memory only after `flush` has written it.
            let missing_tx_refs: Vec<_> = missing.iter().map(|(_, tx_ref)| *tx_ref).collect();
            let resolved = self.resolve_block_refs_with_store(&missing_tx_refs);
            for ((idx, _), block_refs) in missing.iter().zip(resolved) {
                results[*idx] = !block_refs.is_empty();
            }
        }

        results
    }

    /// Gets verified block headers held by the DAG state, reading the store
    /// only for those at or below the evicted header round of their author. An
    /// element is None when the corresponding block header is not found.
    pub(crate) fn get_verified_block_headers(
        &self,
        block_refs: &[BlockRef],
    ) -> Vec<Option<VerifiedBlockHeader>> {
        let mut block_headers: Vec<Option<VerifiedBlockHeader>> = vec![None; block_refs.len()];
        let mut missing_headers = Vec::new();
        for (index, block_ref) in block_refs.iter().enumerate() {
            if block_ref.round == GENESIS_ROUND {
                // Allow the caller to handle the invalid genesis ancestor error.
                if let Some(block) = self.genesis.get(block_ref) {
                    block_headers[index] = Some((**block).clone());
                }
                continue;
            }
            if let Some(block_header) = self.recent_block_headers.get(block_ref) {
                block_headers[index] = Some(block_header.clone());
                continue;
            }
            if block_ref.round <= self.evicted_header_rounds[block_ref.author] {
                missing_headers.push((index, block_ref));
            }
        }

        if missing_headers.is_empty() {
            return block_headers;
        }

        let missing_refs = missing_headers
            .iter()
            .map(|(_, block_ref)| **block_ref)
            .collect::<Vec<_>>();
        let store_results = self
            .store
            .read_verified_block_headers(&missing_refs)
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"));

        self.context
            .metrics
            .node_metrics
            .dag_state_store_read_count
            .with_label_values(&["get_verified_block_headers"])
            .inc();

        for ((index, _), result) in missing_headers.into_iter().zip(store_results) {
            block_headers[index] = result;
        }

        block_headers
    }

    /// Gets transaction commitments for a batch of block references from the
    /// headers held by the DAG state, reading the store only for headers at or
    /// below the evicted header round of their author. An element is None when
    /// the block header is not found or is a genesis header.
    pub(crate) fn get_transactions_commitments_batch(
        &self,
        block_refs: &[BlockRef],
    ) -> Vec<Option<TransactionsCommitment>> {
        let mut commitments: Vec<Option<TransactionsCommitment>> = vec![None; block_refs.len()];
        let mut missing_headers = Vec::new();

        for (index, block_ref) in block_refs.iter().enumerate() {
            if block_ref.round == GENESIS_ROUND {
                // Genesis blocks don't have meaningful transaction commitments, skip them
                continue;
            }
            if let Some(block_header) = self.recent_block_headers.get(block_ref) {
                commitments[index] = Some(block_header.transactions_commitment());
                continue;
            }
            if block_ref.round <= self.evicted_header_rounds[block_ref.author] {
                missing_headers.push((index, block_ref));
            }
        }

        if missing_headers.is_empty() {
            return commitments;
        }

        let missing_refs = missing_headers
            .iter()
            .map(|(_, block_ref)| **block_ref)
            .collect::<Vec<_>>();
        let store_results = self
            .store
            .read_verified_block_headers(&missing_refs)
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"));

        for ((index, _), result) in missing_headers.into_iter().zip(store_results) {
            if let Some(header) = result {
                commitments[index] = Some(header.transactions_commitment());
            }
        }
        commitments
    }

    /// Gets block headers by checking genesis and then cached recent block
    /// headers in memory. Storage is not checked in this method. An element
    /// is None when the corresponding block header is not found.
    pub(crate) fn get_cached_block_headers(
        &self,
        block_refs: &[BlockRef],
    ) -> Vec<Option<VerifiedBlockHeader>> {
        let mut block_headers: Vec<Option<VerifiedBlockHeader>> = vec![None; block_refs.len()];
        for (index, block_ref) in block_refs.iter().enumerate() {
            if block_ref.round == GENESIS_ROUND {
                // Allow the caller to handle the invalid genesis ancestor error.
                if let Some(block) = self.genesis.get(block_ref) {
                    block_headers[index] = Some(block.verified_block_header.clone());
                }
                continue;
            }
            if let Some(block) = self.recent_block_headers.get(block_ref) {
                block_headers[index] = Some(block.clone());
                continue;
            }
        }

        block_headers
    }

    /// Resolves a `TransactionRef` to the `BlockRef` of every accepted header
    /// carrying it; more than one header can share a `TransactionRef`.
    pub(crate) fn resolve_block_refs(&self, tx_ref: &TransactionRef) -> Vec<BlockRef> {
        let Some(digests) = self.tx_ref_to_block_digests_by_authority[tx_ref.author]
            .get(&(tx_ref.round, tx_ref.transactions_commitment))
        else {
            return Vec::new();
        };
        digests
            .iter()
            .map(|&digest| BlockRef::new(tx_ref.round, tx_ref.author, digest))
            .collect()
    }

    /// Like `resolve_block_refs` for each of `tx_refs`, but also finds the
    /// headers in the store at or below the evicted transaction round of the
    /// author, where the in-memory lookup can miss them, such as after a
    /// restart. The store is read with one scan per author and one batched
    /// header read. A store error is logged and finds nothing there.
    pub(crate) fn resolve_block_refs_with_store(
        &self,
        tx_refs: &[TransactionRef],
    ) -> Vec<Vec<BlockRef>> {
        let mut resolved: Vec<_> = tx_refs
            .iter()
            .map(|tx_ref| self.resolve_block_refs(tx_ref))
            .collect();
        let mut rounds_by_author: BTreeMap<AuthorityIndex, BTreeSet<Round>> = BTreeMap::new();
        for (tx_ref, block_refs) in tx_refs.iter().zip(&resolved) {
            if block_refs.is_empty()
                && tx_ref.round <= self.evicted_transaction_rounds[tx_ref.author]
            {
                rounds_by_author
                    .entry(tx_ref.author)
                    .or_default()
                    .insert(tx_ref.round);
            }
        }
        if rounds_by_author.is_empty() {
            return resolved;
        }

        self.context
            .metrics
            .node_metrics
            .dag_state_store_read_count
            .with_label_values(&["resolve_block_refs_with_store"])
            .inc();
        let headers = rounds_by_author
            .iter()
            .filter_map(|(&author, rounds)| {
                let scanned_rounds = *rounds.first()?..=*rounds.last()?;
                Some(
                    self.store
                        .scan_block_references_by_author_in_rounds(author, scanned_rounds)
                        .map(|block_refs| {
                            block_refs
                                .into_iter()
                                .filter(|block_ref| rounds.contains(&block_ref.round))
                                .collect::<Vec<_>>()
                        }),
                )
            })
            .collect::<ConsensusResult<Vec<_>>>()
            .and_then(|block_refs| self.store.read_verified_block_headers(&block_refs.concat()));
        let headers = match headers {
            Ok(headers) => headers,
            Err(e) => {
                warn!("Failed to read the block headers of evicted payloads: {e:?}");
                return resolved;
            }
        };

        let mut stored_block_refs: BTreeMap<TransactionRef, Vec<BlockRef>> = BTreeMap::new();
        for header in headers.into_iter().flatten() {
            stored_block_refs
                .entry(header.transaction_ref())
                .or_default()
                .push(header.reference());
        }
        for (tx_ref, block_refs) in tx_refs.iter().zip(&mut resolved) {
            if block_refs.is_empty() {
                if let Some(stored) = stored_block_refs.get(tx_ref) {
                    block_refs.clone_from(stored);
                }
            }
        }
        resolved
    }

    /// Gets cached block headers for a list of TransactionRefs by first looking
    /// up the block digests from the in-memory tx_ref_to_block_digests map,
    /// then fetching a cached block header.
    pub(crate) fn get_cached_block_headers_for_transaction_refs(
        &self,
        tx_refs: &[TransactionRef],
    ) -> Vec<Option<VerifiedBlockHeader>> {
        let mut block_headers: Vec<Option<VerifiedBlockHeader>> = vec![None; tx_refs.len()];
        for (index, tx_ref) in tx_refs.iter().enumerate() {
            if tx_ref.round == GENESIS_ROUND {
                if let Some(block) = self.get_genesis_block(tx_ref) {
                    block_headers[index] = Some(block.verified_block_header.clone());
                }
                continue;
            }
            block_headers[index] = self
                .resolve_block_refs(tx_ref)
                .into_iter()
                .max()
                .and_then(|block_ref| self.recent_block_headers.get(&block_ref))
                .cloned();
        }
        block_headers
    }

    /// Gets shards by checking cached recent shards in memory.
    pub(crate) fn get_cached_shards(&self, tx_refs: &[TransactionRef]) -> Vec<Option<Bytes>> {
        let mut shards: Vec<Option<Bytes>> = vec![None; tx_refs.len()];
        for (index, tx_ref) in tx_refs.iter().enumerate() {
            if let Some(shard) = self.recent_shards_by_authority[tx_ref.author].get(tx_ref) {
                shards[index] = Some(shard.clone());
            }
        }
        shards
    }

    /// Returns headers from `recent_block_headers` at `slot`.
    pub(crate) fn get_recent_block_headers_at_slot(&self, slot: Slot) -> Vec<VerifiedBlockHeader> {
        let mut block_headers = vec![];
        for (_block_ref, block_header) in self.recent_block_headers.range((
            Included(BlockRef::new(
                slot.round,
                slot.authority,
                BlockHeaderDigest::MIN,
            )),
            Included(BlockRef::new(
                slot.round,
                slot.authority,
                BlockHeaderDigest::MAX,
            )),
        )) {
            block_headers.push(block_header.clone())
        }
        block_headers
    }

    /// Same as `get_recent_block_headers_at_slot` but asserts the slot is
    /// strictly above last committed round. The caller, e.g. committer, must
    /// ensure that the invariant holds.
    pub(crate) fn get_block_headers_at_slot_above_last_commit(
        &self,
        slot: Slot,
    ) -> Vec<VerifiedBlockHeader> {
        assert!(
            slot.round > self.last_commit_round(),
            "slot {slot:?} must be above last commit round {}",
            self.last_commit_round()
        );
        self.get_recent_block_headers_at_slot(slot)
    }

    /// Whether an accepted header exists at `block_ref`'s slot with a digest
    /// different from `block_ref`'s — i.e. an equivocation for that slot.
    pub(crate) fn contains_other_block_header_at_slot(&self, block_ref: &BlockRef) -> bool {
        self.recent_headers_refs_by_authority[block_ref.author]
            .range((
                Included(BlockRef::new(
                    block_ref.round,
                    block_ref.author,
                    BlockHeaderDigest::MIN,
                )),
                Included(BlockRef::new(
                    block_ref.round,
                    block_ref.author,
                    BlockHeaderDigest::MAX,
                )),
            ))
            .any(|existing| existing != block_ref)
    }

    /// Returns headers from `recent_block_headers` at `round`. The caller must
    /// pass `round > last_commit_round()` so the lookup stays inside the
    /// not-yet-committed portion of the DAG.
    pub(crate) fn get_block_headers_at_round_above_last_commit(
        &self,
        round: Round,
    ) -> Vec<VerifiedBlockHeader> {
        assert!(
            round > self.last_commit_round(),
            "round {round} must be above last commit round {}",
            self.last_commit_round()
        );

        let mut block_headers = vec![];
        for (_block_ref, block_header) in self.recent_block_headers.range((
            Included(BlockRef::new(
                round,
                AuthorityIndex::ZERO,
                BlockHeaderDigest::MIN,
            )),
            Excluded(BlockRef::new(
                round + 1,
                AuthorityIndex::ZERO,
                BlockHeaderDigest::MIN,
            )),
        )) {
            block_headers.push(block_header.clone())
        }
        block_headers
    }

    /// Returns block headers at exactly `earlier_round` that are reachable
    /// from `later_block` through ancestor links (transitive closure stopped
    /// at the target round). The caller must ensure that the earlier round is
    /// strictly above last committed round.
    pub(crate) fn reachable_headers_at_round_above_last_commit(
        &self,
        later_block: &VerifiedBlockHeader,
        earlier_round: Round,
    ) -> Vec<VerifiedBlockHeader> {
        // Ancestors below the target round need not be present in the DAG.
        let mut reachable: BTreeSet<BlockRef> = later_block
            .ancestors()
            .iter()
            .filter(|ancestor| ancestor.round >= earlier_round)
            .cloned()
            .collect();
        while !reachable.is_empty() {
            let round = reachable.last().unwrap().round;
            // Stop after finishing traversal for ancestors above earlier_round.
            if round <= earlier_round {
                break;
            }
            let block_ref = reachable.pop_last().unwrap();
            let Some(block) = self.get_verified_block_header(&block_ref) else {
                panic!("Block Header {block_ref:?} should exist in DAG!");
            };
            reachable.extend(
                block
                    .ancestors()
                    .iter()
                    .filter(|ancestor| ancestor.round >= earlier_round)
                    .cloned(),
            );
        }
        let block_headers =
            self.get_verified_block_headers(&reachable.iter().cloned().collect::<Vec<_>>());
        block_headers
            .into_iter()
            .map(|opt| opt.unwrap_or_else(|| panic!("Block should exist in DAG!")))
            .collect()
    }

    /// Gets the last proposed (non-genesis) block from this authority.
    /// NOTE: the method will not panic if transactions or headers are not found
    /// in DAG State for the most recent header, as that could happen for
    /// instance when own header is synced and the node is restarted.
    pub(crate) fn get_last_own_non_genesis_block(&self) -> Option<VerifiedBlock> {
        if let Some(last) = self.recent_headers_refs_by_authority[self.context.own_index].last() {
            if last.round > GENESIS_ROUND {
                let last_header_opt = self.recent_block_headers.get(last);
                if let Some(last_header) = last_header_opt {
                    let transaction_ref = TransactionRef {
                        round: last.round,
                        author: last.author,
                        transactions_commitment: last_header.transactions_commitment(),
                    };

                    if let Some(last_transactions) =
                        self.recent_transactions_by_authority[last.author].get(&transaction_ref)
                    {
                        return Some(VerifiedBlock::new(
                            last_header.clone(),
                            last_transactions.clone(),
                        ));
                    }
                }
            }
        }
        None
    }

    /// Gets the last proposed block header from this authority.
    /// If no block is proposed yet, returns the genesis block header.
    pub(crate) fn get_last_proposed_block_header(&self) -> VerifiedBlockHeader {
        self.get_last_block_header_for_authority(self.context.own_index)
    }

    /// Retrieves the last accepted block from the specified `authority`. If no
    /// block is found in cache then the genesis block is returned as no other
    /// block has been received from that authority.
    pub(crate) fn get_last_block_header_for_authority(
        &self,
        authority: AuthorityIndex,
    ) -> VerifiedBlockHeader {
        if let Some(last) = self.recent_headers_refs_by_authority[authority].last() {
            return self
                .recent_block_headers
                .get(last)
                .expect("Block header should be found in recent block headers")
                .clone();
        }

        // if none exists, then fallback to genesis
        let (_, genesis_block) = self
            .genesis
            .iter()
            .find(|(block_ref, _)| block_ref.author == authority)
            .expect("Genesis should be found for authority {authority_index}");
        genesis_block.verified_block_header.clone()
    }

    /// Returns own cached recent blocks.
    /// Blocks returned are limited to round >= `start`, and cached.
    /// NOTE: the method is soft in the sense that the if transactions are not
    /// found for a given block header, that block is not included in the return
    /// result
    pub(crate) fn get_own_cached_blocks(&self, start: Round) -> Vec<VerifiedBlock> {
        let authority = self.context.own_index;
        let mut blocks = vec![];
        for block_ref in self.recent_headers_refs_by_authority[authority].range((
            Included(BlockRef::new(start, authority, BlockHeaderDigest::MIN)),
            Unbounded,
        )) {
            let header_opt = self.recent_block_headers.get(block_ref);
            let mut block_constructed = false;
            if let Some(header) = header_opt {
                let transaction_ref = TransactionRef {
                    round: block_ref.round,
                    author: block_ref.author,
                    transactions_commitment: header.transactions_commitment(),
                };
                let transactions_opt =
                    self.recent_transactions_by_authority[block_ref.author].get(&transaction_ref);
                if let Some(transactions) = transactions_opt {
                    blocks.push(VerifiedBlock::new(header.clone(), transactions.clone()));
                    block_constructed = true;
                }
            }
            if !block_constructed {
                warn!("Block header or transactions missing for block ref: {block_ref}");
            }
        }
        blocks
    }

    /// Returns cached recent block headers from the specified authority.
    /// Block headers returned are limited to round >= `start`, and cached.
    /// NOTE: caller should not assume returned block headers are always
    /// chained.
    pub(crate) fn get_cached_block_headers_since_round(
        &self,
        authority: AuthorityIndex,
        start: Round,
    ) -> Vec<VerifiedBlockHeader> {
        self.get_cached_block_headers_in_range(authority, start, Round::MAX, usize::MAX)
    }

    /// Returns cached block headers from the specified authority within a given
    /// round range. Block headers returned are limited to `start_round` <=
    /// round < `end_round`, up to `limit` entries. NOTE: Only cached block
    /// headers are returned; storage is not checked.
    pub(crate) fn get_cached_block_headers_in_range(
        &self,
        authority: AuthorityIndex,
        start_round: Round,
        end_round: Round,
        limit: usize,
    ) -> Vec<VerifiedBlockHeader> {
        if start_round >= end_round || limit == 0 {
            return vec![];
        }

        let mut block_headers = vec![];
        for block_ref in self.recent_headers_refs_by_authority[authority].range((
            Included(BlockRef::new(
                start_round,
                authority,
                BlockHeaderDigest::MIN,
            )),
            Excluded(BlockRef::new(
                end_round,
                AuthorityIndex::MIN,
                BlockHeaderDigest::MIN,
            )),
        )) {
            let block_header = self
                .recent_block_headers
                .get(block_ref)
                .expect("Block header should exist in recent block headers");
            block_headers.push(block_header.clone());
            if block_headers.len() >= limit {
                break;
            }
        }
        block_headers
    }

    /// Returns cached block headers from the specified authority within a given
    /// round range, at most one per round: where the authority has several
    /// headers in a round, the one with the lowest digest. Block headers
    /// returned are limited to `start_round` <= round < `end_round`, up to
    /// `limit` entries. NOTE: Only cached block headers are returned; storage
    /// is not checked.
    pub(crate) fn get_cached_block_headers_in_range_one_per_round(
        &self,
        authority: AuthorityIndex,
        start_round: Round,
        end_round: Round,
        limit: usize,
    ) -> Vec<VerifiedBlockHeader> {
        if start_round >= end_round || limit == 0 {
            return vec![];
        }

        let mut block_headers: Vec<VerifiedBlockHeader> = vec![];
        for block_ref in self.recent_headers_refs_by_authority[authority].range((
            Included(BlockRef::new(
                start_round,
                authority,
                BlockHeaderDigest::MIN,
            )),
            Excluded(BlockRef::new(
                end_round,
                AuthorityIndex::MIN,
                BlockHeaderDigest::MIN,
            )),
        )) {
            if block_headers
                .last()
                .is_some_and(|last| last.round() == block_ref.round)
            {
                continue;
            }
            let block_header = self
                .recent_block_headers
                .get(block_ref)
                .expect("Block header should exist in recent block headers");
            block_headers.push(block_header.clone());
            if block_headers.len() >= limit {
                break;
            }
        }
        block_headers
    }

    // Retrieves the cached block header within the range [start_round, end_round)
    // from a given authority. NOTE: end_round must be greater than
    // GENESIS_ROUND.
    #[cfg(test)]
    pub(crate) fn get_last_cached_block_header_in_range(
        &self,
        authority: AuthorityIndex,
        start_round: Round,
        end_round: Round,
    ) -> Option<VerifiedBlockHeader> {
        if start_round >= end_round {
            return None;
        }

        let block_ref = self.recent_headers_refs_by_authority[authority]
            .range((
                Included(BlockRef::new(
                    start_round,
                    authority,
                    BlockHeaderDigest::MIN,
                )),
                Excluded(BlockRef::new(
                    end_round,
                    AuthorityIndex::MIN,
                    BlockHeaderDigest::MIN,
                )),
            ))
            .last()?;

        self.recent_block_headers.get(block_ref).cloned()
    }

    /// Returns the last block proposed per authority with `evicted round <
    /// round < end_round`. The method is guaranteed to return results only
    /// when the `end_round` is not earlier of the available cached data for
    /// each authority (evicted round + 1), otherwise the method will panic.
    /// It's the caller's responsibility to ensure that is not requesting for
    /// earlier rounds. In case of equivocation for an authority's last
    /// slot, one block will be returned (the last in order) and for other
    /// equivocating blocks block references will be returned.
    pub(crate) fn get_last_cached_block_header_per_authority(
        &self,
        end_round: Round,
    ) -> Vec<(VerifiedBlockHeader, Vec<BlockRef>)> {
        // Initialize with the genesis blocks as fallback
        let mut block_headers = self
            .genesis
            .values()
            .map(|b| (**b).clone())
            .collect::<Vec<VerifiedBlockHeader>>();
        let mut equivocating_blocks = vec![vec![]; self.context.committee.size()];

        if end_round == GENESIS_ROUND {
            panic!(
                "Attempted to retrieve blocks earlier than the genesis round which is not possible"
            );
        }

        if end_round == GENESIS_ROUND + 1 {
            return block_headers.into_iter().map(|b| (b, vec![])).collect();
        }

        for (authority_index, block_refs) in
            self.recent_headers_refs_by_authority.iter().enumerate()
        {
            let authority_index = self
                .context
                .committee
                .to_authority_index(authority_index)
                .unwrap();

            let last_evicted_round = self.evicted_header_rounds[authority_index];
            if end_round.saturating_sub(1) <= last_evicted_round {
                panic!(
                    "Attempted to request for blocks of rounds < {end_round}, when the last evicted round is {last_evicted_round} for authority {authority_index}",
                );
            }

            let block_ref_iter = block_refs
                .range((
                    Included(BlockRef::new(
                        last_evicted_round + 1,
                        authority_index,
                        BlockHeaderDigest::MIN,
                    )),
                    Excluded(BlockRef::new(
                        end_round,
                        authority_index,
                        BlockHeaderDigest::MIN,
                    )),
                ))
                .rev();

            let mut last_round = 0;
            for block_ref in block_ref_iter {
                if last_round == 0 {
                    last_round = block_ref.round;
                    let block_header = self
                        .recent_block_headers
                        .get(block_ref)
                        .expect("Block header should exist in recent block headers");
                    block_headers[authority_index] = block_header.clone();
                    continue;
                }
                if block_ref.round < last_round {
                    break;
                }
                equivocating_blocks[authority_index].push(*block_ref);
            }
        }

        block_headers.into_iter().zip(equivocating_blocks).collect()
    }

    /// Returns the cached block header at the given slot, or `None` if no
    /// such block is cached (including when the slot is older than the
    /// authority's last evicted round). If multiple equivocating blocks
    /// exist at the same slot, returns the one with the largest
    /// `BlockHeaderDigest` — matching the selection rule used by
    /// `get_last_cached_block_header_per_authority`.
    pub(crate) fn get_cached_block_header_at_slot(
        &self,
        slot: Slot,
    ) -> Option<VerifiedBlockHeader> {
        if slot.round == GENESIS_ROUND {
            return self
                .genesis
                .iter()
                .find(|(k, _)| k.author == slot.authority)
                .map(|(_, b)| (**b).clone());
        }

        if slot.round <= self.evicted_header_rounds[slot.authority] {
            return None;
        }

        self.recent_headers_refs_by_authority[slot.authority]
            .range((
                Included(BlockRef::new(
                    slot.round,
                    slot.authority,
                    BlockHeaderDigest::MIN,
                )),
                Included(BlockRef::new(
                    slot.round,
                    slot.authority,
                    BlockHeaderDigest::MAX,
                )),
            ))
            .next_back()
            .and_then(|block_ref| self.recent_block_headers.get(block_ref).cloned())
    }

    /// Checks whether this node has each block header, reading the store only
    /// for those the DAG state lacks at or below the evicted header round of
    /// their author.
    pub(crate) fn contains_block_headers(&self, block_refs: Vec<BlockRef>) -> Vec<bool> {
        let mut exist = vec![false; block_refs.len()];
        let mut missing = Vec::new();

        for (index, block_ref) in block_refs.into_iter().enumerate() {
            if self.recent_headers_refs_by_authority[block_ref.author].contains(&block_ref)
                || self.genesis.contains_key(&block_ref)
            {
                exist[index] = true;
            } else if block_ref.round <= self.evicted_header_rounds[block_ref.author] {
                missing.push((index, block_ref));
            }
        }

        if missing.is_empty() {
            return exist;
        }

        let missing_refs = missing
            .iter()
            .map(|(_, block_ref)| *block_ref)
            .collect::<Vec<_>>();
        let store_results = self
            .store
            .contains_block_headers(&missing_refs)
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"));
        self.context
            .metrics
            .node_metrics
            .dag_state_store_read_count
            .with_label_values(&["contains_block_headers"])
            .inc();

        for ((index, _), result) in missing.into_iter().zip(store_results) {
            exist[index] = result;
        }

        exist
    }

    pub(crate) fn contains_block_header(&self, block_ref: &BlockRef) -> bool {
        let blocks = self.contains_block_headers(vec![*block_ref]);
        blocks.first().cloned().unwrap()
    }

    /// Checks whether this node has each payload, reading the store only for
    /// those the DAG state lacks at or below the evicted transaction round of
    /// their author.
    pub(crate) fn contains_transactions(&self, transaction_refs: Vec<TransactionRef>) -> Vec<bool> {
        let mut exist = vec![false; transaction_refs.len()];
        let mut missing = Vec::new();

        for (index, tx_ref) in transaction_refs.into_iter().enumerate() {
            if self.contains_cached_transactions(tx_ref) {
                exist[index] = true;
            } else if tx_ref.round != GENESIS_ROUND
                && tx_ref.round <= self.evicted_transaction_rounds[tx_ref.author]
            {
                missing.push((index, tx_ref));
            }
        }

        if missing.is_empty() {
            return exist;
        }

        let missing_refs = missing
            .iter()
            .map(|(_, block_ref)| *block_ref)
            .collect::<Vec<_>>();
        let store_results = self
            .store
            .contains_transactions(&missing_refs)
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"));
        self.context
            .metrics
            .node_metrics
            .dag_state_store_read_count
            .with_label_values(&["contains_transactions"])
            .inc();

        for ((index, _), result) in missing.into_iter().zip(store_results) {
            exist[index] = result;
        }

        exist
    }

    pub(crate) fn threshold_clock_round(&self) -> Round {
        self.threshold_clock.get_round()
    }

    pub(crate) fn threshold_clock_quorum_ts(&self) -> Instant {
        self.threshold_clock.get_quorum_ts()
    }

    pub(crate) fn highest_accepted_round(&self) -> Round {
        self.highest_accepted_round
    }

    /// Highest round a header from a far-future-bounded source may have, given
    /// the current accepted frontier, to still be close enough to ever connect.
    pub(crate) fn far_future_round_ceiling(&self) -> Round {
        self.context
            .parameters
            .far_future_round_ceiling(self.highest_accepted_round())
    }

    /// Highest round where a block is committed, which is last commit's leader
    /// round.
    pub(crate) fn last_commit_round(&self) -> Round {
        match &self.last_commit {
            Some(commit) => commit.leader().round,
            None => 0,
        }
    }

    // Buffers a new commit in memory and updates last committed rounds.
    // REQUIRED: must not skip over any commit index.
    pub(crate) fn add_commit(&mut self, commit: TrustedCommit) {
        let time_diff = if let Some(last_commit) = &self.last_commit {
            if commit.index() <= last_commit.index() {
                debug!(
                    "New commit index {} <= last commit index {}!",
                    commit.index(),
                    last_commit.index()
                );
                return;
            }
            assert_eq!(commit.index(), last_commit.index() + 1);

            if commit.timestamp_ms() < last_commit.timestamp_ms() {
                panic!(
                    "Commit timestamps do not monotonically increment, prev commit {last_commit:?}, new commit {commit:?}"
                );
            }
            commit
                .timestamp_ms()
                .saturating_sub(last_commit.timestamp_ms())
        } else {
            assert_eq!(commit.index(), 1);
            0
        };

        self.context
            .metrics
            .node_metrics
            .last_commit_time_diff
            .observe(time_diff as f64);

        // Ensure that commit rounds are strictly increasing
        assert!(
            self.last_commit
                .as_ref()
                .is_none_or(|prev| prev.round() < commit.round()),
            "Commit round ordering violated: prev = {:?}, new = {:?}",
            self.last_commit.as_ref().map(|prev| prev.round()),
            commit.round()
        );

        self.last_commit = Some(commit.clone());

        if let Some(last_solid_subdag_base) = &self.last_solid_subdag_base {
            let gap = (commit.leader().round).saturating_sub(last_solid_subdag_base.leader.round);
            self.context
                .metrics
                .node_metrics
                .gap_to_available_commit
                .set(gap as i64);
        }

        let now = std::time::Instant::now();
        if let Some(previous_time) = self.last_commit_round_advancement_time {
            self.context
                .metrics
                .node_metrics
                .commit_round_advancement_interval
                .observe(now.duration_since(previous_time).as_secs_f64())
        }
        self.last_commit_round_advancement_time = Some(now);

        for block_ref in commit.block_headers().iter() {
            self.last_committed_rounds[block_ref.author] = max(
                self.last_committed_rounds[block_ref.author],
                block_ref.round,
            );
        }

        for (i, round) in self.last_committed_rounds.iter().enumerate() {
            let index = self.context.committee.to_authority_index(i).unwrap();
            let hostname = &self.context.committee.authority(index).hostname;
            self.context
                .metrics
                .node_metrics
                .last_committed_authority_round
                .with_label_values(&[hostname])
                .set((*round).into());
        }

        self.commits_to_write.push(commit);
    }

    /// Add commit info is called before the first commit in a new leader
    /// scheduler window
    pub(crate) fn add_commit_info(&mut self, reputation_scores: ReputationScores) {
        self.last_schedule_update_index = reputation_scores.commit_range.end();
        let commit_info = CommitInfo {
            committed_rounds: self.last_committed_rounds.clone(),
            reputation_scores,
        };
        let last_commit = self
            .last_commit
            .as_ref()
            .expect("Last commit should already be set.");
        self.commit_info_to_write
            .push((last_commit.reference(), commit_info));
    }

    pub(crate) fn take_commit_votes(&mut self, limit: usize) -> Vec<CommitVote> {
        self.evict_pending_commit_votes();
        if self.pending_commit_votes.len() <= limit {
            return std::mem::take(&mut self.pending_commit_votes)
                .into_iter()
                .collect();
        }
        let pivot = *self.pending_commit_votes.iter().nth(limit).unwrap();
        let kept = self.pending_commit_votes.split_off(&pivot);
        let taken = std::mem::replace(&mut self.pending_commit_votes, kept);
        taken.into_iter().collect()
    }

    /// Check if a block's transactions are locally available.
    pub(crate) fn are_transactions_available(&self, block_ref: &BlockRef) -> bool {
        // Genesis blocks carry no transactions.
        if self.genesis.contains_key(block_ref) {
            return true;
        }
        let Some(header) = self.recent_block_headers.get(block_ref) else {
            return false;
        };
        let transaction_ref = TransactionRef {
            round: block_ref.round,
            author: block_ref.author,
            transactions_commitment: header.transactions_commitment(),
        };
        self.contains_cached_transactions(transaction_ref)
    }

    /// Clean up old cached data for each authority, all cached blocks
    /// are guaranteed to be persisted. Used after flushing.
    pub(crate) fn evict_headers(&mut self) {
        for (authority_index, _) in self.context.committee.authorities() {
            let header_eviction_round = self.calculate_header_eviction_round(authority_index);
            let recent_refs = &mut self.recent_headers_refs_by_authority[authority_index];

            // Evict everything below split_key
            let split_key = BlockRef::new(
                header_eviction_round + 1,
                authority_index,
                BlockHeaderDigest::MIN,
            );

            let to_keep = recent_refs.split_off(&split_key);
            let evicted = std::mem::replace(recent_refs, to_keep);

            // Remove evicted headers from recent_block_headers
            for block_ref in &evicted {
                self.recent_block_headers.remove(block_ref);
            }
            self.evicted_header_rounds[authority_index] = header_eviction_round;
        }
    }

    /// Evicts shards at or below the GC round of the last commit, including
    /// those of blocks that were never accepted. Used after flushing.
    pub(crate) fn evict_shards(&mut self) {
        let eviction_round = self.gc_round_for_last_commit();
        for (authority_index, _) in self.context.committee.authorities() {
            // Evict everything below split_key
            let split_key = TransactionRef {
                round: eviction_round + 1,
                author: authority_index,
                transactions_commitment: TransactionsCommitment::MIN,
            };
            self.recent_shards_by_authority[authority_index] =
                self.recent_shards_by_authority[authority_index].split_off(&split_key);
        }
    }

    /// Sets each authority's evicted transaction round to
    /// `max(current, min(solid GC round, header eviction round))`, using the
    /// solid GC round alone during fast sync, and evicts its transactions at or
    /// below it.
    pub(crate) fn evict_transactions(&mut self) {
        let fast_sync = self.fast_sync_ongoing();
        let transaction_gc_round = self.gc_round_for_last_solid_commit();
        for (authority_index, _) in self.context.committee.authorities() {
            // During fast sync, recent_headers_refs_by_authority is frozen (no
            // headers are added), so calculate_header_eviction_round returns
            // a stale value near GENESIS_ROUND. Use the commit-based GC round
            // directly — all transactions are persisted before eviction runs.
            let transaction_eviction_round = if fast_sync {
                transaction_gc_round
            } else {
                let header_eviction_round = self.calculate_header_eviction_round(authority_index);
                min(transaction_gc_round, header_eviction_round)
            };
            // Recovery loads only transactions above the evicted round, while
            // the solid GC round stays at genesis until the first solid commit.
            let transaction_eviction_round =
                transaction_eviction_round.max(self.evicted_transaction_rounds[authority_index]);

            // Evict everything below split_key
            let split_key = TransactionRef {
                round: transaction_eviction_round + 1,
                author: authority_index,
                transactions_commitment: TransactionsCommitment::MIN,
            };
            self.recent_transactions_by_authority[authority_index] =
                self.recent_transactions_by_authority[authority_index].split_off(&split_key);
            self.evicted_transaction_rounds[authority_index] = transaction_eviction_round;
        }
    }

    /// Evicts entries at or below the evicted transaction round of each
    /// authority, so it must run after `evict_transactions`.
    pub(crate) fn evict_tx_ref_to_block_digests(&mut self) {
        for (authority_index, _) in self.context.committee.authorities() {
            let split_key = (
                self.evicted_transaction_rounds[authority_index] + 1,
                TransactionsCommitment::MIN,
            );
            self.tx_ref_to_block_digests_by_authority[authority_index] =
                self.tx_ref_to_block_digests_by_authority[authority_index].split_off(&split_key);
        }
    }

    /// Return the garbage collection round with respect to the last solid
    /// commit's leader round. Transactions of blocks at or below this round
    /// can be evicted from memory
    pub(crate) fn gc_round_for_last_solid_commit(&self) -> Round {
        if let Some(subdag_base) = &self.last_solid_subdag_base {
            self.gc_round(subdag_base.leader.round)
        } else {
            GENESIS_ROUND
        }
    }

    /// Records the latest quorum commit index observed by `Core` from
    /// `CommitVoteMonitor`. Drives `evict_pending_commit_votes`.
    pub(crate) fn set_last_known_quorum_commit_index(&mut self, idx: CommitIndex) {
        self.last_known_quorum_commit_index = idx;
    }

    /// Drops queued commit votes whose index is at or below the network's
    /// quorum commit index minus `gc_depth`. Those votes carry no new
    /// information for peers and only bloat the in-memory tracker.
    pub(crate) fn evict_pending_commit_votes(&mut self) {
        let gc_threshold = self
            .last_known_quorum_commit_index
            .saturating_sub(self.context.protocol_config.gc_depth());
        let pivot = CommitRef::new(gc_threshold + 1, CommitDigest::MIN);
        self.pending_commit_votes = self.pending_commit_votes.split_off(&pivot);
    }

    /// Function removes stalled pending acknowledgments that are older than
    /// "current clock round minus protocol_config.gc_depth() aka
    /// (MAX_TRANSACTIONS_ACK_DEPTH)"
    pub(crate) fn evict_pending_acknowledgments(&mut self) {
        let clock_round = self.threshold_clock_round();
        let min_round: Round = clock_round.saturating_sub(self.context.protocol_config.gc_depth());

        // Construct a dummy BlockRef with the minimum round to split on.
        // All entries < dummy will be removed.
        let lower_bound = BlockRef::new(min_round, AuthorityIndex::ZERO, BlockHeaderDigest::MIN);

        // Remove entries with round < min_round
        self.pending_acknowledgments = self.pending_acknowledgments.split_off(&lower_bound);
    }

    /// Evicts old cordial knowledge from CordialKnowledge. It is aligned
    /// with the eviction method, thereby should be called every time the
    /// eviction happens.
    pub(crate) fn evict_cordial_knowledge(&mut self) {
        if let Some((_, eviction_sender)) = &self.cordial_knowledge_senders {
            let mut header_eviction_rounds = vec![];
            for (authority_index, _) in self.context.committee.authorities() {
                let header_eviction_round = self.calculate_header_eviction_round(authority_index);
                header_eviction_rounds.push(header_eviction_round);
            }
            if eviction_sender
                .send(EvictionRounds {
                    headers: header_eviction_rounds,
                    shards: self.gc_round_for_last_commit(),
                })
                .is_err()
            {
                warn!("Failed to send cordial knowledge eviction message: channel closed");
            }
        }
    }

    /// Adds a block reference to pending acknowledgments by looking up the
    /// block digest from the transaction ref.
    pub(crate) fn add_pending_acknowledgment(
        &mut self,
        transaction_ref: TransactionRef,
        block_digest: Option<BlockHeaderDigest>,
        source: DataSource,
    ) {
        let block_ref = if let Some(digest) = block_digest {
            BlockRef::new(transaction_ref.round, transaction_ref.author, digest)
        } else {
            // More than one header can carry this payload and share its
            // TransactionRef; acknowledge the one with the largest digest,
            // which is also the one picked as an ancestor.
            let Some(br) = self.resolve_block_refs(&transaction_ref).into_iter().max() else {
                error!(
                    "block_digest not found for {transaction_ref:?} when adding pending acknowledgment, source: {source:?}"
                );
                return;
            };
            br
        };
        self.pending_acknowledgments.insert(block_ref);
    }

    /// Takes at most `limit` acknowledgments from `pending_acknowledgments`
    /// from rounds below `block_round`, the round of the block that carries
    /// them. Refs in `deferred` are skipped over and stay pending so they can
    /// be acked later.
    pub(crate) fn take_acknowledgments(
        &mut self,
        block_round: Round,
        limit: usize,
        deferred: &BTreeSet<BlockRef>,
    ) -> Vec<BlockRef> {
        self.evict_pending_acknowledgments();
        let mut taken = Vec::with_capacity(limit);

        if deferred.is_empty() {
            for ack in self.pending_acknowledgments.iter() {
                if taken.len() >= limit || ack.round >= block_round {
                    break;
                }
                taken.push(*ack);
            }
            if let Some(&last_ack) = taken.last() {
                self.pending_acknowledgments = self.pending_acknowledgments.split_off(&last_ack);
                self.pending_acknowledgments.remove(&last_ack);
            }
        } else {
            let mut deferred_count: u64 = 0;
            for ack in self.pending_acknowledgments.iter() {
                if taken.len() >= limit || ack.round >= block_round {
                    break;
                }
                if deferred.contains(ack) {
                    deferred_count += 1;
                    continue;
                }
                taken.push(*ack);
            }
            if deferred_count > 0 {
                self.context
                    .metrics
                    .node_metrics
                    .adaptive_ack_acks_deferred
                    .inc_by(deferred_count);
            }
            for ack in &taken {
                self.pending_acknowledgments.remove(ack);
            }
        }

        taken
    }

    /// Index of the last commit. It can be ahead of the last solid commit while
    /// commits wait for their transaction data.
    pub(crate) fn last_commit_index(&self) -> CommitIndex {
        match &self.last_commit {
            Some(commit) => commit.index(),
            None => 0,
        }
    }

    /// Digest of the last commit.
    pub(crate) fn last_commit_digest(&self) -> CommitDigest {
        match &self.last_commit {
            Some(commit) => commit.digest(),
            None => CommitDigest::MIN,
        }
    }

    /// Timestamp of the last commit.
    pub(crate) fn last_commit_timestamp_ms(&self) -> BlockTimestampMs {
        match &self.last_commit {
            Some(commit) => commit.timestamp_ms(),
            None => 0,
        }
    }

    /// Leader slot of the last commit.
    pub(crate) fn last_commit_leader(&self) -> Slot {
        match &self.last_commit {
            Some(commit) => commit.leader().into(),
            None => self
                .genesis
                .iter()
                .next()
                .map(|(genesis_ref, _)| *genesis_ref)
                .expect("Genesis blocks should always be available.")
                .into(),
        }
    }

    /// Return the garbage collection round. Transactions of blocks at or below
    /// this round which are not yet sequenced will never be sequenced.
    pub(crate) fn gc_round_for_last_commit(&self) -> Round {
        let last_commit_round = self.last_commit_round();
        self.gc_round(last_commit_round)
    }

    /// The round to resume a peer's block stream from. Never below the GC
    /// round, since blocks at or below it can no longer be sequenced and would
    /// be dropped on arrival.
    pub(crate) fn resume_round_for_authority(&self, authority: AuthorityIndex) -> Round {
        self.recent_headers_refs_by_authority[authority]
            .last()
            .map(|block_ref| block_ref.round)
            .unwrap_or(GENESIS_ROUND)
            .max(self.gc_round_for_last_commit())
    }

    /// Return the garbage collection round with respect a given round.
    pub(crate) fn gc_round(&self, round: Round) -> Round {
        round.saturating_sub(self.context.protocol_config.gc_depth() * 2)
    }

    /// Last committed round per authority.
    pub(crate) fn last_committed_rounds(&self) -> Vec<Round> {
        self.last_committed_rounds.clone()
    }

    /// Returns block refs from the last `num_commits` commits stored in the
    /// database. This is used by the fast commit syncer to determine which
    /// block headers to fetch for the cached_rounds window before
    /// reinitializing components.
    pub(crate) fn get_block_refs_for_recent_commits(&self, num_commits: u32) -> Vec<BlockRef> {
        let last_commit_index = self.last_commit_index();
        if last_commit_index == 0 {
            return vec![];
        }

        let start_index = last_commit_index.saturating_sub(num_commits).max(1);
        let commits = self
            .store
            .scan_commits((start_index..=last_commit_index).into())
            .unwrap_or_else(|e| {
                warn!("Failed to scan commits for block refs: {:?}", e);
                vec![]
            });

        // Collect block refs from all commits, deduplicating them
        let mut block_refs: BTreeSet<BlockRef> = BTreeSet::new();
        for commit in &commits {
            for block_ref in commit.block_headers() {
                block_refs.insert(*block_ref);
            }
        }

        block_refs.into_iter().collect()
    }

    /// After each flush, DagState becomes persisted in storage and is expected
    /// to recover all internal states from storage after restarts.
    pub(crate) fn flush(&mut self) {
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["DagState::flush"])
            .start_timer();

        let transactions = std::mem::take(&mut self.transactions_to_write);
        let block_headers = std::mem::take(&mut self.block_headers_to_write);
        let commits = std::mem::take(&mut self.commits_to_write);
        let commit_info = std::mem::take(&mut self.commit_info_to_write);
        let voting_block_headers = std::mem::take(&mut self.voting_block_headers_to_write);
        let fast_commit_sync_flag = self.fast_sync_ongoing_flag_to_write.take();

        let misbehavior_counts = self.misbehavior_counts_to_write();

        let has_data_to_write = !transactions.is_empty()
            || !block_headers.is_empty()
            || !commits.is_empty()
            || !commit_info.is_empty()
            || !voting_block_headers.is_empty()
            || fast_commit_sync_flag.is_some()
            || !misbehavior_counts.is_empty();

        if has_data_to_write {
            debug!(
                "Flushing {} block headers ({}), {} transactions ({}), {} commits ({}) and {} commit info ({}) and fast commit sync flag ({}) and {} score updates ({}) to storage.",
                block_headers.len(),
                block_headers
                    .iter()
                    .map(|b| b.reference().to_string())
                    .join(","),
                transactions.len(),
                transactions
                    .iter()
                    .map(|b| b.transactions_commitment().to_string())
                    .join(","),
                commits.len(),
                commits.iter().map(|c| c.reference().to_string()).join(","),
                commit_info.len(),
                commit_info
                    .iter()
                    .map(|(commit_ref, _)| commit_ref.to_string())
                    .join(","),
                fast_commit_sync_flag
                    .map(|f| f.to_string())
                    .unwrap_or_else(|| "unchanged".to_string()),
                misbehavior_counts.len(),
                misbehavior_counts
                    .keys()
                    .map(|idx| idx.to_string())
                    .join(","),
            );

            // Write all buffered data to storage
            self.store
                .write(WriteBatch {
                    transactions,
                    block_headers,
                    commits,
                    commit_info,
                    voting_block_headers,
                    fast_commit_sync_flag,
                    misbehavior_counts,
                })
                .unwrap_or_else(|e| panic!("Failed to write to storage: {e:?}"));

            self.context
                .metrics
                .node_metrics
                .dag_state_store_write_count
                .inc();
        }

        // Clean up old headers
        self.evict_headers();

        // Evict old shards
        self.evict_shards();

        // Clean up old transactions depending on the last solid leader round.
        self.evict_transactions();

        // Evict tx_ref_to_block_digests entries aligned with transaction eviction.
        self.evict_tx_ref_to_block_digests();

        // Clean up old acknowledgments.
        self.evict_pending_acknowledgments();

        // Drop queued commit votes already certified by the network.
        self.evict_pending_commit_votes();

        // Clean up old cordial knowledge.
        self.evict_cordial_knowledge();

        // Update metrics
        let metrics = &self.context.metrics.node_metrics;
        metrics
            .dag_state_recent_headers
            .set(self.recent_block_headers.len() as i64);
        metrics.dag_state_recent_shards.set(
            self.recent_shards_by_authority
                .iter()
                .map(BTreeMap::len)
                .sum::<usize>() as i64,
        );
        metrics.dag_state_recent_transactions.set(
            self.recent_transactions_by_authority
                .iter()
                .map(BTreeMap::len)
                .sum::<usize>() as i64,
        );
        metrics.dag_state_recent_refs.set(
            self.recent_headers_refs_by_authority
                .iter()
                .map(BTreeSet::len)
                .sum::<usize>() as i64,
        );
        metrics
            .dag_state_pending_commit_votes
            .set(self.pending_commit_votes.len() as i64);
        metrics
            .dag_state_pending_acknowledgments
            .set(self.pending_acknowledgments.len() as i64);
    }

    pub(crate) fn recover_last_commit_info(&self) -> Option<(CommitRef, CommitInfo)> {
        self.store
            .read_last_commit_info()
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"))
    }

    /// Returns the commit index of the last leader schedule update, including
    /// one whose commit info is not flushed yet, or GENESIS_COMMIT_INDEX if
    /// none. This is the end of the commit range of its reputation scores.
    pub(crate) fn last_schedule_update_index(&self) -> CommitIndex {
        self.last_schedule_update_index
    }

    /// Returns the number of commits since the last leader schedule update.
    pub(crate) fn commits_since_schedule_update(&self) -> CommitIndex {
        self.last_commit_index()
            .saturating_sub(self.last_schedule_update_index)
    }

    /// The last round that should get evicted after a cache-clean-up operation.
    /// After this round we are guaranteed to have all the produced blocks
    /// from that authority. For any round that is <= `last_evicted_round`
    /// we don't have such guarantees as out of order blocks might exist.
    fn calculate_header_eviction_round(&self, authority_index: AuthorityIndex) -> Round {
        let last_round = self.recent_headers_refs_by_authority[authority_index]
            .last()
            .map(|block_ref| block_ref.round)
            .unwrap_or(GENESIS_ROUND);
        // Never go below the current round: recovery loads no headers at or
        // below it.
        self.eviction_round(last_round)
            .max(self.evicted_header_rounds[authority_index])
    }

    /// Eviction round for an authority whose last header is at `last_round`.
    /// Keeps `cached_rounds` rounds below it, and everything above the GC
    /// round of the last commit: headers there can still be sequenced, and
    /// misbehavior counts above it are recomputed from them.
    fn eviction_round(&self, last_round: Round) -> Round {
        self.gc_round_for_last_commit()
            .min(last_round.saturating_sub(self.cached_rounds))
    }

    /// Computes misbehavior counts for all authorities and returns those whose
    /// persisted counts changed.
    fn misbehavior_counts_to_write(&self) -> BTreeMap<AuthorityIndex, MisbehaviorCounts> {
        let mut metrics_to_write = BTreeMap::new();
        let gc_round = self.gc_round_for_last_commit();
        let threshold_clock_round = self.threshold_clock_round();
        for (authority_index, _) in self.context.committee.authorities() {
            if let Some(metrics) = self.misbehavior_store.update_misbehavior_counts(
                authority_index,
                &self.recent_headers_refs_by_authority[authority_index],
                gc_round,
                threshold_clock_round,
                &self.context,
            ) {
                metrics_to_write.insert(authority_index, metrics);
            }
        }
        metrics_to_write
    }

    /// Detects and returns the blocks of the round that forms the last quorum.
    /// The method will return the quorum even if that's genesis.
    #[cfg(test)]
    pub(crate) fn last_quorum(&self) -> Vec<VerifiedBlockHeader> {
        // the quorum should exist either on the highest accepted round or the one
        // before. If we fail to detect a quorum then it means that our DAG has
        // advanced with missing causal history.
        for round in
            (self.highest_accepted_round.saturating_sub(1)..=self.highest_accepted_round).rev()
        {
            if round == GENESIS_ROUND {
                return self.genesis_block_headers();
            }
            use crate::stake_aggregator::{QuorumThreshold, StakeAggregator};
            let mut quorum = StakeAggregator::<QuorumThreshold>::new();

            // Since the wave length is 3 we expect to find a quorum in the
            // uncommitted rounds.
            let blocks = self.get_block_headers_at_round_above_last_commit(round);
            for block in &blocks {
                if quorum.add(block.author(), &self.context.committee) {
                    return blocks;
                }
            }
        }

        panic!("Fatal error, no quorum has been detected in our DAG on the last two rounds.");
    }

    #[cfg(test)]
    pub(crate) fn genesis_blocks(&self) -> Vec<VerifiedBlock> {
        self.genesis.values().cloned().collect()
    }

    #[cfg(test)]
    pub(crate) fn genesis_block_headers(&self) -> Vec<VerifiedBlockHeader> {
        self.genesis
            .values()
            .map(|b| b.verified_block_header.clone())
            .collect::<Vec<VerifiedBlockHeader>>()
    }

    #[cfg(test)]
    pub(crate) fn set_last_commit(&mut self, commit: TrustedCommit) {
        self.last_commit = Some(commit);
    }

    #[cfg(test)]
    pub(crate) fn set_pending_acknowledgments(&mut self, acknowledgments: Vec<BlockRef>) {
        self.pending_acknowledgments = acknowledgments.into_iter().collect::<BTreeSet<_>>();
    }

    pub(crate) fn misbehavior_store(&self) -> &Arc<MisbehaviorStore> {
        &self.misbehavior_store
    }

    pub(crate) fn pending_acknowledgments(&self) -> &BTreeSet<BlockRef> {
        &self.pending_acknowledgments
    }

    /// Loads the committed subdags in `range` from stored commits, for
    /// re-scoring. The commits and their block headers must exist in the
    /// store.
    pub(crate) fn load_scoring_subdags_from_store(&self, range: CommitRange) -> Vec<SubDagBase> {
        self.store
            .scan_commits(range)
            .unwrap_or_else(|e| panic!("Failed to read from storage: {e:?}"))
            .into_iter()
            .map(|commit| {
                load_pending_subdag_from_store(self.store.as_ref(), commit, vec![])
                    .unwrap_or_else(|e| panic!("Failed to recover pending subdag: {e:?}"))
                    .base
            })
            .collect()
    }

    /// Rounds the last commit's leader is ahead of the last solid commit's
    /// leader. Zero before anything is committed; while nothing is solid yet,
    /// the whole committed range counts as lag.
    pub(crate) fn solid_commit_lag_rounds(&self) -> Round {
        let last_solid_leader_round = self
            .last_solid_commit_leader_round()
            .unwrap_or(GENESIS_ROUND);
        self.last_commit_round()
            .saturating_sub(last_solid_leader_round)
    }

    /// Whether local commits run further ahead of the last solid commit than
    /// `solid_commit_lag_threshold` allows. Ignored during fast sync, where
    /// commits are applied in bulk before their payloads arrive.
    pub(crate) fn is_solidification_lagging(&self) -> bool {
        // The fast-sync flag reads the store, so check it only when the gap
        // is already over the threshold.
        self.solid_commit_lag_rounds() > self.context.parameters.solid_commit_lag_threshold
            && !self.fast_sync_ongoing()
    }

    /// Whether the payload of `transaction_ref` is available without reading
    /// the store: genesis, empty, or among the recent transactions held here.
    pub(crate) fn contains_cached_transactions(&self, transaction_ref: TransactionRef) -> bool {
        if transaction_ref.round == GENESIS_ROUND {
            return self.get_genesis_block(&transaction_ref).is_some();
        }
        self.context
            .empty_transactions_for_ref(transaction_ref)
            .is_some()
            || self.recent_transactions_by_authority[transaction_ref.author]
                .contains_key(&transaction_ref)
    }

    /// Highest round of `authority_index` whose block headers are evicted
    /// from the DAG state and read from the store.
    pub(crate) fn evicted_header_round(&self, authority_index: AuthorityIndex) -> Round {
        self.evicted_header_rounds[authority_index]
    }

    /// Highest round of `authority_index` whose transactions are evicted from
    /// the DAG state and read from the store.
    pub(crate) fn evicted_transaction_round(&self, authority_index: AuthorityIndex) -> Round {
        self.evicted_transaction_rounds[authority_index]
    }

    /// Serialized payload of `transaction_ref` if it is available without
    /// reading the store: genesis, empty, or among the recent transactions
    /// held here.
    pub(crate) fn get_cached_serialized_transactions(
        &self,
        transaction_ref: TransactionRef,
    ) -> Option<Bytes> {
        if transaction_ref.round == GENESIS_ROUND {
            return self
                .get_genesis_block(&transaction_ref)
                .map(|block| block.verified_transactions.serialized().clone());
        }
        if let Some(transactions) =
            self.recent_transactions_by_authority[transaction_ref.author].get(&transaction_ref)
        {
            return Some(transactions.serialized().clone());
        }
        self.context
            .empty_transactions_for_ref(transaction_ref)
            .map(|empty| empty.serialized().clone())
    }
}
#[cfg(test)]
mod test {
    use std::vec;

    use iota_metrics::monitored_mpsc;
    use parking_lot::RwLock;

    use super::*;
    use crate::{
        Transaction,
        block_header::{
            BlockHeaderDigest, BlockRef, BlockTimestampMs, TestBlockHeader, TransactionsCommitment,
            VerifiedBlockHeader, genesis_block_headers,
        },
        encoder::create_encoder,
        storage::mem_store::MemStore,
        test_dag_builder::DagBuilder,
        test_dag_parser::parse_dag,
    };

    #[tokio::test]
    async fn test_get_block_header() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);
        let own_index = AuthorityIndex::new_for_test(0);

        // Populate test blocks for round 1 ~ 10, authorities 0 ~ 2.
        let num_rounds: u32 = 10;
        let non_existent_round: u32 = 100;
        let num_authorities: u8 = 3;
        let num_blocks_per_slot: usize = 3;
        let mut block_headers = BTreeMap::new();
        for round in 1..=num_rounds {
            for author in 0..num_authorities {
                // Create 3 block headers per slot, with different timestamps and digests.
                let base_ts = round as BlockTimestampMs * 1000;
                for timestamp in base_ts..base_ts + num_blocks_per_slot as u64 {
                    let block_header = VerifiedBlockHeader::new_for_test(
                        TestBlockHeader::new(round, author)
                            .set_timestamp_ms(timestamp)
                            .build(),
                    );
                    dag_state.accept_block_header(block_header.clone(), DataSource::Test);
                    block_headers.insert(block_header.reference(), block_header);

                    // Only write one block header per slot for own index
                    if AuthorityIndex::new_for_test(author) == own_index {
                        break;
                    }
                }
            }
        }

        // Check uncommitted block headers that exist.
        for (block_ref, block_header) in &block_headers {
            assert_eq!(
                &dag_state.get_verified_block_header(block_ref).unwrap(),
                block_header
            );
        }

        // Check uncommitted block headers that do not exist.
        let last_ref = block_headers.keys().last().unwrap();
        assert!(
            dag_state
                .get_verified_block_header(&BlockRef::new(
                    last_ref.round,
                    last_ref.author,
                    BlockHeaderDigest::MIN
                ))
                .is_none()
        );

        // Check slots with uncommitted block headers.
        for round in 1..=num_rounds {
            for author in 0..num_authorities {
                let slot = Slot::new(
                    round,
                    context
                        .committee
                        .to_authority_index(author as usize)
                        .unwrap(),
                );
                let block_headers = dag_state.get_block_headers_at_slot_above_last_commit(slot);

                // We only write one block per slot for own index
                if AuthorityIndex::new_for_test(author) == own_index {
                    assert_eq!(block_headers.len(), 1);
                } else {
                    assert_eq!(block_headers.len(), num_blocks_per_slot);
                }

                for bh in block_headers {
                    assert_eq!(bh.round(), round);
                    assert_eq!(
                        bh.author(),
                        context
                            .committee
                            .to_authority_index(author as usize)
                            .unwrap()
                    );
                }
            }
        }

        // Check slots without uncommitted block headers.
        let slot = Slot::new(non_existent_round, AuthorityIndex::ZERO);
        assert!(
            dag_state
                .get_block_headers_at_slot_above_last_commit(slot)
                .is_empty()
        );

        // Check rounds with uncommitted blocks.
        for round in 1..=num_rounds {
            let block_headers = dag_state.get_block_headers_at_round_above_last_commit(round);
            // Expect 3 blocks per authority except for own authority which should
            // have 1 block.
            assert_eq!(
                block_headers.len(),
                (num_authorities - 1) as usize * num_blocks_per_slot + 1
            );
            for bh in block_headers {
                assert_eq!(bh.round(), round);
            }
        }

        // Check rounds without uncommitted block headers.
        assert!(
            dag_state
                .get_block_headers_at_round_above_last_commit(non_existent_round)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn test_ancestors_at_uncommitted_round() {
        // Initialize DagState.
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context, store);

        // Populate DagState.

        // Round 10 refs will not have their block headers in DagState.
        let round_10_refs: Vec<_> = (0..4)
            .map(|a| {
                VerifiedBlockHeader::new_for_test(
                    TestBlockHeader::new(10, a).set_timestamp_ms(1000).build(),
                )
                .reference()
            })
            .collect();

        // Round 11 block headers.
        let round_11_headers = [
            // This will connect to round 12.
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(11, 0)
                    .set_timestamp_ms(1100)
                    .set_ancestors(round_10_refs.clone())
                    .build(),
            ),
            // Slot(11, 1) has 3 block headers.
            // This will connect to round 12.
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(11, 1)
                    .set_timestamp_ms(1110)
                    .set_ancestors(round_10_refs.clone())
                    .build(),
            ),
            // This will connect to round 13.
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(11, 1)
                    .set_timestamp_ms(1111)
                    .set_ancestors(round_10_refs.clone())
                    .build(),
            ),
            // This will not connect to any block.
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(11, 1)
                    .set_timestamp_ms(1112)
                    .set_ancestors(round_10_refs.clone())
                    .build(),
            ),
            // This will not connect to any block.
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(11, 2)
                    .set_timestamp_ms(1120)
                    .set_ancestors(round_10_refs.clone())
                    .build(),
            ),
            // This will connect to round 12.
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(11, 3)
                    .set_timestamp_ms(1130)
                    .set_ancestors(round_10_refs)
                    .build(),
            ),
        ];

        // Round 12 block headers.
        let ancestors_for_round_12 = vec![
            round_11_headers[0].reference(),
            round_11_headers[1].reference(),
            round_11_headers[5].reference(),
        ];
        let round_12_headers = [
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(12, 0)
                    .set_timestamp_ms(1200)
                    .set_ancestors(ancestors_for_round_12.clone())
                    .build(),
            ),
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(12, 2)
                    .set_timestamp_ms(1220)
                    .set_ancestors(ancestors_for_round_12.clone())
                    .build(),
            ),
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(12, 3)
                    .set_timestamp_ms(1230)
                    .set_ancestors(ancestors_for_round_12)
                    .build(),
            ),
        ];

        // Round 13 block headers.
        let ancestors_for_round_13 = vec![
            round_12_headers[0].reference(),
            round_12_headers[1].reference(),
            round_12_headers[2].reference(),
            round_11_headers[2].reference(),
        ];
        let round_13_headers = [
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(12, 1)
                    .set_timestamp_ms(1300)
                    .set_ancestors(ancestors_for_round_13.clone())
                    .build(),
            ),
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(12, 2)
                    .set_timestamp_ms(1320)
                    .set_ancestors(ancestors_for_round_13.clone())
                    .build(),
            ),
            VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(12, 3)
                    .set_timestamp_ms(1330)
                    .set_ancestors(ancestors_for_round_13)
                    .build(),
            ),
        ];

        // Round 14 anchor block header.
        let ancestors_for_round_14 = round_13_headers.iter().map(|b| b.reference()).collect();
        let anchor = VerifiedBlockHeader::new_for_test(
            TestBlockHeader::new(14, 1)
                .set_timestamp_ms(1410)
                .set_ancestors(ancestors_for_round_14)
                .build(),
        );

        // Add all block headers (at and above round 11) to DagState.
        for bh in round_11_headers
            .iter()
            .chain(round_12_headers.iter())
            .chain(round_13_headers.iter())
            .chain([anchor.clone()].iter())
        {
            dag_state.accept_block_header(bh.clone(), DataSource::Test);
        }

        // Check ancestors connected to anchor.
        let ancestors = dag_state.reachable_headers_at_round_above_last_commit(&anchor, 11);
        let mut ancestors_refs: Vec<BlockRef> = ancestors.iter().map(|b| b.reference()).collect();
        ancestors_refs.sort();
        let mut expected_refs = vec![
            round_11_headers[0].reference(),
            round_11_headers[1].reference(),
            round_11_headers[2].reference(),
            round_11_headers[5].reference(),
        ];
        expected_refs.sort(); // we need to sort as block headers with same author and round of round 11 (position 1
        // & 2) might not be in right lexicographical order.
        assert_eq!(
            ancestors_refs, expected_refs,
            "Expected round 11 ancestors: {expected_refs:?}. Got: {ancestors_refs:?}",
        );
    }

    #[tokio::test]
    async fn test_contains_block_headers_in_cache_or_store() {
        let (dag_state, dag_builder) = flushed_dag_state(Arc::new(MemStore::new()));

        // Headers at or below the evicted round are found in the store, the
        // rest in the DAG state.
        let mut block_refs = dag_builder
            .block_headers(1..=FLUSHED_ROUNDS)
            .iter()
            .map(|header| header.reference())
            .collect::<Vec<_>>();
        let mut expected = vec![true; block_refs.len()];
        assert_eq!(
            dag_state.contains_block_headers(block_refs.clone()),
            expected
        );

        // A header the DAG state lacks above the evicted round is missing
        // without a store read.
        let non_existent_ref = BlockRef::new(
            FLUSHED_ROUNDS - 2,
            AuthorityIndex::new_for_test(3),
            BlockHeaderDigest::default(),
        );
        let reads = store_reads(&dag_state, "contains_block_headers");
        assert_eq!(
            dag_state.contains_block_headers(vec![non_existent_ref]),
            vec![false]
        );
        assert_eq!(store_reads(&dag_state, "contains_block_headers"), reads);
        block_refs.insert(3, non_existent_ref);
        expected.insert(3, false);
        assert_eq!(dag_state.contains_block_headers(block_refs), expected);
    }

    #[tokio::test]
    async fn test_get_block_headers_in_cache_or_store() {
        let (dag_state, dag_builder) = flushed_dag_state(Arc::new(MemStore::new()));
        let block_headers = dag_builder.block_headers(1..=FLUSHED_ROUNDS);

        // Headers at or below the evicted round are found in the store, the
        // rest in the DAG state.
        let mut block_refs = block_headers
            .iter()
            .map(|block_header| block_header.reference())
            .collect::<Vec<_>>();
        // Collect genesis block headers
        let genesis_headers = dag_state.genesis_block_headers();

        // Prepend genesis block references to block_refs
        let mut genesis_refs = genesis_headers
            .iter()
            .map(|h| h.reference())
            .collect::<Vec<_>>();
        genesis_refs.extend(block_refs);
        block_refs = genesis_refs;

        let result = dag_state.get_verified_block_headers(&block_refs);

        let mut expected_headers = block_headers
            .into_iter()
            .map(Some)
            .collect::<Vec<Option<VerifiedBlockHeader>>>();
        // Prepend genesis headers to expected
        let mut genesis_expected = genesis_headers.into_iter().map(Some).collect::<Vec<_>>();
        genesis_expected.extend(expected_headers);
        expected_headers = genesis_expected;

        // Ensure everything is found
        assert_eq!(result, expected_headers.clone());

        // Now try to find only cached headers
        let result_cached = dag_state.get_cached_block_headers(&block_refs);
        // Ensure everything is found in the cache above the evicted round
        let expected_cached = expected_headers
            .iter()
            .map(|oh| {
                oh.as_ref()
                    .filter(|h| {
                        h.round() > dag_state.evicted_header_round(h.author()) || h.round() == 0
                    })
                    .cloned()
            })
            .collect::<Vec<_>>();
        assert_eq!(result_cached, expected_cached);

        // A header the DAG state lacks above the evicted round is missing
        // without a store read.
        let non_existent_ref = BlockRef::new(
            FLUSHED_ROUNDS - 2,
            AuthorityIndex::new_for_test(3),
            BlockHeaderDigest::default(),
        );
        let reads = store_reads(&dag_state, "get_verified_block_headers");
        assert_eq!(
            dag_state.get_verified_block_headers(&[non_existent_ref]),
            vec![None]
        );
        assert_eq!(store_reads(&dag_state, "get_verified_block_headers"), reads);
        block_refs.insert(3, non_existent_ref);
        let result = dag_state.get_verified_block_headers(&block_refs);

        // Then all should be found apart from the last one
        expected_headers.insert(3, None);
        assert_eq!(result, expected_headers);
    }

    /// A restart during fast sync recovers the committed rounds from the
    /// commits stored after the last `CommitInfo`, which fast sync stores
    /// without their headers, and evicts at those rounds.
    #[tokio::test]
    async fn test_recovery_during_fast_sync_updates_committed_rounds_from_stored_commits() {
        telemetry_subscribers::init_for_testing();
        const CACHED_ROUNDS: Round = 2;
        let (mut context, _) = Context::new_for_test(4);
        context.parameters.dag_state_cached_rounds = CACHED_ROUNDS;
        context.protocol_config.set_gc_depth_for_testing(1);
        let context = Arc::new(context);
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=6).build();

        // The CommitInfo is written at commit 3, with the rounds committed up to
        // it; commits 4 and 5 come after it.
        let commits_up_to_info = dag_builder.get_sub_dag_and_commits(1..=3);
        let rounds_at_info = dag_builder.last_committed_rounds.clone();
        let later_commits = dag_builder.get_sub_dag_and_commits(4..=5);
        assert_ne!(rounds_at_info, dag_builder.last_committed_rounds);
        let commit_info = CommitInfo {
            committed_rounds: rounds_at_info,
            reputation_scores: ReputationScores::new((1..=3).into(), vec![]),
        };
        let store = Arc::new(MemStore::new());
        store
            .write(
                WriteBatch {
                    fast_commit_sync_flag: Some(true),
                    ..Default::default()
                }
                .commits(
                    commits_up_to_info
                        .iter()
                        .chain(&later_commits)
                        .map(|(_, commit)| commit.clone())
                        .collect(),
                )
                .commit_info(vec![(
                    commits_up_to_info.last().unwrap().1.reference(),
                    commit_info,
                )]),
            )
            .unwrap();

        let dag_state = DagState::new(context, store);

        assert_eq!(
            dag_state.last_committed_rounds(),
            dag_builder.last_committed_rounds
        );
        let evicted_rounds = dag_builder
            .last_committed_rounds
            .iter()
            .map(|round| {
                dag_state
                    .gc_round_for_last_commit()
                    .min(round.saturating_sub(CACHED_ROUNDS))
            })
            .collect::<Vec<_>>();
        assert!(evicted_rounds.iter().all(|&round| round > GENESIS_ROUND));
        assert_eq!(dag_state.evicted_header_rounds, evicted_rounds);
        assert_eq!(dag_state.evicted_transaction_rounds, evicted_rounds);
    }

    #[tokio::test]
    async fn test_flush_and_recovery() {
        telemetry_subscribers::init_for_testing();
        let num_authorities: u32 = 4;
        let (context, _) = Context::new_for_test(num_authorities as usize);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store.clone());

        // Create test blocks and commits for round 1 ~ 10
        let num_rounds: u32 = 10;
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=num_rounds).build();
        let mut commits = vec![];
        let mut subdag_bases = vec![];
        for (subdag, commit) in dag_builder.get_sub_dag_and_commits(1..=num_rounds) {
            subdag_bases.push(subdag.base);
            commits.push(commit);
        }

        // Add the block headers and transactions from the first 5 rounds and the first
        // 5 commits to the dag state; also add commit info after the second
        // commit.
        let later_commits = commits.split_off(5);
        let _later_subdag_bases = subdag_bases.split_off(5);
        dag_state.accept_block_headers(dag_builder.block_headers(1..=5), DataSource::Test);
        for verified_transactions in dag_builder.transactions(1..=5).into_iter() {
            dag_state.add_transactions(verified_transactions, DataSource::Test);
        }

        for commit in commits.clone() {
            dag_state.add_commit(commit.clone());
            if commit.index() == 2 {
                dag_state.add_commit_info(ReputationScores::new((1..=2).into(), vec![]));
            }
        }
        dag_state.update_last_solid_subdag_base(subdag_bases.last().unwrap().clone());

        // Flush the dag state
        dag_state.flush();

        let (commit_ref, commit_info) = dag_state.recover_last_commit_info().unwrap();
        assert_eq!(commit_ref, commits[1].reference());
        assert_eq!(commit_info.committed_rounds, [1, 1, 2, 1]);

        // Add the rest of the block headers, transaction, and commits to the dag state
        dag_state.accept_block_headers(dag_builder.block_headers(6..=num_rounds), DataSource::Test);
        for verified_transactions in dag_builder.transactions(6..=num_rounds).into_iter() {
            dag_state.add_transactions(verified_transactions, DataSource::Test);
        }
        for commit in later_commits {
            dag_state.add_commit(commit);
        }

        // All block headers should be found in DagState.
        let mut all_block_headers = dag_state.genesis_block_headers();
        all_block_headers.extend(dag_builder.block_headers(1..=num_rounds));

        let block_refs = all_block_headers
            .iter()
            .map(|block_header| block_header.reference())
            .collect::<Vec<_>>();

        let result = dag_state
            .get_verified_block_headers(&block_refs)
            .into_iter()
            .map(|b| b.unwrap())
            .collect::<Vec<_>>();

        assert_eq!(result, all_block_headers);

        // Collect genesis transactions
        let mut all_transactions = dag_state
            .genesis_blocks()
            .into_iter()
            .map(|b| b.verified_transactions)
            .collect::<Vec<_>>();

        // Extend with the rest of the transactions
        all_transactions.extend(dag_builder.transactions(1..=num_rounds));

        // All transactions should be found in DagState.
        let transactions_refs = all_block_headers
            .iter()
            .map(|bh| bh.transaction_ref())
            .collect::<Vec<_>>();
        let result = dag_state
            .get_verified_transactions(transactions_refs.as_slice())
            .into_iter()
            .map(|b| b.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(result, all_transactions);

        // The last commit index should be 10.
        assert_eq!(dag_state.last_commit_index(), 10);
        assert_eq!(
            dag_state.last_committed_rounds(),
            dag_builder.last_committed_rounds.clone()
        );

        // Check the last proposed block
        assert_eq!(
            dag_state.get_last_own_non_genesis_block(),
            Some(dag_builder.blocks(num_rounds..=num_rounds)[0].clone())
        );

        // Destroy the dag state.
        drop(dag_state);

        // Recover the state from the store
        let dag_state = DagState::new(context, store);

        // Block headers from the first 5 rounds should be found in DagState.
        let block_headers = dag_builder.block_headers(1..=5);
        let block_refs = block_headers
            .iter()
            .map(|block_header| block_header.reference())
            .collect::<Vec<_>>();
        let result = dag_state
            .get_verified_block_headers(&block_refs)
            .into_iter()
            .map(|b| b.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(result, block_headers);
        // Transactions from the first 5 rounds should be found in DagState.
        let vec_transactions = dag_builder.transactions(1..=5);
        let transactions_refs = block_headers
            .iter()
            .map(|bh| bh.transaction_ref())
            .collect::<Vec<_>>();
        let result = dag_state
            .get_verified_transactions(&transactions_refs)
            .into_iter()
            .map(|b| b.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(result, vec_transactions);

        // The last proposed block should be from the round 5
        assert_eq!(
            dag_state.get_last_own_non_genesis_block(),
            Some(dag_builder.blocks(5..=5)[0].clone())
        );

        // Block headers and transactions above round 5 should not be in DagState,
        // because they are not flushed.
        let missing_block_headers = dag_builder.block_headers(6..=num_rounds);
        let block_refs = missing_block_headers
            .iter()
            .map(|block_header| block_header.reference())
            .collect::<Vec<_>>();
        let retrieved_block_headers = dag_state
            .get_verified_block_headers(&block_refs)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        assert!(retrieved_block_headers.is_empty());
        let transactions_refs = missing_block_headers
            .iter()
            .map(|bh| bh.transaction_ref())
            .collect::<Vec<_>>();
        let retrieved_transactions = dag_state
            .get_verified_transactions(&transactions_refs)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        assert!(retrieved_transactions.is_empty());

        // The last commit index should be 5.
        assert_eq!(dag_state.last_commit_index(), 5);

        // This is the last_commit_rounds of the first 5 commits that were flushed
        let expected_last_committed_rounds = vec![4, 5, 4, 4];
        assert_eq!(
            dag_state.last_committed_rounds(),
            expected_last_committed_rounds
        );
        // Commits since the last schedule update are counted from the flushed
        // commits and the commit info for 2 commits
        assert_eq!(dag_state.commits_since_schedule_update(), 3);
    }

    #[tokio::test]
    async fn test_get_cached_block_headers() {
        let (mut context, _) = Context::new_for_test(4);
        context.parameters.dag_state_cached_rounds = 5;

        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        // Create no block headers for authority 0
        // Create one block header (round 10) for authority 1
        // Create two block headers (rounds 10,11) for authority 2
        // Create three block headers (rounds 10,11,12) for authority 3
        let mut all_block_headers = Vec::new();
        for author in 1..=3 {
            for round in 10..(10 + author) {
                let block_header = VerifiedBlockHeader::new_for_test(
                    TestBlockHeader::new(round, author as u8).build(),
                );
                all_block_headers.push(block_header.clone());
                dag_state.accept_block_header(block_header, DataSource::Test);
            }
        }

        let cached_block_headers = dag_state.get_cached_block_headers_since_round(
            context.committee.to_authority_index(0).unwrap(),
            0,
        );
        assert!(cached_block_headers.is_empty());

        let cached_block_headers = dag_state.get_cached_block_headers_since_round(
            context.committee.to_authority_index(1).unwrap(),
            10,
        );
        assert_eq!(cached_block_headers.len(), 1);
        assert_eq!(cached_block_headers[0].round(), 10);

        let cached_block_headers = dag_state.get_cached_block_headers_since_round(
            context.committee.to_authority_index(2).unwrap(),
            10,
        );
        assert_eq!(cached_block_headers.len(), 2);
        assert_eq!(cached_block_headers[0].round(), 10);
        assert_eq!(cached_block_headers[1].round(), 11);

        let cached_block_headers = dag_state.get_cached_block_headers_since_round(
            context.committee.to_authority_index(2).unwrap(),
            11,
        );
        assert_eq!(cached_block_headers.len(), 1);
        assert_eq!(cached_block_headers[0].round(), 11);

        let cached_block_headers = dag_state.get_cached_block_headers_since_round(
            context.committee.to_authority_index(3).unwrap(),
            10,
        );
        assert_eq!(cached_block_headers.len(), 3);
        assert_eq!(cached_block_headers[0].round(), 10);
        assert_eq!(cached_block_headers[1].round(), 11);
        assert_eq!(cached_block_headers[2].round(), 12);

        let cached_block_headers = dag_state.get_cached_block_headers_since_round(
            context.committee.to_authority_index(3).unwrap(),
            12,
        );
        assert_eq!(cached_block_headers.len(), 1);
        assert_eq!(cached_block_headers[0].round(), 12);

        // Test get_cached_block_headers_in_range()

        // Start == end
        let cached_block_headers = dag_state.get_cached_block_headers_in_range(
            context.committee.to_authority_index(3).unwrap(),
            10,
            10,
            1,
        );
        assert!(cached_block_headers.is_empty());

        // Start > end
        let cached_block_headers = dag_state.get_cached_block_headers_in_range(
            context.committee.to_authority_index(3).unwrap(),
            11,
            10,
            1,
        );
        assert!(cached_block_headers.is_empty());

        // Empty result.
        let cached_blocks = dag_state.get_cached_block_headers_in_range(
            context.committee.to_authority_index(0).unwrap(),
            9,
            10,
            1,
        );
        assert!(cached_blocks.is_empty());

        // Single block, one round before the end.
        let cached_block_headers = dag_state.get_cached_block_headers_in_range(
            context.committee.to_authority_index(1).unwrap(),
            9,
            11,
            1,
        );
        assert_eq!(cached_block_headers.len(), 1);
        assert_eq!(cached_block_headers[0].round(), 10);

        // Respect end round.
        let cached_block_headers = dag_state.get_cached_block_headers_in_range(
            context.committee.to_authority_index(2).unwrap(),
            9,
            12,
            5,
        );
        assert_eq!(cached_block_headers.len(), 2);
        assert_eq!(cached_block_headers[0].round(), 10);
        assert_eq!(cached_block_headers[1].round(), 11);

        // Respect start round.
        let cached_block_headers = dag_state.get_cached_block_headers_in_range(
            context.committee.to_authority_index(3).unwrap(),
            11,
            20,
            5,
        );
        assert_eq!(cached_block_headers.len(), 2);
        assert_eq!(cached_block_headers[0].round(), 11);
        assert_eq!(cached_block_headers[1].round(), 12);

        // Respect limit
        let cached_block_headers = dag_state.get_cached_block_headers_in_range(
            context.committee.to_authority_index(3).unwrap(),
            10,
            20,
            1,
        );
        assert_eq!(cached_block_headers.len(), 1);
        assert_eq!(cached_block_headers[0].round(), 10);
    }

    /// `get_cached_block_headers_in_range_one_per_round` returns one header
    /// per round when the authority equivocated, and the limit counts kept
    /// headers, so equivocations don't crowd out later rounds.
    #[tokio::test]
    async fn test_get_cached_block_headers_one_per_round() {
        let (mut context, _) = Context::new_for_test(4);
        context.parameters.dag_state_cached_rounds = 10;
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        // Authority 1 equivocates at rounds 10 and 11; rounds 12 and 13 hold a
        // single header each. Distinct ancestors give distinct digests.
        for (round, versions) in [(10u32, 3u8), (11, 2), (12, 1), (13, 1)] {
            for version in 0..versions {
                let block_header = VerifiedBlockHeader::new_for_test(
                    TestBlockHeader::new(round, 1)
                        .set_ancestors(vec![BlockRef::new(
                            round - 1,
                            AuthorityIndex::new_for_test(version),
                            BlockHeaderDigest::MIN,
                        )])
                        .build(),
                );
                dag_state.accept_block_header(block_header, DataSource::Test);
            }
        }
        let authority = context.committee.to_authority_index(1).unwrap();

        let headers =
            dag_state.get_cached_block_headers_in_range_one_per_round(authority, 9, 20, 10);
        assert_eq!(
            headers.iter().map(|h| h.round()).collect::<Vec<_>>(),
            vec![10, 11, 12, 13],
        );

        // The limit counts kept headers: with limit 3 the scan still reaches
        // round 12 past the equivocations.
        let headers =
            dag_state.get_cached_block_headers_in_range_one_per_round(authority, 9, 20, 3);
        assert_eq!(
            headers.iter().map(|h| h.round()).collect::<Vec<_>>(),
            vec![10, 11, 12],
        );
    }

    #[tokio::test]
    async fn test_get_last_cached_block_header() {
        // GIVEN
        const CACHED_ROUNDS: Round = 2;
        let (mut context, _) = Context::new_for_test(4);
        context.parameters.dag_state_cached_rounds = CACHED_ROUNDS;

        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        // Create no block headers for authority 0
        // Create one block header (round 1) for authority 1
        // Create two block headers (rounds 1,2) for authority 2
        // Create three block headers (rounds 1,2,3) for authority 3
        let dag_str = "DAG {
            Round 0 : { 4 },
            Round 1 : {
                B -> [*],
                C -> [*],
                D -> [*],
            },
            Round 2 : {
                C -> [*],
                D -> [*],
            },
            Round 3 : {
                D -> [*],
            },
        }";

        let dag_builder = parse_dag(dag_str).expect("Invalid dag");

        // Add equivocating block for round 2 authority 3
        let block_header = VerifiedBlockHeader::new_for_test(TestBlockHeader::new(2, 2).build());

        // Accept all block headers
        for block_header in dag_builder
            .all_block_headers()
            .into_iter()
            .chain(std::iter::once(block_header))
        {
            dag_state.accept_block_header(block_header, DataSource::Test);
        }

        dag_state.add_commit(TrustedCommit::new_for_test(
            1 as CommitIndex,
            CommitDigest::MIN,
            context.clock.timestamp_utc_ms(),
            dag_builder.leader_block(3).unwrap().reference(),
            vec![],
            vec![],
        ));

        // WHEN search for the latest block headers
        let end_round = 4;
        let expected_rounds = vec![0, 1, 2, 3];
        let expected_excluded_and_equivocating_blocks = vec![0, 0, 1, 0];
        // THEN
        let last_block_headers = dag_state.get_last_cached_block_header_per_authority(end_round);
        assert_eq!(
            last_block_headers
                .iter()
                .map(|b| b.0.round())
                .collect::<Vec<_>>(),
            expected_rounds
        );
        assert_eq!(
            last_block_headers
                .iter()
                .map(|b| b.1.len())
                .collect::<Vec<_>>(),
            expected_excluded_and_equivocating_blocks
        );

        // THEN
        for (i, expected_round) in expected_rounds.iter().enumerate() {
            let round = dag_state
                .get_last_cached_block_header_in_range(
                    context.committee.to_authority_index(i).unwrap(),
                    0,
                    end_round,
                )
                .map(|b| b.round())
                .unwrap_or_default();
            assert_eq!(round, *expected_round, "Authority {i}");
        }

        // WHEN starting from round 2
        let start_round = 2;
        let expected_rounds = [0, 0, 2, 3];

        // THEN
        for (i, expected_round) in expected_rounds.iter().enumerate() {
            let round = dag_state
                .get_last_cached_block_header_in_range(
                    context.committee.to_authority_index(i).unwrap(),
                    start_round,
                    end_round,
                )
                .map(|b| b.round())
                .unwrap_or_default();
            assert_eq!(round, *expected_round, "Authority {i}");
        }

        // WHEN we flush the DagState - after adding a
        // commit with all the blocks, we expect this to trigger a clean up in
        // the internal cache. That will keep all the block headers with rounds >=
        // authority_commit_round - CACHED_ROUND.
        dag_state.flush();

        // AND we request before round 3
        let end_round = 3;
        let expected_rounds = vec![0, 1, 2, 2];

        // THEN
        let last_block_headers = dag_state.get_last_cached_block_header_per_authority(end_round);
        assert_eq!(
            last_block_headers
                .iter()
                .map(|b| b.0.round())
                .collect::<Vec<_>>(),
            expected_rounds
        );

        // THEN
        for (i, expected_round) in expected_rounds.iter().enumerate() {
            let round = dag_state
                .get_last_cached_block_header_in_range(
                    context.committee.to_authority_index(i).unwrap(),
                    0,
                    end_round,
                )
                .map(|b| b.round())
                .unwrap_or_default();
            assert_eq!(round, *expected_round, "Authority {i}");
        }
    }

    #[tokio::test]
    #[should_panic(
        expected = "Attempted to request for blocks of rounds < 4, when the last evicted round is 3 for authority [2]"
    )]
    async fn test_get_cached_last_block_header_per_authority_requesting_out_of_round_range() {
        // GIVEN
        const CACHED_ROUNDS: Round = 1;
        const GC_DEPTH: Round = 3;

        let (mut context, _) = Context::new_for_test(4);
        context.parameters.dag_state_cached_rounds = CACHED_ROUNDS;
        context.protocol_config.set_gc_depth_for_testing(GC_DEPTH);

        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context, store);

        // Create no block headers for authority 0
        // Create block headers for authorities 1..=3, scaled so gc_round > 0.
        // auth 1: rounds 1..=3, auth 2: rounds 1..=6, auth 3: rounds 1..=9
        let mut all_blocks_headers = Vec::new();
        for author in 1..=3u32 {
            for round in 1..=(author * 3) {
                let block_header = VerifiedBlockHeader::new_for_test(
                    TestBlockHeader::new(round, author as u8).build(),
                );
                all_blocks_headers.push(block_header.clone());
                dag_state.accept_block_header(block_header, DataSource::Test);
            }
        }

        dag_state.add_commit(TrustedCommit::new_for_test(
            1 as CommitIndex,
            CommitDigest::MIN,
            0,
            all_blocks_headers.last().unwrap().reference(),
            all_blocks_headers
                .into_iter()
                .map(|block| block.reference())
                .collect::<Vec<_>>(),
            vec![],
        ));

        // Flush: gc_round = 9 - 6 = 3. Authority 2 (last_round=6): eviction = min(3, 5)
        // = 3.
        dag_state.flush();

        // THEN the method should panic, as authority 2 has evicted round 3
        // and end_round - 1 = 3 <= 3.
        let end_round = 4;
        dag_state.get_last_cached_block_header_per_authority(end_round);
    }

    #[tokio::test]
    async fn test_last_quorum() {
        // GIVEN
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store)));

        // WHEN no block headers exist, then genesis should be returned
        {
            let genesis = genesis_block_headers(&context);

            assert_eq!(dag_state.read().last_quorum(), genesis);
        }

        // WHEN a fully connected DAG up to round 4 is created, then round 4 block
        // headers should be returned as quorum
        {
            let mut dag_builder = DagBuilder::new(context);
            dag_builder
                .layers(1..=4)
                .build()
                .persist_layers(dag_state.clone());
            let round_4_block_headers: Vec<_> = dag_builder
                .block_headers(4..=4)
                .into_iter()
                .map(|block| block.reference())
                .collect();

            let last_quorum = dag_state.read().last_quorum();

            assert_eq!(
                last_quorum
                    .into_iter()
                    .map(|block_header| block_header.reference())
                    .collect::<Vec<_>>(),
                round_4_block_headers
            );
        }

        // WHEN adding one more block header at round 5, still round 4 should be
        // returned as quorum
        {
            let block_header =
                VerifiedBlockHeader::new_for_test(TestBlockHeader::new(5, 0).build());
            dag_state
                .write()
                .accept_block_header(block_header, DataSource::Test);

            let round_4_block_headers = dag_state
                .read()
                .get_block_headers_at_round_above_last_commit(4);

            let last_quorum = dag_state.read().last_quorum();

            assert_eq!(last_quorum, round_4_block_headers);
        }
    }

    #[tokio::test]
    async fn test_last_block_header_for_authority() {
        // GIVEN
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store)));

        // WHEN no block headers exist, then genesis should be returned
        {
            let genesis_headers = genesis_block_headers(&context);
            let my_genesis_header = genesis_headers
                .into_iter()
                .find(|block| block.author() == context.own_index)
                .unwrap();

            assert_eq!(
                dag_state.read().get_last_proposed_block_header(),
                my_genesis_header
            );
            let genesis_blocks = genesis_blocks(&context);
            let my_genesis_block = genesis_blocks
                .into_iter()
                .find(|block| block.author() == context.own_index)
                .unwrap();
            assert_eq!(
                dag_state.read().get_last_proposed_block_header(),
                my_genesis_block.verified_block_header
            );
        }

        // WHEN adding some block headers for authorities, only the last ones should be
        // returned
        {
            // add block headers up to round 4
            let mut dag_builder = DagBuilder::new(context.clone());
            dag_builder
                .layers(1..=4)
                .build()
                .persist_layers(dag_state.clone());

            // add block header 5 for authority 0
            let block_header =
                VerifiedBlockHeader::new_for_test(TestBlockHeader::new(5, 0).build());
            dag_state
                .write()
                .accept_block_header(block_header, DataSource::Test);

            for (authority_index, _) in context.committee.authorities() {
                let block_header = dag_state
                    .read()
                    .get_last_block_header_for_authority(authority_index);

                if authority_index.value() == 0 {
                    assert_eq!(block_header.round(), 5);
                } else {
                    assert_eq!(block_header.round(), 4);
                }
            }
        }
    }

    #[tokio::test]
    async fn test_contains_transactions() {
        let store = Arc::new(MemStore::new());
        let (mut dag_state, dag_builder) = flushed_dag_state(store.clone());

        // Payloads at or below the evicted round are found in the store, the
        // rest in the DAG state.
        let mut transactions_refs = dag_builder
            .block_headers(1..=FLUSHED_ROUNDS)
            .iter()
            .map(|header| header.transaction_ref())
            .collect::<Vec<_>>();
        let mut expected = vec![true; transactions_refs.len()];
        assert_eq!(
            dag_state.contains_transactions(transactions_refs.clone()),
            expected
        );

        // A payload the DAG state lacks above the evicted round is missing
        // without a store read.
        let non_existent_ref = TransactionRef {
            round: FLUSHED_ROUNDS - 2,
            author: AuthorityIndex::new_for_test(0),
            transactions_commitment: TransactionsCommitment::default(),
        };
        let reads = store_reads(&dag_state, "contains_transactions");
        assert_eq!(
            dag_state.contains_transactions(vec![non_existent_ref]),
            vec![false]
        );
        assert_eq!(store_reads(&dag_state, "contains_transactions"), reads);
        let reads = store_reads(&dag_state, "get_verified_transactions");
        assert!(
            dag_state
                .try_get_verified_transactions(&[non_existent_ref])
                .unwrap()[0]
                .is_none()
        );
        assert_eq!(store_reads(&dag_state, "get_verified_transactions"), reads);
        transactions_refs.insert(3, non_existent_ref);
        expected.insert(3, false);
        assert_eq!(dag_state.contains_transactions(transactions_refs), expected);

        // A payload not flushed is gone after recovery.
        let not_flushed =
            VerifiedBlock::new_for_test(TestBlockHeader::new(FLUSHED_ROUNDS + 1, 0).build())
                .verified_transactions;
        let not_flushed_ref = not_flushed.transaction_ref();
        dag_state.add_transactions(not_flushed, DataSource::Test);
        let context = dag_state.context.clone();
        drop(dag_state);
        let dag_state = DagState::new(context, store);

        let transactions_refs = dag_builder
            .block_headers(1..=FLUSHED_ROUNDS)
            .iter()
            .map(|header| header.transaction_ref())
            .chain([not_flushed_ref])
            .collect::<Vec<_>>();
        let mut expected = vec![true; transactions_refs.len()];
        *expected.last_mut().unwrap() = false;
        assert_eq!(dag_state.contains_transactions(transactions_refs), expected);
    }

    #[tokio::test]
    async fn test_are_transactions_available() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store.clone());

        let block = VerifiedBlock::new_for_test(TestBlockHeader::new(5, 1).build());
        let block_ref = block.reference();

        // Empty DagState.
        assert!(!dag_state.are_transactions_available(&block_ref));

        // Header without transactions.
        dag_state.accept_block_header(block.verified_block_header.clone(), DataSource::Test);
        assert!(!dag_state.are_transactions_available(&block_ref));

        // Header and transactions both present.
        dag_state.add_transactions(block.verified_transactions, DataSource::Test);
        assert!(dag_state.are_transactions_available(&block_ref));

        // Transactions without a header: availability requires the header.
        let other = VerifiedBlock::new_for_test(TestBlockHeader::new(6, 2).build());
        let other_ref = other.reference();
        dag_state.add_transactions(other.verified_transactions, DataSource::Test);
        assert!(!dag_state.are_transactions_available(&other_ref));

        // Genesis blocks carry no transactions.
        let genesis_ref = dag_state.genesis_blocks()[0].reference();
        assert!(dag_state.are_transactions_available(&genesis_ref));

        // A fabricated round-0 ref that is not a genesis block.
        let fake_genesis_ref = BlockRef::new(
            GENESIS_ROUND,
            AuthorityIndex::new_for_test(0),
            BlockHeaderDigest::MIN,
        );
        assert!(!dag_state.are_transactions_available(&fake_genesis_ref));

        // A header whose commitment matches the empty transaction list is
        // available without its payload.
        let mut encoder = create_encoder(&context);
        let empty_header = VerifiedBlockHeader::new_for_test(
            TestBlockHeader::new_with_commitment(7, 3, &context, &mut encoder).build(),
        );
        let empty_ref = empty_header.reference();
        dag_state.accept_block_header(empty_header, DataSource::Test);
        assert!(dag_state.are_transactions_available(&empty_ref));

        // The empty block stays available after a restart, from the recovered
        // header alone.
        dag_state.flush();
        let dag_state = DagState::new(context, store);
        assert!(dag_state.are_transactions_available(&empty_ref));
    }

    #[tokio::test]
    async fn test_empty_transactions_readable_without_payload() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        let mut encoder = create_encoder(&context);
        let empty_header = VerifiedBlockHeader::new_for_test(
            TestBlockHeader::new_with_commitment(5, 2, &context, &mut encoder).build(),
        );
        dag_state.accept_block_header(empty_header.clone(), DataSource::Test);

        // An empty-commitment ref counts as present and reads back as the
        // empty payload, although no payload was stored.
        let tx_ref = empty_header.transaction_ref();
        assert_eq!(dag_state.contains_transactions(vec![tx_ref]), vec![true]);
        let read = dag_state.try_get_verified_transactions(&[tx_ref]).unwrap();
        let transactions = read[0].as_ref().unwrap();
        assert!(!transactions.has_transactions());
        assert_eq!(
            transactions.transaction_ref(),
            empty_header.transaction_ref()
        );
        assert_eq!(
            dag_state
                .get_cached_serialized_transactions(tx_ref)
                .as_ref(),
            Some(transactions.serialized())
        );

        // A non-empty commitment without a stored payload stays missing.
        let other = VerifiedBlockHeader::new_for_test(TestBlockHeader::new(6, 1).build());
        let other_ref = other.transaction_ref();
        dag_state.accept_block_header(other, DataSource::Test);
        assert_eq!(
            dag_state.contains_transactions(vec![other_ref]),
            vec![false]
        );
        assert!(
            dag_state
                .try_get_verified_transactions(&[other_ref])
                .unwrap()[0]
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_no_panic_on_future_timestamp() {
        // GIVEN
        let (context, _) = Context::new_for_test(4);

        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        let future_timestamp = context.clock.timestamp_utc_ms() + 100_000;
        let block_header = VerifiedBlockHeader::new_for_test(
            TestBlockHeader::new(1, 1)
                .set_timestamp_ms(future_timestamp)
                .build(),
        );
        dag_state.accept_block_header(block_header.clone(), DataSource::Test);

        let accepted_header = dag_state
            .recent_block_headers
            .get(&block_header.reference())
            .unwrap();

        assert_eq!(accepted_header, &block_header);
    }

    #[tokio::test]
    async fn test_eviction() {
        telemetry_subscribers::init_for_testing();
        let num_authorities: u32 = 4;
        let (mut context, _) = Context::new_for_test(num_authorities as usize);
        const CACHED_ROUNDS: Round = 5;
        context.parameters.dag_state_cached_rounds = CACHED_ROUNDS;
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        // Create test blocks and commits for round 1 ~ 200
        let num_rounds: u32 = 200;
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=num_rounds).build();
        let mut commits = vec![];
        let mut subdag_bases = vec![];
        for (subdag, commit) in dag_builder.get_sub_dag_and_commits(1..=num_rounds) {
            subdag_bases.push(subdag.base);
            commits.push(commit);
        }

        dag_state.accept_block_headers(dag_builder.block_headers(1..=num_rounds), DataSource::Test);
        for verified_transactions in dag_builder.transactions(1..=num_rounds).into_iter() {
            dag_state.add_transactions(verified_transactions, DataSource::Test);
        }

        for commit in commits.clone() {
            dag_state.add_commit(commit);
        }
        dag_state.update_last_solid_subdag_base(subdag_bases.last().unwrap().clone());

        // Flush the dag state (eviction is happening inside the flush)
        dag_state.flush();

        let last_committed_round = dag_state.last_committed_rounds();
        let expected_committed_rounds = (0..num_authorities)
            .map(|x| {
                num_rounds - 1 + (x % (num_authorities) == num_rounds % (num_authorities)) as u32
            })
            .collect::<Vec<_>>();
        assert_eq!(last_committed_round, expected_committed_rounds);

        let mut all_block_headers = dag_state.genesis_block_headers();
        all_block_headers.extend(dag_builder.block_headers(1..=num_rounds));

        let block_refs = all_block_headers
            .iter()
            .map(|block_header| block_header.reference())
            .collect::<Vec<_>>();

        let result = dag_state
            .get_cached_block_headers(&block_refs)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let expected_block_headers = all_block_headers
            .iter()
            .filter(|x| {
                x.round() > dag_state.evicted_header_rounds[x.author().value()]
                    || x.round() == GENESIS_ROUND
            })
            .cloned()
            .collect::<Vec<_>>();

        assert_eq!(result, expected_block_headers);

        // Collect genesis transactions
        let mut all_transactions = dag_state
            .genesis_blocks()
            .into_iter()
            .map(|b| b.verified_transactions)
            .collect::<Vec<_>>();

        // Extend with the rest of the transactions
        all_transactions.extend(dag_builder.transactions(1..=num_rounds));
        let gc_round = dag_state.gc_round_for_last_commit();

        // Get block headers above GC round
        let block_headers_above_gc = dag_builder.block_headers(gc_round + 1..=num_rounds);

        let transaction_refs = block_headers_above_gc
            .iter()
            .map(|bh| bh.transaction_ref())
            .collect::<Vec<_>>();

        let expected_transactions_in_dag = dag_builder.transactions(gc_round + 1..=num_rounds);
        // All transactions should be found in DagState or store.
        let result = dag_state
            .get_verified_transactions(&transaction_refs)
            .into_iter()
            .map(|b| b.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(result, expected_transactions_in_dag);

        assert_eq!(
            dag_state
                .context
                .metrics
                .node_metrics
                .dag_state_store_read_count
                .with_label_values(&["get_transactions"])
                .get(),
            0,
            "dag_state_store_read_count for get_transactions should be zero"
        );

        // All transactions should be found in DagState or store.
        let transaction_refs = all_block_headers
            .iter()
            .map(|bh| bh.transaction_ref())
            .collect::<Vec<_>>();

        let result = dag_state
            .get_verified_transactions(&transaction_refs)
            .into_iter()
            .map(|b| b.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(result, all_transactions);
        // But some of them are already evicted and can be found only in the store.
        assert_eq!(
            dag_state
                .context
                .metrics
                .node_metrics
                .dag_state_store_read_count
                .with_label_values(&["get_verified_transactions"])
                .get(),
            1,
            "dag_state_store_read_count for get_transactions should be one"
        );

        // Calculate the eviction round for acknowledgments
        let clock_round = dag_state.threshold_clock_round();
        let acknowledgements_eviction_round =
            clock_round.saturating_sub(context.protocol_config.gc_depth() + 1);

        // Verify that for all blocks with round > eviction round, we have an
        // acknowledgement
        for block_ref in block_refs
            .iter()
            .filter(|b| b.round > acknowledgements_eviction_round)
        {
            assert!(
                dag_state.pending_acknowledgments.contains(block_ref),
                "Missing acknowledgment for block {:?} (round {})",
                block_ref,
                block_ref.round
            );
        }

        // Verify that for all blocks with round <= eviction round, there is no
        // acknowledgement
        for block_ref in block_refs
            .iter()
            .filter(|b| b.round <= acknowledgements_eviction_round)
        {
            assert!(
                !dag_state.pending_acknowledgments.contains(block_ref),
                "Unexpected acknowledgment for block {:?} (round {})",
                block_ref,
                block_ref.round
            );
        }
    }

    #[tokio::test]
    async fn test_gc_eviction_advances_for_skipped_authority() {
        telemetry_subscribers::init_for_testing();

        const COMMITTEE_SIZE: usize = 10;
        const CACHED_ROUNDS: Round = 5;
        const GC_DEPTH: Round = 3;

        let (mut context, _) = Context::new_for_test(COMMITTEE_SIZE);
        context.parameters.dag_state_cached_rounds = CACHED_ROUNDS;
        context.protocol_config.set_gc_depth_for_testing(GC_DEPTH);

        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        let authority_to_skip = AuthorityIndex::new_for_test((COMMITTEE_SIZE - 2) as u8);
        let catch_up_index = AuthorityIndex::new_for_test((COMMITTEE_SIZE - 1) as u8);
        let active_authorities = (0..(COMMITTEE_SIZE - 1) as u8)
            .map(AuthorityIndex::new_for_test)
            .collect::<Vec<_>>();

        let total_rounds = 2 * (CACHED_ROUNDS + GC_DEPTH);
        let mut dag_builder = DagBuilder::new(context);
        dag_builder
            .layers(1..=total_rounds)
            .authorities(active_authorities)
            .skip_ancestor_links(vec![authority_to_skip, catch_up_index])
            .build();

        let subdags_and_commits = dag_builder.get_sub_dag_and_commits(1..=total_rounds);
        let subdag_bases = subdags_and_commits
            .iter()
            .map(|(subdag, _)| subdag.base.clone())
            .collect::<Vec<_>>();
        let commits = subdags_and_commits
            .into_iter()
            .map(|(_, commit)| commit)
            .collect::<Vec<_>>();

        dag_state.accept_block_headers(
            dag_builder.block_headers(1..=total_rounds),
            DataSource::Test,
        );
        for verified_transactions in dag_builder.transactions(1..=total_rounds) {
            dag_state.add_transactions(verified_transactions, DataSource::Test);
        }
        for commit in commits {
            dag_state.add_commit(commit);
        }
        dag_state.update_last_solid_subdag_base(
            subdag_bases
                .last()
                .expect("expected at least one committed subdag")
                .clone(),
        );

        let last_accepted_round = dag_builder
            .block_headers(1..=total_rounds)
            .into_iter()
            .filter(|header| header.author() == authority_to_skip)
            .map(|header| header.round())
            .max()
            .expect("skipped authority should have blocks");
        let skipped_committed_round = dag_state.last_committed_rounds()[authority_to_skip];
        assert!(skipped_committed_round < last_accepted_round);

        dag_state.flush();

        let expected_eviction_round = dag_state
            .gc_round_for_last_commit()
            .min(last_accepted_round.saturating_sub(CACHED_ROUNDS));
        assert_eq!(
            dag_state.evicted_header_rounds[authority_to_skip],
            expected_eviction_round
        );

        let cached_headers =
            dag_state.get_cached_block_headers_since_round(authority_to_skip, GENESIS_ROUND + 1);
        assert_eq!(
            cached_headers.first().map(|header| header.round()),
            Some(expected_eviction_round + 1)
        );
        assert_eq!(
            cached_headers.last().map(|header| header.round()),
            Some(last_accepted_round)
        );
    }

    /// Recovery, at startup and after fast sync, cuts the cache where live
    /// eviction does, also for an authority whose blocks are never committed.
    #[tokio::test]
    async fn test_recovery_keeps_live_window_of_uncommitted_authority() {
        telemetry_subscribers::init_for_testing();
        const CACHED_ROUNDS: Round = 10;
        const GC_DEPTH: Round = 2;
        const NUM_ROUNDS: Round = 30;

        let (mut context, _) = Context::new_for_test(4);
        context.parameters.dag_state_cached_rounds = CACHED_ROUNDS;
        context.protocol_config.set_gc_depth_for_testing(GC_DEPTH);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store.clone());

        // `uncommitted` and the others never reference each other's blocks.
        let uncommitted = AuthorityIndex::new_for_test(3);
        let others = (0..3).map(AuthorityIndex::new_for_test).collect::<Vec<_>>();
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder
            .layers(1..=NUM_ROUNDS)
            .authorities(others.clone())
            .skip_ancestor_links(vec![uncommitted])
            .build();
        let mut uncommitted_builder = DagBuilder::new(context.clone());
        uncommitted_builder
            .layers(1..=NUM_ROUNDS)
            .authorities(vec![uncommitted])
            .skip_ancestor_links(others)
            .build();
        for builder in [&dag_builder, &uncommitted_builder] {
            dag_state.accept_block_headers(builder.block_headers(1..=NUM_ROUNDS), DataSource::Test);
            for transactions in builder.transactions(1..=NUM_ROUNDS) {
                dag_state.add_transactions(transactions, DataSource::Test);
            }
        }
        let subdags_and_commits = dag_builder.get_sub_dag_and_commits(1..=NUM_ROUNDS);
        for (_, commit) in &subdags_and_commits {
            dag_state.add_commit(commit.clone());
        }
        let (last_subdag, _) = subdags_and_commits.last().unwrap();
        dag_state.update_last_solid_subdag_base(last_subdag.base.clone());
        dag_state.flush();

        assert_eq!(
            dag_state.last_committed_rounds()[uncommitted],
            GENESIS_ROUND
        );
        let live_rounds = vec![NUM_ROUNDS - CACHED_ROUNDS; 4];
        assert_eq!(dag_state.evicted_header_rounds, live_rounds);
        assert_eq!(dag_state.evicted_transaction_rounds, live_rounds);

        let cached_data = |state: &DagState| {
            (
                state.evicted_header_rounds.clone(),
                state.evicted_transaction_rounds.clone(),
                state.recent_headers_refs_by_authority.clone(),
                state
                    .recent_transactions_by_authority
                    .iter()
                    .map(|transactions| transactions.keys().copied().collect::<Vec<_>>())
                    .collect::<Vec<_>>(),
                state.tx_ref_to_block_digests_by_authority.clone(),
            )
        };
        let live = cached_data(&dag_state);
        let recovered = DagState::new(context, store);
        assert_eq!(cached_data(&recovered), live);
        dag_state.reinitialize();
        assert_eq!(cached_data(&dag_state), live);
    }

    /// After a restart, the headers of committed blocks whose commit is not
    /// solid yet are still found from their payload refs.
    #[tokio::test]
    async fn test_recovery_resolves_headers_of_committed_blocks_not_solid_yet() {
        const NUM_ROUNDS: Round = 30;
        let (mut context, _) = Context::new_for_test(4);
        context.parameters.dag_state_cached_rounds = 10;
        context.protocol_config.set_gc_depth_for_testing(2);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store.clone());

        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=NUM_ROUNDS).build();
        dag_state.accept_block_headers(dag_builder.block_headers(1..=NUM_ROUNDS), DataSource::Test);
        // A second header at a slot of round 20, with another payload.
        dag_state.accept_block_header(
            VerifiedBlockHeader::new_for_test(TestBlockHeader::new(20, 1).build()),
            DataSource::Test,
        );
        for transactions in dag_builder.transactions(1..=NUM_ROUNDS) {
            dag_state.add_transactions(transactions, DataSource::Test);
        }
        let subdags_and_commits = dag_builder.get_sub_dag_and_commits(1..=24);
        for (_, commit) in &subdags_and_commits {
            dag_state.add_commit(commit.clone());
        }
        // Only the commits led at rounds up to 19 are solid.
        dag_state.update_last_solid_subdag_base(subdags_and_commits[18].0.base.clone());
        dag_state.flush();

        // Rounds 18 and 20 but not 19, and a payload no header carries.
        let unknown_tx_ref = TransactionRef {
            round: 20,
            author: AuthorityIndex::new_for_test(0),
            transactions_commitment: TransactionsCommitment::MAX,
        };
        let tx_refs = dag_builder
            .block_headers(18..=18)
            .iter()
            .chain(&dag_builder.block_headers(20..=20))
            .map(|header| header.transaction_ref())
            .chain([unknown_tx_ref])
            .collect::<Vec<_>>();
        let mut live_block_refs = tx_refs
            .iter()
            .map(|tx_ref| dag_state.resolve_block_refs(tx_ref))
            .collect::<Vec<_>>();
        assert!(live_block_refs.pop().unwrap().is_empty());
        assert!(
            live_block_refs
                .iter()
                .all(|block_refs| block_refs.len() == 1)
        );
        live_block_refs.push(Vec::new());
        let mut found = vec![true; 8];
        found.push(false);
        assert_eq!(
            dag_state.resolve_block_refs_with_store(&tx_refs),
            live_block_refs
        );
        assert_eq!(
            dag_state.contains_verified_block_headers_for_transaction_refs(&tx_refs),
            found
        );
        assert_eq!(store_reads(&dag_state, "resolve_block_refs_with_store"), 0);

        let recovered = DagState::new(context, store);
        assert!(
            tx_refs
                .iter()
                .all(|tx_ref| recovered.resolve_block_refs(tx_ref).is_empty())
        );
        assert_eq!(
            recovered.resolve_block_refs_with_store(&tx_refs),
            live_block_refs
        );
        assert_eq!(
            recovered.contains_verified_block_headers_for_transaction_refs(&tx_refs),
            found
        );
    }

    /// Shards are evicted at the GC round even for an author without accepted
    /// headers.
    #[tokio::test]
    async fn test_shard_eviction_without_accepted_headers() {
        const NUM_ROUNDS: Round = 20;
        let (mut context, _) = Context::new_for_test(4);
        context.protocol_config.set_gc_depth_for_testing(3);
        let context = Arc::new(context);
        let mut dag_state = DagState::new(context, Arc::new(MemStore::new()));

        let author = AuthorityIndex::new_for_test(3);
        let shard_refs = (1..=NUM_ROUNDS)
            .map(|round| TransactionRef {
                round,
                author,
                transactions_commitment: TransactionsCommitment::MIN,
            })
            .collect::<Vec<_>>();
        for &transaction_ref in &shard_refs {
            dag_state.add_shard(VerifiedOwnShard {
                serialized_shard: Bytes::from_static(&[0u8; 8]),
                transaction_ref,
            });
        }
        let leader = BlockRef::new(
            NUM_ROUNDS,
            AuthorityIndex::new_for_test(0),
            BlockHeaderDigest::MIN,
        );
        dag_state.set_last_commit(TrustedCommit::new_for_test(
            1,
            CommitDigest::MIN,
            0,
            leader,
            vec![leader],
            vec![],
        ));

        dag_state.flush();

        let gc_round = dag_state.gc_round_for_last_commit();
        assert_eq!(gc_round, NUM_ROUNDS - 6);
        let cached_rounds = dag_state
            .get_cached_shards(&shard_refs)
            .into_iter()
            .zip(1..=NUM_ROUNDS)
            .filter_map(|(shard, round)| shard.map(|_| round))
            .collect::<Vec<_>>();
        assert_eq!(
            cached_rounds,
            (gc_round + 1..=NUM_ROUNDS).collect::<Vec<_>>()
        );
    }

    /// Ensures `flush()` performs eviction even when there is nothing to write,
    /// so changes in `last_solid_subdag_base` take effect.
    #[tokio::test]
    async fn test_flush_evicts_transactions_without_pending_writes() {
        telemetry_subscribers::init_for_testing();
        let num_authorities: u32 = 4;
        let (mut context, _) = Context::new_for_test(num_authorities as usize);
        const CACHED_ROUNDS: Round = 5;
        context.parameters.dag_state_cached_rounds = CACHED_ROUNDS;
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        let num_rounds: u32 = 200;
        let mut dag_builder = DagBuilder::new(context);
        dag_builder.layers(1..=num_rounds).build();
        let mut subdag_bases = vec![];
        let mut commits = vec![];
        for (subdag, commit) in dag_builder.get_sub_dag_and_commits(1..=num_rounds) {
            subdag_bases.push(subdag.base);
            commits.push(commit);
        }

        dag_state.accept_block_headers(dag_builder.block_headers(1..=num_rounds), DataSource::Test);
        for verified_transactions in dag_builder.transactions(1..=num_rounds) {
            dag_state.add_transactions(verified_transactions, DataSource::Test);
        }
        for commit in &commits {
            dag_state.add_commit(commit.clone());
        }

        // First flush before updating the solid base.
        dag_state.flush();

        let transactions_after_first_flush: usize = dag_state
            .recent_transactions_by_authority
            .iter()
            .map(BTreeMap::len)
            .sum();

        // Advance the solid base.
        dag_state.update_last_solid_subdag_base(subdag_bases.last().unwrap().clone());

        // Second flush: no pending writes, but the solid base has advanced.
        dag_state.flush();

        let transactions_after_second_flush: usize = dag_state
            .recent_transactions_by_authority
            .iter()
            .map(BTreeMap::len)
            .sum();

        // The second flush should evict additional transactions because the
        // solid base advanced.
        assert!(
            transactions_after_second_flush < transactions_after_first_flush,
            "Second flush should evict transactions when solid base advances. \
             Before: {transactions_after_first_flush}, after: {transactions_after_second_flush}"
        );
    }

    /// Ensures transaction eviction during fast sync does not depend on cached
    /// headers (so `recent_headers_refs_by_authority` may be empty).
    #[tokio::test]
    async fn test_fast_sync_transaction_eviction_without_headers() {
        telemetry_subscribers::init_for_testing();
        let num_authorities: u32 = 4;
        let (mut context, _) = Context::new_for_test(num_authorities as usize);
        const CACHED_ROUNDS: Round = 5;
        context.parameters.dag_state_cached_rounds = CACHED_ROUNDS;
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        let num_rounds: u32 = 200;
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=num_rounds).build();
        let mut subdag_bases = vec![];
        let mut commits = vec![];
        for (subdag, commit) in dag_builder.get_sub_dag_and_commits(1..=num_rounds) {
            subdag_bases.push(subdag.base);
            commits.push(commit);
        }

        // Simulate fast sync: add transactions and commits but no headers,
        // leaving recent_headers_refs_by_authority empty.
        for verified_transactions in dag_builder.transactions(1..=num_rounds) {
            dag_state.add_transactions(verified_transactions, DataSource::FastCommitSyncer);
        }
        for commit in &commits {
            dag_state.add_commit(commit.clone());
        }
        dag_state.update_last_solid_subdag_base(subdag_bases.last().unwrap().clone());
        // Set the fast sync flag. It is persisted on flush so
        // fast_sync_ongoing() returns true when eviction runs.
        dag_state.set_fast_sync_ongoing_flag(true);

        dag_state.flush();

        let total_cached: usize = dag_state
            .recent_transactions_by_authority
            .iter()
            .map(BTreeMap::len)
            .sum();

        let gc_depth = context.protocol_config.gc_depth();
        // Transactions are expected to be bounded by the GC window, not by
        // num_rounds.
        // With gc_round = last_solid_leader_round - gc_depth * 2, the cached
        // count is roughly authorities * 2 * gc_depth (plus a small margin for
        // leader-round alignment).
        let max_expected = num_authorities as usize * (2 * gc_depth as usize + 2);
        assert!(
            total_cached <= max_expected,
            "Expected cached transactions ({total_cached}) to be <= ~{max_expected}; \
             would be {} without eviction (authorities * rounds)",
            num_authorities as usize * num_rounds as usize,
        );
    }

    #[tokio::test]
    async fn test_accept_block_not_panics_when_timestamp_is_ahead() {
        // GIVEN
        let context = Arc::new(Context::new_for_test(4).0);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);
        // Set a timestamp for the block that is ahead of the current time
        let block_timestamp = context.clock.timestamp_utc_ms() + 5_000;
        let block = VerifiedBlockHeader::new_for_test(
            TestBlockHeader::new(10, 0)
                .set_timestamp_ms(block_timestamp)
                .build(),
        );
        // Try to accept the block - it should not panic
        dag_state.accept_block_header(block, DataSource::Test);
    }

    #[tokio::test]
    async fn test_skip_acknowledgments_all_empty_transactions() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context, store);

        // Create test blocks for round 1 ~ 10
        let num_rounds: u32 = 10;
        let num_authorities: u8 = 4;
        let mut blocks = Vec::new();
        // create blocks
        for round in 1..=num_rounds {
            for author in 0..num_authorities {
                let block =
                    VerifiedBlock::new_for_test(TestBlockHeader::new(round, author).build());
                blocks.push(block);
            }
        }

        // add transactions for all blocks
        blocks.into_iter().for_each(|block| {
            dag_state.add_transactions(block.verified_transactions, DataSource::Test);
        });

        assert!(dag_state.pending_acknowledgments.is_empty());
    }

    #[tokio::test]
    async fn test_skip_acknowledgments_some_contain_transactions() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut encoder = create_encoder(&context);
        let mut dag_state = DagState::new(context.clone(), store);

        // Create test blocks for round 1 ~ 10
        let num_rounds: u32 = 10;
        let num_authorities: u8 = 4;
        // create blocks
        let mut block_refs_with_transactions = Vec::new();
        for round in 1..=num_rounds {
            for author in 0..num_authorities {
                let block_ref = BlockRef::new(round, author.into(), BlockHeaderDigest::default());
                let transactions = if round > 5 {
                    block_refs_with_transactions.push(block_ref);
                    vec![Transaction::random_transaction(64)]
                } else {
                    vec![]
                };
                let serialized = Transaction::serialize(&transactions).unwrap();
                let transaction_commitment =
                    TransactionsCommitment::compute_transactions_commitment(
                        &serialized,
                        &context,
                        &mut encoder,
                    )
                    .unwrap();
                let verified_transaction = CommitmentVerifiedTransactions::new(
                    transactions,
                    TransactionRef::new(block_ref, transaction_commitment),
                    Some(block_ref.digest),
                    serialized,
                );
                dag_state.add_transactions(verified_transaction, DataSource::Test);
            }
        }
        assert_eq!(
            dag_state.pending_acknowledgments.len(),
            block_refs_with_transactions.len()
        );
        for block_ref in block_refs_with_transactions.iter() {
            assert!(dag_state.pending_acknowledgments.contains(block_ref));
        }
    }

    #[tokio::test]
    async fn test_evict_pending_commit_votes() {
        let (context, _) = Context::new_for_test(4);
        let gc_depth = context.protocol_config.gc_depth();
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store);

        // The threshold is driven by `last_known_quorum_commit_index`,
        // which `Core` would normally push from `CommitVoteMonitor`.
        let quorum: CommitIndex = 500;
        dag_state.set_last_known_quorum_commit_index(quorum);

        let gc_threshold = quorum.saturating_sub(gc_depth);
        let lowest_kept = gc_threshold + 1;
        let highest = lowest_kept + 5;
        let votes: Vec<CommitRef> = (1..=highest)
            .map(|i| CommitRef::new(i, CommitDigest::MIN))
            .collect();
        dag_state.update_pending_commit_votes(votes);
        assert_eq!(dag_state.pending_commit_votes.len(), highest as usize);

        dag_state.evict_pending_commit_votes();

        let kept: Vec<CommitIndex> = dag_state
            .pending_commit_votes
            .iter()
            .map(|v| v.index)
            .collect();
        assert_eq!(kept, (lowest_kept..=highest).collect::<Vec<_>>());

        // Field defaults to GENESIS_COMMIT_INDEX (= 0): saturating sub gives 0,
        // pivot = (1, MIN), so all index >= 1 are kept (no real eviction).
        let mut unset = DagState::new(context, Arc::new(MemStore::new()));
        let votes: Vec<CommitRef> = (1..=10)
            .map(|i| CommitRef::new(i, CommitDigest::MIN))
            .collect();
        unset.update_pending_commit_votes(votes);
        unset.evict_pending_commit_votes();
        assert_eq!(unset.pending_commit_votes.len(), 10);
    }

    fn block_ref(round: Round, author: u8) -> BlockRef {
        BlockRef::new(round, author.into(), BlockHeaderDigest::MIN)
    }

    /// DagState of a 4-authority committee whose threshold clock is at
    /// `round`.
    fn dag_state_at_round(round: Round) -> DagState {
        let (context, _) = Context::new_for_test(4);
        let mut dag_state = DagState::new(Arc::new(context), Arc::new(MemStore::new()));
        for author in 0..4u8 {
            dag_state
                .threshold_clock
                .add_block_header(block_ref(round - 1, author));
        }
        assert_eq!(dag_state.threshold_clock_round(), round);
        dag_state
    }

    #[tokio::test]
    async fn take_acknowledgments_skips_deferred_refs() {
        let mut dag_state = dag_state_at_round(5);

        // Eligible: rounds 1..=4 × 4 authors (16). Above clock: round 6 × 4 authors.
        let mut seeded = Vec::new();
        for round in 1..=4u32 {
            for author in 0..4u8 {
                seeded.push(block_ref(round, author));
            }
        }
        for author in 0..4u8 {
            seeded.push(block_ref(6, author));
        }
        dag_state.set_pending_acknowledgments(seeded);

        // Defer the refs of authors 1 and 3.
        let deferred: BTreeSet<BlockRef> = (1..=4u32)
            .flat_map(|round| [block_ref(round, 1), block_ref(round, 3)])
            .collect();
        let taken = dag_state.take_acknowledgments(5, 1024, &deferred);
        assert_eq!(taken.len(), 8, "2 authors × 4 eligible rounds");
        assert!(
            taken
                .iter()
                .all(|ack| !deferred.contains(ack) && ack.round < 5)
        );
        assert_eq!(
            dag_state
                .context
                .metrics
                .node_metrics
                .adaptive_ack_acks_deferred
                .get(),
            8
        );

        // Deferred refs and round-6 refs stay pending.
        for ack in &deferred {
            assert!(dag_state.pending_acknowledgments().contains(ack));
        }
        for author in 0..4u8 {
            assert!(
                dag_state
                    .pending_acknowledgments()
                    .contains(&block_ref(6, author))
            );
        }

        // Nothing deferred + capped limit: exactly `limit` returned.
        let taken_limited = dag_state.take_acknowledgments(5, 3, &BTreeSet::new());
        assert_eq!(taken_limited.len(), 3);

        // Nothing deferred, no cap: drains the remaining 5 deferred refs;
        // round-6 refs stay pending (above clock_round).
        let taken_rest = dag_state.take_acknowledgments(5, 1024, &BTreeSet::new());
        assert_eq!(taken_rest.len(), 5);
        for author in 0..4u8 {
            assert!(
                dag_state
                    .pending_acknowledgments()
                    .contains(&block_ref(6, author))
            );
        }
    }

    /// Recovery loads into the DAG state only transactions above the evicted
    /// round, so a flush before the first solid commit must keep that round.
    #[tokio::test]
    async fn test_flush_after_recovery_keeps_evicted_transaction_rounds() {
        telemetry_subscribers::init_for_testing();
        let (mut context, _) = Context::new_for_test(4);
        context.parameters.dag_state_cached_rounds = 5;
        context.protocol_config.set_gc_depth_for_testing(2);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let mut dag_state = DagState::new(context.clone(), store.clone());

        let num_rounds: u32 = 50;
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=num_rounds).build();
        dag_state.accept_block_headers(dag_builder.block_headers(1..=num_rounds), DataSource::Test);
        for verified_transactions in dag_builder.transactions(1..=num_rounds) {
            dag_state.add_transactions(verified_transactions, DataSource::Test);
        }
        for (_, commit) in dag_builder.get_sub_dag_and_commits(1..=num_rounds) {
            dag_state.add_commit(commit);
        }
        dag_state.flush();
        drop(dag_state);

        let mut dag_state = DagState::new(context, store);
        let recovered_rounds = dag_state.evicted_transaction_rounds.clone();
        assert!(recovered_rounds.iter().all(|&round| round > GENESIS_ROUND));

        dag_state.flush();

        assert_eq!(dag_state.evicted_transaction_rounds, recovered_rounds);
    }

    /// Rounds of blocks that `flushed_dag_state` accepts and flushes.
    const FLUSHED_ROUNDS: Round = 20;

    /// A DAG state that accepted rounds 1 to `FLUSHED_ROUNDS`, committed them
    /// and flushed, which leaves the headers and payloads at or below the
    /// evicted rounds only in `store`.
    fn flushed_dag_state(store: Arc<MemStore>) -> (DagState, DagBuilder) {
        let (mut context, _) = Context::new_for_test(4);
        context.protocol_config.set_gc_depth_for_testing(5);
        context.parameters.dag_state_cached_rounds = 5;
        let context = Arc::new(context);
        let mut dag_state = DagState::new(context.clone(), store);
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=FLUSHED_ROUNDS).build();
        dag_state.accept_block_headers(
            dag_builder.block_headers(1..=FLUSHED_ROUNDS),
            DataSource::Test,
        );
        for verified_transactions in dag_builder.transactions(1..=FLUSHED_ROUNDS) {
            dag_state.add_transactions(verified_transactions, DataSource::Test);
        }
        let subdags_and_commits = dag_builder.get_sub_dag_and_commits(1..=FLUSHED_ROUNDS);
        for (_, commit) in &subdags_and_commits {
            dag_state.add_commit(commit.clone());
        }
        let (last_subdag, _) = subdags_and_commits.last().unwrap();
        dag_state.update_last_solid_subdag_base(last_subdag.base.clone());
        dag_state.flush();
        // Callers ask for refs on both sides of the evicted round, up to
        // `FLUSHED_ROUNDS - 2` above it.
        for (authority, _) in context.committee.authorities() {
            let evicted_round = dag_state.evicted_header_round(authority);
            assert!((1..FLUSHED_ROUNDS - 2).contains(&evicted_round));
            assert_eq!(
                dag_state.evicted_transaction_round(authority),
                evicted_round
            );
        }
        (dag_state, dag_builder)
    }

    fn store_reads(dag_state: &DagState, method: &str) -> u64 {
        dag_state
            .context
            .metrics
            .node_metrics
            .dag_state_store_read_count
            .with_label_values(&[method])
            .get()
    }

    /// After fast sync, the reload sends a `NewHeader` message for each
    /// reloaded header in round order, with the commitment of every header it
    /// acknowledges.
    #[tokio::test]
    async fn reinitialize_reports_commitments_of_acknowledged_headers() {
        // GIVEN a flushed DAG state where each header above round 1
        // acknowledges every header of the round before.
        let (mut dag_state, dag_builder) = flushed_dag_state(Arc::new(MemStore::new()));
        let commitments: BTreeMap<BlockRef, TransactionsCommitment> = dag_builder
            .block_headers(1..=FLUSHED_ROUNDS)
            .iter()
            .map(|header| (header.reference(), header.transactions_commitment()))
            .collect();
        let (sender, mut receiver) = monitored_mpsc::channel("cordial_knowledge", 1000);
        let (eviction_sender, _eviction_receiver) = watch::channel(EvictionRounds::default());
        dag_state.set_cordial_knowledge_senders(sender, eviction_sender);

        // WHEN the DAG state is reinitialized.
        dag_state.reinitialize();

        // THEN every reloaded header is reported once, in round order, with
        // every acknowledged commitment.
        let mut reported = Vec::new();
        let mut checked_acknowledgments = 0;
        while let Ok(message) = receiver.try_recv() {
            let CordialKnowledgeMessage::NewHeader {
                header,
                ack_transactions_commitments,
            } = message
            else {
                continue;
            };
            reported.push(header.reference());
            for (acknowledgment, commitment) in header
                .acknowledgments()
                .iter()
                .zip(&ack_transactions_commitments)
            {
                assert_eq!(
                    *commitment,
                    commitments.get(acknowledgment).copied(),
                    "{} acknowledges {acknowledgment}",
                    header.reference()
                );
                checked_acknowledgments += 1;
            }
        }
        assert!(reported.is_sorted());
        assert_eq!(reported.len(), dag_state.recent_block_headers.len());
        assert!(checked_acknowledgments > 0);
    }
}
