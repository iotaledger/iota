// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    iter,
    ops::Range,
    sync::Arc,
    time::Duration,
    vec,
};

use iota_macros::fail_point;
#[cfg(test)]
use iota_metrics::monitored_mpsc::{UnboundedReceiver, unbounded_channel};
use iota_metrics::monitored_scope;
use itertools::Itertools as _;
use parking_lot::RwLock;
use starfish_config::{AuthorityIndex, ProtocolKeyPair};
#[cfg(test)]
use starfish_config::{Stake, local_committee_and_keys};
use tokio::{
    sync::{broadcast, watch},
    time::Instant,
};
use tracing::{debug, error, info, instrument, trace, warn};

#[cfg(test)]
use crate::storage::Store;
#[cfg(test)]
use crate::storage::rocksdb_store::RocksDBStore;
#[cfg(test)]
use crate::{CommitConsumer, CommittedSubDag, TransactionClient, storage::mem_store::MemStore};
use crate::{
    Transaction,
    acknowledgment_stats::AcknowledgmentStats,
    authority_set::AuthoritySet,
    block_header::{
        BlockHeader, BlockHeaderAPI, BlockHeaderV2, BlockRef, BlockTimestampMs,
        CommitmentVerifiedTransactions, GENESIS_ROUND, Round, SignedBlockHeader, Slot, StrongVote,
        TransactionsCommitment, VerifiedBlock, VerifiedBlockHeader, VerifiedOwnShard,
    },
    block_manager::BlockManager,
    block_rate_limiter::BlockRateLimiter,
    commit::{CommitAPI, PendingSubDag},
    commit_observer::{CommitObserver, CommittedSubDagSource},
    commit_syncer::fast::FastSyncOutput,
    commit_vote_monitor::CommitVoteMonitor,
    committer::Committer,
    context::Context,
    dag_state::{DagState, DataSource},
    encoder::{ShardEncoder, create_encoder},
    error::{ConsensusError, ConsensusResult},
    leader_schedule::LeaderSchedule,
    stake_aggregator::{QuorumThreshold, StakeAggregator},
    transaction::TransactionConsumer,
    transaction_ref::TransactionRef,
};

pub(crate) struct Core {
    context: Arc<Context>,
    /// The consumer to use in order to pull transactions to be included for the
    /// next proposals
    transaction_consumer: TransactionConsumer,
    /// How soon voters acknowledge blocks; chooses our leader blocks'
    /// acknowledgments.
    acknowledgment_stats: AcknowledgmentStats,
    /// The block manager which is responsible for keeping track of the DAG
    /// dependencies when processing new blocks and accept them or suspend
    /// if we are missing their causal history
    block_manager: BlockManager,
    /// Whether there is a quorum of 2f+1 subscribers waiting for new blocks
    /// proposed by this authority. Core stops proposing new blocks when
    /// there is not enough subscribers, because new proposed blocks will
    /// not be sufficiently propagated to the network.
    quorum_subscribers_exists: bool,

    /// Used to make commit decisions for leader blocks in the dag.
    committer: Committer,
    /// The last new round for which core has sent out a signal.
    last_signaled_round: Round,
    /// The blocks of the last included ancestors per authority. This vector is
    /// basically used as a watermark in order to include in the next block
    /// proposal only ancestors of higher rounds. By default, is initialised
    /// with `None` values.
    last_included_ancestors: Vec<Option<BlockRef>>,
    /// The last decided leader returned from the committer. Important
    /// to note that this does not signify that the leader has been
    /// persisted yet as it still has to go through CommitObserver and
    /// persist the commit in store. On recovery/restart
    /// the last_finalized_leader will be set to the last_commit leader in dag
    /// state.
    last_finalized_leader: Slot,
    /// The consensus leader schedule to be used to resolve the leader for a
    /// given round.
    leader_schedule: Arc<LeaderSchedule>,
    /// The commit observer is responsible for observing the commits and
    /// collecting
    /// + sending subdags over the consensus output channel.
    commit_observer: CommitObserver,
    /// Sender of outgoing signals from Core.
    signals: CoreSignals,
    /// The keypair to be used for block signing
    block_signer: ProtocolKeyPair,
    /// Keeping track of state of the DAG, including blocks, commits and last
    /// committed rounds.
    dag_state: Arc<RwLock<DagState>>,
    /// The last known round for which the node has proposed. Any proposal
    /// should be for a round > of this. This is currently being used to
    /// avoid equivocations during a node recovering from amnesia. When value is
    /// None it means that the last block sync mechanism is enabled, but it
    /// hasn't been initialised yet.
    last_known_proposed_round: Option<Round>,
    /// Encoder is used to encode transactions into a longer vector of shards
    encoder: Box<dyn ShardEncoder + Send + Sync>,
    commit_vote_monitor: Arc<CommitVoteMonitor>,
    /// Clock round for which the wait for a strong-vote quorum has timed out.
    /// Any subsequent block-creation attempt at that same round skips the
    /// strong-vote quorum check, regardless of the reason that triggered it.
    strong_vote_timed_out_round: Option<Round>,
    /// Clock round of the last forced block-creation attempt. Any subsequent
    /// attempt at that same round is forced too: a forced attempt ends without
    /// a block when the parent round has no quorum without authorities excluded
    /// for equivocating, nor with those of their blocks that blocks at that
    /// round have as parents, and the leader timeout does not fire again.
    forced_proposal_round: Option<Round>,
    /// First moment in the current clock round at which the ordinary (base
    /// Starfish) propose condition was satisfied. Used to measure the extra
    /// wait imposed by StarfishSpeed's strong-vote condition.
    ordinary_propose_ready_at: Option<(Round, Instant)>,
    /// Rate limiter for own proposals: sustained rate of one block per
    /// `min_block_delay`, with burst budget accrued while waiting on the
    /// network, so a validator that fell behind catches up on rounds instead
    /// of skipping them.
    proposal_rate_limiter: BlockRateLimiter,
}

#[derive(Eq, PartialEq, Copy, Clone, Debug)]
pub(crate) enum ReasonToCreateBlock {
    MinBlockDelayTimeout,
    AddBlock,
    AddBlockHeader,
    SoftTimeout,
    /// A round the threshold clock passed before we proposed in it.
    CatchUp,
    MaxLeaderTimeout,
    Recover,
    QuorumSubscribersExist,
    KnownLastBlock,
    FastSyncComplete,
}

impl ReasonToCreateBlock {
    fn label(&self) -> &'static str {
        match self {
            ReasonToCreateBlock::MinBlockDelayTimeout => "MinBlockDelayTimeout",
            ReasonToCreateBlock::AddBlock => "AddBlock",
            ReasonToCreateBlock::MaxLeaderTimeout => "MaxLeaderTimeout",
            ReasonToCreateBlock::AddBlockHeader => "AddBlockHeader",
            ReasonToCreateBlock::SoftTimeout => "SoftTimeout",
            ReasonToCreateBlock::CatchUp => "CatchUp",
            ReasonToCreateBlock::Recover => "Recover",
            ReasonToCreateBlock::QuorumSubscribersExist => "QuorumSubscribersExist",
            ReasonToCreateBlock::KnownLastBlock => "KnownLastBlock",
            ReasonToCreateBlock::FastSyncComplete => "FastSyncComplete",
        }
    }

    // Some reason are forcing block creation, bypassing several checks such as
    // existence of a leader in quorum round and min timeout
    fn is_forced(&self) -> bool {
        match self {
            ReasonToCreateBlock::MinBlockDelayTimeout => false,
            ReasonToCreateBlock::AddBlock => false,
            ReasonToCreateBlock::MaxLeaderTimeout => true,
            ReasonToCreateBlock::AddBlockHeader => false,
            ReasonToCreateBlock::SoftTimeout => false,
            ReasonToCreateBlock::CatchUp => true,
            ReasonToCreateBlock::Recover => true,
            ReasonToCreateBlock::QuorumSubscribersExist => true,
            ReasonToCreateBlock::KnownLastBlock => true,
            ReasonToCreateBlock::FastSyncComplete => false,
        }
    }
}

/// Rounds below `clock_round` to propose for after the clock passed them:
/// above our last proposal, above the round peers know we proposed in and
/// above the approximate quorum commit round.
fn skipped_rounds_to_propose(
    clock_round: Round,
    last_proposed_round: Round,
    last_known_proposed_round: Round,
    approx_quorum_commit_round: Round,
) -> Range<Round> {
    let first = last_proposed_round
        .max(last_known_proposed_round)
        .max(approx_quorum_commit_round)
        .saturating_add(1);
    first..clock_round
}

/// Reason a proposal attempt was skipped, either in `Core::should_propose`, by
/// the rate limiter in `Core::try_new_block`, or for want of a parent-round
/// quorum without authorities excluded for equivocating. Used as the `reason` label on
/// the `core_skipped_proposals` metric. Keeping the variants in one enum makes
/// the label space disjoint and centrally visible. Variant data is the
/// per-reason context interpolated into the corresponding `debug!` line.
///
/// The "already proposed at this round" branch is intentionally not modeled
/// here: it fires on every block accepted in a round we have already proposed
/// in, which is a normal high-rate event. Counting and logging it would drown
/// the genuinely interesting reasons below.
#[derive(Clone, Copy)]
pub(crate) enum SkipProposalReason {
    NoQuorumSubscriber,
    NoLastKnownProposedRound,
    HigherLastKnownProposedRound { last_known: Round },
    BehindQuorumCommitRound { approx_quorum: Round },
    BlockRateLimited,
    NoParentQuorumWithoutExcluded,
}

impl SkipProposalReason {
    fn label(self) -> &'static str {
        match self {
            Self::NoQuorumSubscriber => "no_quorum_subscriber",
            Self::NoLastKnownProposedRound => "no_last_known_proposed_round",
            Self::HigherLastKnownProposedRound { .. } => "higher_last_known_proposed_round",
            Self::BehindQuorumCommitRound { .. } => "behind_quorum_commit_round",
            Self::BlockRateLimited => "block_rate_limited",
            Self::NoParentQuorumWithoutExcluded => "no_parent_quorum_without_excluded",
        }
    }
}

impl Core {
    pub(crate) fn new(
        context: Arc<Context>,
        leader_schedule: Arc<LeaderSchedule>,
        transaction_consumer: TransactionConsumer,
        block_manager: BlockManager,
        quorum_subscribers_exists: bool,
        commit_observer: CommitObserver,
        signals: CoreSignals,
        block_signer: ProtocolKeyPair,
        dag_state: Arc<RwLock<DagState>>,
        sync_last_known_own_block: bool,
        commit_vote_monitor: Arc<CommitVoteMonitor>,
    ) -> Self {
        let last_finalized_leader = dag_state.read().last_commit_leader();
        let committer = Committer::new(context.clone(), leader_schedule.clone(), dag_state.clone());

        // Recover the last proposed block
        let last_proposed_block_header = dag_state.read().get_last_proposed_block_header();

        let last_signaled_round = last_proposed_block_header.round();

        // Recover the last included ancestor rounds based on the last proposed block.
        // That will allow to perform the next block proposal by using ancestor
        // blocks of higher rounds and avoid re-including blocks that have been
        // already included in the last (or earlier) block proposal.
        // This is only strongly guaranteed for a quorum of ancestors. It is still
        // possible to re-include a block from an authority which hadn't been
        // added as part of the last proposal hence its latest included ancestor
        // is not accurately captured here. This is considered a small deficiency,
        // and it mostly matters just for this next proposal without any actual
        // penalties in performance or block proposal.
        let mut last_included_ancestors = vec![None; context.committee.size()];
        for ancestor in last_proposed_block_header.ancestors() {
            last_included_ancestors[ancestor.author] = Some(*ancestor);
        }

        let min_propose_round = if sync_last_known_own_block {
            None
        } else {
            // if the sync is disabled then we practically don't want to impose any
            // restriction.
            Some(0)
        };

        let encoder = create_encoder(&context);

        // Seed the rate limiter from own recent blocks so a quick restart does
        // not grant a fresh burst budget. Looking back `burst` rounds captures
        // the recent own blocks that still affect the state; replaying blocks
        // older than the window is harmless (the limiter absorbs them).
        let burst = context.parameters.block_rate_burst();
        let mut proposal_rate_limiter =
            BlockRateLimiter::new(context.parameters.min_block_delay, burst);
        let lookback_start = last_signaled_round.saturating_sub(burst as Round);
        for header in dag_state
            .read()
            .get_cached_block_headers_since_round(context.own_index, lookback_start)
        {
            proposal_rate_limiter.record(header.timestamp_ms());
        }

        Self {
            acknowledgment_stats: AcknowledgmentStats::new(context.committee.size()),
            context,
            last_signaled_round,
            last_included_ancestors,
            last_finalized_leader,
            leader_schedule,
            transaction_consumer,
            block_manager,
            quorum_subscribers_exists,
            committer,
            commit_observer,
            signals,
            block_signer,
            dag_state,
            last_known_proposed_round: min_propose_round,
            encoder,
            commit_vote_monitor,
            strong_vote_timed_out_round: None,
            forced_proposal_round: None,
            ordinary_propose_ready_at: None,
            proposal_rate_limiter,
        }
        .recover()
    }

    fn recover(mut self) -> Self {
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::recover"])
            .start_timer();
        // Check ancestor timestamps
        let ancestor_block_headers = self
            .dag_state
            .read()
            .get_last_cached_block_header_per_authority(Round::MAX);
        let max_ancestor_timestamp = ancestor_block_headers
            .iter()
            .fold(0, |ts, (b, _)| ts.max(b.timestamp_ms()));
        let wait_ms = max_ancestor_timestamp.saturating_sub(self.context.clock.timestamp_utc_ms());

        // NEW mode: no waiting on timestamp drift
        if wait_ms > 0 {
            info!(
                "Median based timestamp is enabled. Will not wait for {} ms while recovering ancestors from storage",
                wait_ms
            );
        }

        // Try to commit and propose, since they may not have run after the last write
        // to storage. The returned committed subdags and missing transaction
        // refs can be ignored as the missing transactions will be fetched by the
        // periodic transactions' synchronizer.
        self.try_commit(CommittedSubDagSource::Recover).unwrap();
        let last_own_non_genesis_block =
            match self.try_propose(ReasonToCreateBlock::Recover).unwrap() {
                (Some(block), _) => Some(block),
                (None, _) => {
                    if let Some(last_proposed_block) =
                        self.dag_state.read().get_last_own_non_genesis_block()
                    {
                        // if no new block proposed then just re-broadcast the last proposed one to
                        // ensure liveness.
                        self.signals.new_block(last_proposed_block.clone()).unwrap();
                        Some(last_proposed_block)
                    } else {
                        None
                    }
                }
            };

        // Try to set up leader timeout if needed.
        // This needs to be called after try_commit() and try_propose(), which may
        // have advanced the threshold clock round.
        self.try_signal_new_round();

        info!(
            "Core recovery completed with last proposed (non-genesis) block {:?}",
            last_own_non_genesis_block.map(|b| b.verified_block_header)
        );

        self
    }

    /// Processes the provided blocks and accepts them if possible when their
    /// causal history exists. The method also uses the input bool variable if
    /// this call is known to be about not old blocks. The method returns:
    /// - The references of ancestors missing their block
    /// - The references of committed transactions that are missing
    #[tracing::instrument("consensus_add_blocks", skip_all)]
    pub(crate) fn add_blocks(
        &mut self,
        blocks: Vec<VerifiedBlock>,
        source: DataSource,
    ) -> ConsensusResult<(
        BTreeSet<BlockRef>,
        BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
    )> {
        let _scope = monitored_scope("Core::add_blocks");
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::add_blocks"])
            .start_timer();
        self.context
            .metrics
            .node_metrics
            .core_add_blocks_batch_size
            .observe(blocks.len() as f64);
        let (accepted_blocks_headers, missing_block_refs) =
            self.block_manager.try_accept_blocks(blocks, source);

        self.record_strong_blame_metrics(&accepted_blocks_headers);
        self.record_acknowledgment_stats(&accepted_blocks_headers);

        let missing_committed_txns = if !accepted_blocks_headers.is_empty() {
            trace!(
                "Accepted block headers: {}",
                accepted_blocks_headers
                    .iter()
                    .map(|b| b.reference().to_string())
                    .join(",")
            );

            // Try to commit the new blocks if possible.
            let (_subdags, new_missing_committed_txns) =
                self.try_commit(CommittedSubDagSource::Consensus)?;

            // Try to propose now since there are new blocks accepted.
            self.try_propose(ReasonToCreateBlock::AddBlock)?;

            // Now set up leader timeout if needed.
            // This needs to be called after try_commit() and try_propose(), which may
            // have advanced the threshold clock round.
            self.try_signal_new_round();

            new_missing_committed_txns
        } else {
            BTreeMap::new()
        };

        if !missing_block_refs.is_empty() {
            trace!(
                "Missing block refs: {}",
                missing_block_refs.iter().map(|b| b.to_string()).join(", ")
            );
        }
        Ok((missing_block_refs, missing_committed_txns))
    }

    /// Processes the provided block headers and accepts them if possible when
    /// their causal history exists. The method returns:
    /// - The references of ancestors missing their block header
    /// - The references of committed transactions that are missing
    #[tracing::instrument(skip_all)]
    pub(crate) fn add_block_headers(
        &mut self,
        block_headers: Vec<VerifiedBlockHeader>,
        source: DataSource,
    ) -> ConsensusResult<(
        BTreeSet<BlockRef>,
        BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
    )> {
        let _scope = monitored_scope("Core::add_block_headers");
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::add_block_headers"])
            .start_timer();
        self.context
            .metrics
            .node_metrics
            .core_add_block_headers_batch_size
            .observe(block_headers.len() as f64);
        let (accepted_block_headers, missing_block_refs) = self
            .block_manager
            .try_accept_block_headers(block_headers, source);

        self.record_strong_blame_metrics(&accepted_block_headers);
        self.record_acknowledgment_stats(&accepted_block_headers);

        let missing_committed_txns = if !accepted_block_headers.is_empty() {
            trace!(
                "Accepted block headers: {}",
                accepted_block_headers
                    .iter()
                    .map(|b| b.reference().to_string())
                    .join(",")
            );

            // Try to commit the new blocks if possible.
            let (_subdags, new_missing_committed_txns) =
                self.try_commit(CommittedSubDagSource::Consensus)?;

            // Try to propose now since there are new blocks accepted.
            self.try_propose(ReasonToCreateBlock::AddBlockHeader)?;

            // Now set up leader timeout if needed.
            // This needs to be called after try_commit() and try_propose(), which may
            // have advanced the threshold clock round.
            self.try_signal_new_round();

            new_missing_committed_txns
        } else {
            BTreeMap::new()
        };

        if !missing_block_refs.is_empty() {
            trace!(
                "Missing block refs: {}",
                missing_block_refs.iter().map(|b| b.to_string()).join(", ")
            );
        }
        Ok((missing_block_refs, missing_committed_txns))
    }

    /// Adds transactions to the DAG state. This is called when transactions are
    /// fetched from peers.
    pub(crate) fn add_transactions(
        &mut self,
        transactions: Vec<CommitmentVerifiedTransactions>,
        source: DataSource,
    ) -> ConsensusResult<()> {
        let _scope = monitored_scope("Core::add_transactions");
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::add_transactions"])
            .start_timer();

        // Add transactions to the dag state.
        let mut dag_state_guard = self.dag_state.write();
        for transaction in transactions {
            dag_state_guard.add_transactions(transaction, source);
        }
        // Safe to drop the guard here as the write/read locks will be acquired in
        // commit_observer
        drop(dag_state_guard);

        // After adding transactions, some pending subdags might be committable.
        // Commit observer is called with an empty vector of new leaders to check if all
        // transactions are available for any currently pending subdags, without
        // creating any new commits.
        self.commit_observer
            .handle_committed_leaders(Vec::new(), CommittedSubDagSource::Consensus)?;

        Ok(())
    }

    /// Adds shards to the DAG state. The proof is assumed to be already checked
    pub(crate) fn add_shards(
        &mut self,
        serialized_shards: Vec<VerifiedOwnShard>,
    ) -> ConsensusResult<()> {
        let _scope = monitored_scope("Core::add_shards");
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::add_shards"])
            .start_timer();

        // Add shards to the dag state.
        let mut dag_state_guard = self.dag_state.write();
        for serialized_shard in serialized_shards {
            dag_state_guard.add_shard(serialized_shard);
        }
        // Safe to drop the guard here as the write/read locks will be acquired in
        // commit_observer
        drop(dag_state_guard);
        Ok(())
    }

    /// Adds the block headers and transactions of commits fetched by the
    /// regular commit syncer. Returns the same as `add_block_headers`.
    /// Only for headers of commits with verified votes: they skip the
    /// one-header-per-slot cap and the far-future round bound.
    #[tracing::instrument(skip_all)]
    pub(crate) fn add_commit_sync_headers_and_transactions(
        &mut self,
        block_headers: Vec<VerifiedBlockHeader>,
        transactions: Vec<CommitmentVerifiedTransactions>,
    ) -> ConsensusResult<(
        BTreeSet<BlockRef>,
        BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
    )> {
        let _scope = monitored_scope("Core::add_commit_sync_headers_and_transactions");

        // Add the transactions first: accepting the headers can create commits that need
        // them.
        if !transactions.is_empty() {
            self.add_transactions(transactions, DataSource::CommitSyncer)?;
        }

        self.add_block_headers(block_headers, DataSource::CommitSyncer)
    }

    /// Handle committed subdags from fast sync.
    /// First stores the commits, transactions in DagState, then processes the
    /// subdags. Also updates the leader schedule from commits that contain
    /// reputation scores.
    ///
    /// This method follows a similar flow to `try_commit`:
    /// 1. Store commits and transactions in DagState
    /// 2. For commits with reputation scores, update leader schedule and store CommitInfo
    /// 3. Flush to storage
    /// 4. Process subdags via commit_observer
    ///
    /// Commits must be stored so that recovery/reinitialization can rebuild
    /// the Linearizer's transaction acknowledgment tracker.
    /// Transactions must be stored so they are available for recovery and
    /// cache.
    pub(crate) fn handle_committed_sub_dags_from_fast_sync(
        &mut self,
        output: FastSyncOutput,
    ) -> ConsensusResult<()> {
        let FastSyncOutput {
            commits,
            committed_subdags,
            voting_block_headers,
        } = output;
        let _scope = monitored_scope("Core::handle_committed_sub_dags_from_fast_sync");
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::handle_committed_sub_dags_from_fast_sync"])
            .start_timer();
        // First, store commits and transactions in DagState
        {
            let mut dag_state = self.dag_state.write();
            // Store commits for recovery and track those with reputation scores
            for commit in &commits {
                // Update leader schedule for commits with reputation scores.
                // This mirrors the flow in try_commit where update_leader_schedule is called
                // when commits_until_update reaches 0.
                let reputation_scores = commit.reputation_scores();
                if !reputation_scores.is_empty() {
                    // update_from_commit_scores will:
                    // 1. Add commit_info for previous commit index to DagState
                    // 2. Update leader swap table
                    // 3. Update metrics
                    self.leader_schedule.update_from_commit_scores(
                        &mut dag_state,
                        commit.index(),
                        reputation_scores,
                    )?;
                }

                dag_state.add_commit(commit.clone());
            }

            // Store transactions for each subdag
            for subdag in &committed_subdags {
                for transactions in &subdag.transactions {
                    dag_state.add_transactions(transactions.clone(), DataSource::FastCommitSyncer);
                }
            }

            // Store voting block headers for later use when serving fetch_commits requests
            dag_state.add_voting_block_headers(voting_block_headers);
            dag_state.set_fast_sync_ongoing_flag(true);
        }

        // After a positive commit advance, refresh the quorum commit index
        // on `DagState` so the eviction inside `flush()` is bounded.
        let quorum_commit_index = self.commit_vote_monitor.quorum_commit_index();

        // Flush commits to storage so they're available for
        // get_block_refs_for_recent_commits when close-to-quorum mode
        // triggers header fetching.
        {
            let mut dag_state = self.dag_state.write();
            dag_state.set_last_known_quorum_commit_index(quorum_commit_index);
            dag_state.flush();
        }

        // Then process subdags as usual
        self.commit_observer.finalize_and_send_solid_subdags(
            &[],
            &committed_subdags,
            CommittedSubDagSource::FastCommitSyncer,
        )
    }

    /// Rebuilds the consensus components from storage and `block_headers`
    /// when fast sync ends, so that regular sync can take over, then proposes
    /// a block if one is due and signals the current round. `block_headers`
    /// should cover the `dag_state_cached_rounds` window.
    ///
    /// # Errors
    ///
    /// Fails if reading the stored commits fails or the node is shutting down.
    pub(crate) async fn reinitialize_components(
        &mut self,
        mut block_headers: Vec<VerifiedBlockHeader>,
    ) -> ConsensusResult<()> {
        let _scope = monitored_scope("Core::reinitialize_components");
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::reinitialize_components"])
            .start_timer();
        info!(
            "Reinitializing components with {} block headers",
            block_headers.len(),
        );
        // Ancestors and acknowledgments are in earlier rounds, so in round order
        // each header is accepted after the headers it references.
        block_headers.sort_unstable_by_key(VerifiedBlockHeader::reference);

        // Hold the dag_state lock for the entire flow to ensure consistency
        let (threshold_round, last_commit_leader) = {
            let mut dag_state = self.dag_state.write();

            // 1. Store block headers on disk
            dag_state.accept_block_headers(block_headers, DataSource::FastCommitSyncer);

            // 1.5. Clear fast sync flag (will be persisted with the flush)
            dag_state.set_fast_sync_ongoing_flag(false);

            // 2. Flush everything to storage
            dag_state.flush();

            // 3. Reinitialize DagState
            dag_state.reinitialize();

            let threshold_round = dag_state.threshold_clock_round();
            let last_commit_leader = dag_state.last_commit_leader();
            (threshold_round, last_commit_leader)
        };

        // 4. Reinitialize LeaderSchedule from stored commit info
        self.leader_schedule.reinitialize(&self.dag_state);

        // 5. Reinitialize BlockManager
        self.block_manager.reinitialize();

        // 6. Update last_finalized_leader to match the new DAG state
        self.last_finalized_leader = last_commit_leader;

        // 7. Reinitialize CommitObserver with recovery (uses recover_and_send_commits)
        self.commit_observer.reinitialize().await?;

        // 8. Reset signaling state
        self.last_signaled_round = threshold_round.saturating_sub(1);

        // 9. Proposal triggers that arrived during fast sync were dropped and
        // no new header may come, so propose now if due and signal the round.
        self.try_propose(ReasonToCreateBlock::FastSyncComplete)?;
        self.try_signal_new_round();

        info!("Components reinitialized successfully");
        Ok(())
    }

    /// If needed, signals a new clock round and sets up leader timeout.
    fn try_signal_new_round(&mut self) {
        // Signal only when the threshold clock round is more advanced than the last
        // signaled round.
        //
        // NOTE: a signal is still sent even when a block has been proposed at the new
        // round. We can consider changing this in the future.
        let new_clock_round = self.dag_state.read().threshold_clock_round();
        if new_clock_round <= self.last_signaled_round {
            return;
        }
        // Then send a signal to set up leader timeout.
        tracing::trace!(round = ?new_clock_round, "new_consensus_round_sent");
        self.signals.new_round(new_clock_round);
        self.last_signaled_round = new_clock_round;
        // A restart that recovers a later round does not record it again.
        if new_clock_round == 2 {
            self.context.record_epoch_start_stage("round_2");
        }

        // Report the threshold clock round
        self.context
            .metrics
            .node_metrics
            .threshold_clock_round
            .set(new_clock_round as i64);
    }

    /// Creating a new block for the dictated round. This is used when either
    /// the min block delay timeout expires or max leader timeout expires. In
    /// the latter case, any checks like previous round leader existence
    /// will get skipped.
    pub(crate) fn new_block(
        &mut self,
        round: Round,
        reason: ReasonToCreateBlock,
    ) -> ConsensusResult<(
        Option<VerifiedBlock>,
        BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
    )> {
        let _scope = monitored_scope("Core::new_block");
        if self.last_proposed_round() < round {
            let result = self.try_propose(reason);
            // The threshold clock round may have advanced, so a signal needs to be sent.
            self.try_signal_new_round();
            return result;
        }
        Ok((None, BTreeMap::new()))
    }

    // Attempts to create a new block, persist and propose it to all peers.
    // When force is true, ignore if leader from the last round exists among
    // ancestors and if the minimum block delay has passed.
    fn try_propose(
        &mut self,
        reason: ReasonToCreateBlock,
    ) -> ConsensusResult<(
        Option<VerifiedBlock>,
        BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
    )> {
        if !self.should_propose() {
            return Ok((None, BTreeMap::new()));
        }
        let caught_up = self.propose_skipped_rounds()?;
        let verified_block = self.try_new_block(reason);
        if let Some(verified_block) = &verified_block {
            self.signals.new_block(verified_block.clone())?;

            fail_point!("consensus-after-propose");
        }
        if verified_block.is_none() && !caught_up {
            return Ok((None, BTreeMap::new()));
        }
        // The new blocks may help commit.
        let (_, missing_committed_txns) = self.try_commit(CommittedSubDagSource::Consensus)?;
        Ok((verified_block, missing_committed_txns))
    }

    /// Proposes and broadcasts a block for each round the threshold clock
    /// passed since our last proposal, oldest first. A quorum of blocks exists
    /// at every round below the clock round; a round whose parent round has no
    /// quorum without authorities excluded for equivocating is skipped. Each
    /// block votes for the previous round's leader block when we hold it by
    /// now and the leader is not excluded for equivocating. The bounds of
    /// `skipped_rounds_to_propose` and the block rate budget apply. Returns
    /// whether a block was proposed.
    fn propose_skipped_rounds(&mut self) -> ConsensusResult<bool> {
        let Some(last_known_proposed_round) = self.last_known_proposed_round else {
            return Ok(false);
        };
        let rounds = skipped_rounds_to_propose(
            self.dag_state.read().threshold_clock_round(),
            self.last_proposed_round(),
            last_known_proposed_round,
            self.approx_quorum_commit_round(),
        );
        let mut proposed = false;
        for round in rounds {
            if !self
                .proposal_rate_limiter
                .is_conforming(self.context.clock.timestamp_utc_ms())
            {
                self.skip_proposal(round, SkipProposalReason::BlockRateLimited);
                break;
            }
            let excluded_for_equivocating = self
                .dag_state
                .read()
                .misbehavior_store()
                .authorities_excluded_for_equivocating();
            let Some(ancestors) =
                self.ancestors_to_propose(round, &excluded_for_equivocating, false)
            else {
                self.skip_proposal(round, SkipProposalReason::NoParentQuorumWithoutExcluded);
                continue;
            };
            let strong_vote =
                self.strong_vote_for(self.leader_header(round.saturating_sub(1)).as_ref());
            let block = self.build_block(
                round,
                strong_vote,
                ReasonToCreateBlock::CatchUp,
                &excluded_for_equivocating,
                ancestors,
            );
            self.signals.new_block(block)?;
            proposed = true;
        }
        Ok(proposed)
    }

    /// Attempts to propose a new block at the current clock round. Eligibility
    /// (round bounds, block restrictions) is enforced upstream in
    /// `should_propose`.
    #[instrument(level = "trace", skip_all)]
    fn try_new_block(&mut self, reason: ReasonToCreateBlock) -> Option<VerifiedBlock> {
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::try_new_block"])
            .start_timer();

        // Eligibility checks (round bounds, block restrictions) are enforced
        // upstream in `should_propose`.
        let clock_round = self.dag_state.read().threshold_clock_round();

        // Record when the wait for a strong-vote quorum has timed out for
        // this clock round. Every subsequent attempt at the same round then
        // skips the strong-vote check regardless of reason. A stale value
        // from an earlier round is inert because only an exact match with
        // the current clock_round below triggers the skip.
        if matches!(reason, ReasonToCreateBlock::SoftTimeout) {
            self.strong_vote_timed_out_round = Some(clock_round);
        }
        let strong_vote_timed_out = self.strong_vote_timed_out_round == Some(clock_round);
        if reason.is_forced() {
            self.forced_proposal_round = Some(clock_round);
        }
        let forced = self.forced_proposal_round == Some(clock_round);

        // There must be a quorum of blocks from the previous round.
        let quorum_round = clock_round.saturating_sub(1);

        // Fetch the leader block header at quorum_round once; reused for the
        // leader-existence check, the strong-vote readiness check, and the
        // block header's strong_vote field.
        let leader_header = self.leader_header(quorum_round);
        // Our blocks carry no strong vote for a leader excluded for
        // equivocating, so its block is not waited for.
        let leader_excluded_for_equivocating = self
            .dag_state
            .read()
            .misbehavior_store()
            .is_excluded_for_equivocating(self.leader(quorum_round));

        // If an ordinary-ready moment was recorded for an earlier clock round
        // but we never proposed in it (the round advanced first), the
        // strong-vote wait still counts toward the extra-wait metric.
        if let Some((recorded_round, start)) = self.ordinary_propose_ready_at {
            if recorded_round != clock_round {
                self.context
                    .metrics
                    .node_metrics
                    .strong_vote_extra_wait_seconds
                    .observe(start.elapsed().as_secs_f64());
                self.ordinary_propose_ready_at = None;
            }
        }

        // Record the first moment in this clock round at which the ordinary
        // (base Starfish) propose condition was satisfied. Used to observe the
        // extra wait imposed by the StarfishSpeed strong-vote condition.
        if !forced
            && (leader_header.is_some() || leader_excluded_for_equivocating)
            && self
                .proposal_rate_limiter
                .is_conforming(self.context.clock.timestamp_utc_ms())
            && self
                .ordinary_propose_ready_at
                .is_none_or(|(r, _)| r != clock_round)
        {
            self.ordinary_propose_ready_at = Some((clock_round, Instant::now()));
        }

        // Create a new block either because we want to "forcefully" propose a block due
        // to a leader timeout, or because we are actually ready to produce the
        // block (leader exists or is excluded for equivocating, and the block
        // rate budget allows it).
        if !forced {
            if !leader_excluded_for_equivocating {
                leader_header.as_ref()?;
            }

            // Strong-vote readiness check 1 (bypassed on soft-timeout): 2f+1
            // strong votes at quorum_round pinned to the leader at
            // quorum_round - 1.
            if !strong_vote_timed_out && quorum_round > GENESIS_ROUND {
                if let Some(prev_leader) = self.leader_header(quorum_round - 1) {
                    if !self.has_strong_vote_quorum(quorum_round, prev_leader.author()) {
                        return None;
                    }
                }
            }

            if !self
                .proposal_rate_limiter
                .is_conforming(self.context.clock.timestamp_utc_ms())
            {
                self.skip_proposal(clock_round, SkipProposalReason::BlockRateLimited);
                return None;
            }
        }

        // Compute the strong_vote once; reused for readiness check 2 and
        // the block header below.
        let strong_vote = self.strong_vote_for(leader_header.as_ref());

        // Strong-vote readiness check 2 (bypassed on soft-timeout): our block
        // would itself be a strong vote for the leader at clock_round-1.
        if !forced
            && !strong_vote_timed_out
            && !leader_excluded_for_equivocating
            && !strong_vote.as_ref().is_some_and(|sv| sv.is_strong_vote())
        {
            return None;
        }

        // Use one snapshot of the authorities excluded for equivocating for the
        // ancestors and the strong vote: another thread can add to it.
        let excluded_for_equivocating = self
            .dag_state
            .read()
            .misbehavior_store()
            .authorities_excluded_for_equivocating();
        let Some(ancestors) =
            self.ancestors_to_propose(clock_round, &excluded_for_equivocating, forced)
        else {
            self.skip_proposal(
                clock_round,
                SkipProposalReason::NoParentQuorumWithoutExcluded,
            );
            return None;
        };

        let leader_authority = &self
            .context
            .committee
            .authority(self.leader(quorum_round))
            .hostname;
        self.context
            .metrics
            .node_metrics
            .block_proposal_leader_wait_ms
            .with_label_values(&[leader_authority])
            .inc_by(
                Instant::now()
                    .saturating_duration_since(self.dag_state.read().threshold_clock_quorum_ts())
                    .as_millis() as u64,
            );
        self.context
            .metrics
            .node_metrics
            .block_proposal_leader_wait_count
            .with_label_values(&[leader_authority])
            .inc();

        // The strong-vote wait for this clock round ends with this proposal.
        // Observe it for non-forced proposals; forced proposals (e.g. max
        // leader timeout) are excluded. Clear it either way so the wait is not
        // re-counted as an abandoned round on a later call.
        if let Some((r, start)) = self.ordinary_propose_ready_at {
            if r == clock_round {
                if !forced {
                    self.context
                        .metrics
                        .node_metrics
                        .strong_vote_extra_wait_seconds
                        .observe(start.elapsed().as_secs_f64());
                }
                self.ordinary_propose_ready_at = None;
            }
        }

        Some(self.build_block(
            clock_round,
            strong_vote,
            reason,
            &excluded_for_equivocating,
            ancestors,
        ))
    }

    /// Builds, persists and accepts our block for `round` with `ancestors`
    /// from `ancestors_to_propose`, the pending acknowledgments and
    /// transactions. `excluded_for_equivocating` must be the set the ancestors
    /// were chosen with: a strong vote for one of its authorities is dropped,
    /// as the ancestors may leave that leader out and a strong vote's leader
    /// must be among them. The block is not broadcast here.
    fn build_block(
        &mut self,
        round: Round,
        strong_vote: Option<StrongVote>,
        reason: ReasonToCreateBlock,
        excluded_for_equivocating: &AuthoritySet,
        ancestors: Vec<VerifiedBlockHeader>,
    ) -> VerifiedBlock {
        let strong_vote =
            strong_vote.filter(|sv| !excluded_for_equivocating.contains(sv.leader_authority));

        // Update the last included ancestor block refs
        for ancestor in &ancestors {
            self.last_included_ancestors[ancestor.author()] = Some(ancestor.reference());
        }

        // Strong-vote payload metrics: distribution of the `missing` set size,
        // and per-leader and per-missing-author counters when the payload is a
        // blame (non-empty).
        if let Some(sv) = strong_vote.as_ref() {
            let node_metrics = &self.context.metrics.node_metrics;
            node_metrics
                .strong_vote_missing_authorities
                .observe(sv.missing.len() as f64);
            if !sv.missing.is_empty() {
                let leader = &self
                    .context
                    .committee
                    .authority(sv.leader_authority)
                    .hostname;
                node_metrics
                    .strong_blames_emitted_for_leader
                    .with_label_values(&[leader])
                    .inc();
                for missing_author in sv.missing.iter() {
                    let hostname = &self.context.committee.authority(missing_author).hostname;
                    node_metrics
                        .strong_vote_missing_by_author
                        .with_label_values(&[hostname])
                        .inc();
                }
            }
        }

        self.context
            .metrics
            .node_metrics
            .proposed_block_ancestors
            .observe(ancestors.len() as f64);
        for ancestor in &ancestors {
            let authority = &self.context.committee.authority(ancestor.author()).hostname;
            self.context
                .metrics
                .node_metrics
                .proposed_block_ancestors_depth
                .with_label_values(&[authority])
                .observe(round.saturating_sub(ancestor.round()).into());
        }

        // Only leader blocks feed the optimistic-commit path, so only they
        // choose what to carry by what the voters are expected to hold.
        let am_leader_at_round = self.leader(round) == self.context.own_index;
        let adaptive_acknowledgments =
            am_leader_at_round && self.context.adaptive_acknowledgments_enabled();

        // Consume the acknowledgments about transaction data availability for past
        // blocks to be included.
        let max_acknowledgments = self
            .context
            .protocol_config
            .max_acknowledgments_per_block(self.context.committee.size());
        let acknowledgments = {
            let mut dag_state = self.dag_state.write();
            let deferred = if adaptive_acknowledgments {
                self.acknowledgment_stats.acknowledgments_to_defer(
                    &self.context,
                    round,
                    dag_state.pending_acknowledgments(),
                )
            } else {
                BTreeSet::new()
            };
            dag_state.take_acknowledgments(round, max_acknowledgments, &deferred)
        };

        // Consume the next transactions to be included. Do not drop the guards yet as
        // this would acknowledge the inclusion of transactions. Just let this
        // be done in the end of the method.
        let (transactions, ack_transactions, _limit_reached) = self.transaction_consumer.next();
        // Serialize the transaction
        let serialized_transactions = Transaction::serialize(&transactions)
            .expect("We should expect correct serialization for transactions");
        // Compute transaction commitment that will be included in the block header
        let transactions_commitment = TransactionsCommitment::compute_transactions_commitment(
            &serialized_transactions,
            &self.context,
            &mut self.encoder,
        )
        .expect("We should expect correct computation of the Merkle root for encoded transactions");

        self.context
            .metrics
            .node_metrics
            .proposed_block_transactions
            .observe(transactions.len() as f64);

        self.context
            .metrics
            .node_metrics
            .proposed_block_acknowledgments
            .observe(acknowledgments.len() as f64);
        for acknowledgment in &acknowledgments {
            let authority = &self
                .context
                .committee
                .authority(acknowledgment.author)
                .hostname;
            self.context
                .metrics
                .node_metrics
                .proposed_block_acknowledgments_depth
                .with_label_values(&[authority])
                .observe(round.saturating_sub(acknowledgment.round).into());
        }

        // Consume the commit votes to be included.
        let max_commit_votes = self
            .context
            .protocol_config
            .max_commit_votes_per_block(self.context.committee.size());
        let commit_votes = self.dag_state.write().take_commit_votes(max_commit_votes);

        // Get current timestamp and record drift but don't enforce ancestor timestamp
        // checks.
        let now = self.context.clock.timestamp_utc_ms();
        ancestors.iter().for_each(|block| {
            if block.timestamp_ms() > now {
                trace!("Ancestor block {block:?} has timestamp {}, greater than current timestamp {now}. Proposing for round {round}.",  block.timestamp_ms());
                let authority = &self.context.committee.authority(block.author()).hostname;
                self.context
                    .metrics
                    .node_metrics
                    .proposed_block_ancestors_timestamp_drift_ms
                    .with_label_values(&[authority])
                    .inc_by(block.timestamp_ms().saturating_sub(now));
            }
        });

        // Create the block and insert to storage.
        let ancestor_refs = ancestors.iter().map(|b| b.reference()).collect();
        let block_header = BlockHeader::V2(BlockHeaderV2::new(
            self.context.committee.epoch(),
            round,
            self.context.own_index,
            now,
            ancestor_refs,
            acknowledgments,
            commit_votes,
            transactions_commitment,
            strong_vote,
        ));

        let signed_block_header = SignedBlockHeader::new(block_header, &self.block_signer)
            .expect("Block signing failed.");

        // Make serialization over the whole signed block header even though we
        // serialized the block header when signing it.
        let serialized_signed_block_header = signed_block_header
            .serialize()
            .expect("Block serialization failed.");
        self.context
            .metrics
            .node_metrics
            .proposed_block_header_size
            .observe(serialized_signed_block_header.len() as f64);
        self.context
            .metrics
            .node_metrics
            .proposed_block_size
            .observe((serialized_signed_block_header.len() + serialized_transactions.len()) as f64);
        // Own blocks are assumed to be valid.
        let verified_block_header =
            VerifiedBlockHeader::new_verified(signed_block_header, serialized_signed_block_header);

        // Record the interval from last proposal, before accepting the proposed block.
        if self.last_proposed_round() > 0 {
            self.context
                .metrics
                .node_metrics
                .block_proposal_interval
                .observe(
                    Duration::from_millis(
                        verified_block_header
                            .timestamp_ms()
                            .saturating_sub(self.last_proposed_timestamp_ms()),
                    )
                    .as_secs_f64(),
                );
        } else {
            self.context.record_epoch_start_stage("first_own_block");
        }

        // Construct verified transactions to be used for storing and broadcasting
        let verified_transactions = CommitmentVerifiedTransactions::new(
            transactions,
            verified_block_header.transaction_ref(),
            Some(verified_block_header.digest()),
            serialized_transactions,
        );
        let verified_block = VerifiedBlock {
            verified_block_header,
            verified_transactions,
        };
        // Accept the block into BlockManager and DagState. The accepted set may also
        // include blocks unsuspended by the GC sweep, so its size is not necessarily
        // one; for an own block only the absence of missing ancestors is guaranteed.
        let (accepted_block_headers, missing) = self
            .block_manager
            .try_accept_blocks(vec![verified_block.clone()], DataSource::OwnBlock);
        self.record_acknowledgment_stats(&accepted_block_headers);
        if !missing.is_empty() {
            error!(
                ?missing,
                block_ref = ?verified_block.reference(),
                "own block proposal returned unexpected missing ancestors"
            );
        }
        debug_assert!(
            missing.is_empty(),
            "own block must have no missing ancestors"
        );
        // Ensure the new block and its ancestors are persisted, before broadcasting it.
        let mut dag_state_guard = self.dag_state.write();
        dag_state_guard.flush();
        drop(dag_state_guard);
        // Now acknowledge the transactions for their inclusion to block
        let block_ref = verified_block.reference();
        let transaction_ref = verified_block.transaction_ref();
        ack_transactions(transaction_ref);

        info!("Created block {block_ref} for round {round}");

        self.context
            .metrics
            .node_metrics
            .proposed_blocks
            .with_label_values(&[&reason.label()])
            .inc();

        // Every proposal spends rate budget, including forced ones.
        self.proposal_rate_limiter.record(now);

        verified_block
    }

    /// Runs commit rule to attempt to commit additional blocks from the DAG.
    #[instrument(level = "trace", skip_all)]
    fn try_commit(
        &mut self,
        source: CommittedSubDagSource,
    ) -> ConsensusResult<(
        Vec<PendingSubDag>,
        BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>>,
    )> {
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::try_commit"])
            .start_timer();

        let mut committed_sub_dags = Vec::new();
        let mut all_missing_committed_txns = BTreeMap::<_, BTreeSet<_>>::new();
        // TODO: Add optimization to abort early without quorum for a round.
        loop {
            // LeaderSchedule has a limit to how many sequenced leaders can be committed
            // before a change is triggered. Calling into leader schedule will get you
            // how many commits till next leader change. We will loop back and recalculate
            // any discarded leaders with the new schedule.
            let mut commits_until_update = self
                .leader_schedule
                .commits_until_leader_schedule_update(self.dag_state.clone());

            if commits_until_update == 0 {
                // While fast sync is ongoing the schedule is updated only from the
                // scores carried in fetched commits; scoring locally would use a
                // scorer that is not rebuilt until fast sync completes.
                if self.dag_state.read().fast_sync_ongoing() {
                    break;
                }
                let last_commit_index = self.dag_state.read().last_commit_index();

                tracing::info!(
                    "Leader schedule change triggered at commit index {last_commit_index}"
                );

                self.leader_schedule
                    .update_leader_schedule(&mut self.dag_state.write());

                commits_until_update = self
                    .leader_schedule
                    .commits_until_leader_schedule_update(self.dag_state.clone());

                fail_point!("consensus-after-leader-schedule-change");
            }
            assert!(commits_until_update > 0);

            let mut decided_leaders = self.committer.try_decide(self.last_finalized_leader);

            // Drop leaders past the next rotation boundary; they are re-decided next
            // pass under the new schedule. This pins each committed leader to the
            // schedule at its position — the dropped tail stays provisional.
            if decided_leaders.len() >= commits_until_update {
                let _ = decided_leaders.split_off(commits_until_update);
            }

            // If the decided leaders list is empty then just break the loop.
            let Some(last_finalized) = decided_leaders.last().cloned() else {
                break;
            };

            self.last_finalized_leader = last_finalized.slot();

            // Emit skip events for the DAG visualizer before filtering.
            #[cfg(feature = "dag-visualizer")]
            for leader in &decided_leaders {
                if let crate::commit::DecidedLeader::Skip(slot) = leader {
                    self.dag_state.read().emit_leader_skipped_event(*slot);
                }
            }

            let sequenced_leaders = decided_leaders
                .into_iter()
                .filter_map(|leader| leader.into_committed_block())
                .collect::<Vec<_>>();

            tracing::debug!(
                "Decided {} leaders and {commits_until_update} commits can be made before next leader schedule change",
                sequenced_leaders.len()
            );

            self.context
                .metrics
                .node_metrics
                .last_finalized_leader_round
                .set(self.last_finalized_leader.round as i64);

            // It's possible to reach this point as the decided leaders might all of them be
            // "Skip" decisions. In this case there is no leader to commit and
            // we should break the loop.
            if sequenced_leaders.is_empty() {
                break;
            }

            tracing::info!(
                "Committing {} leaders: {}",
                sequenced_leaders.len(),
                sequenced_leaders
                    .iter()
                    .map(|(b, m, _)| format!("{}({m})", b.reference()))
                    .join(",")
            );

            // TODO: refcount subdags
            let (subdags, missing_transactions_refs) = self
                .commit_observer
                .handle_committed_leaders(sequenced_leaders, source)?;
            if subdags
                .first()
                .is_some_and(|subdag| subdag.base.commit_ref.index == 1)
            {
                self.context.record_epoch_start_stage("first_commit");
            }

            // The same transaction ref can be missing on both sides of a leader
            // schedule change.
            for (transaction_ref, authors) in missing_transactions_refs {
                all_missing_committed_txns
                    .entry(transaction_ref)
                    .or_default()
                    .extend(authors);
            }

            // After a positive commit advance, refresh the quorum commit index
            // on `DagState` so the eviction of `pending_commit_votes` is bounded.
            self.dag_state
                .write()
                .set_last_known_quorum_commit_index(self.commit_vote_monitor.quorum_commit_index());
            self.leader_schedule
                .feed_committed_subdags(subdags.iter().map(|s| s.base.clone()));

            committed_sub_dags.extend(subdags);

            fail_point!("consensus-after-handle-commit");
        }

        // Notify about our own committed transactions
        let committed_transaction_refs = committed_sub_dags
            .iter()
            .flat_map(|sub_dag| sub_dag.committed_transaction_refs.iter())
            .filter_map(|block_ref| {
                (block_ref.author == self.context.own_index).then_some(*block_ref)
            })
            .collect::<Vec<_>>();

        self.transaction_consumer.notify_own_transactions_status(
            committed_transaction_refs,
            self.dag_state.read().gc_round_for_last_commit(),
        );

        Ok((committed_sub_dags, all_missing_committed_txns))
    }

    pub(crate) fn get_missing_blocks(&self) -> BTreeMap<BlockRef, BTreeSet<AuthorityIndex>> {
        let _scope = monitored_scope("Core::get_missing_blocks");
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::get_missing_blocks"])
            .start_timer();
        self.block_manager.blocks_to_fetch()
    }
    pub(crate) fn get_missing_transaction_data(
        &self,
    ) -> BTreeMap<TransactionRef, BTreeSet<AuthorityIndex>> {
        let _scope = monitored_scope("Core::get_missing_transaction_data");
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["Core::get_missing_transaction_data"])
            .start_timer();

        // Use CommitObserver to get missing transaction data with authority
        // acknowledgments
        self.commit_observer.get_missing_transaction_data()
    }

    /// Sets if there is 2f+1 subscriptions to the block stream.
    pub(crate) fn set_quorum_subscribers_exists(&mut self, exists: bool) {
        info!("A quorum of block subscribers exists: {exists}");
        // Before the first own block, so a restart in the middle of the epoch
        // does not record it.
        if exists && self.last_proposed_round() == 0 {
            self.context.record_epoch_start_stage("subscriber_quorum");
        }
        self.quorum_subscribers_exists = exists;
    }

    /// Sets the min propose round for the proposer allowing to propose blocks
    /// only for round numbers `> last_known_proposed_round`. At the moment
    /// is allowed to call the method only once leading to a panic
    /// if attempt to do multiple times.
    pub(crate) fn set_last_known_proposed_round(&mut self, round: Round) {
        if self.last_known_proposed_round.is_some() {
            panic!(
                "Should not attempt to set the last known proposed round if that has been already set"
            );
        }
        self.last_known_proposed_round = Some(round);
        info!("Last known proposed round set to {round}");
    }

    /// Returns true when Core should propose at the current clock round. As a
    /// side effect, when proposal is greenlit, refreshes `DagState`'s
    /// last-known quorum commit index to enable eviction for commit votes.
    pub(crate) fn should_propose(&self) -> bool {
        let (clock_round, last_proposed_round) = {
            let dag_state = self.dag_state.read();
            (
                dag_state.threshold_clock_round(),
                dag_state.get_last_proposed_block_header().round(),
            )
        };

        if !self.quorum_subscribers_exists {
            return self.skip_proposal(clock_round, SkipProposalReason::NoQuorumSubscriber);
        }

        let Some(last_known_proposed_round) = self.last_known_proposed_round else {
            return self.skip_proposal(clock_round, SkipProposalReason::NoLastKnownProposedRound);
        };
        if clock_round <= last_known_proposed_round {
            return self.skip_proposal(
                clock_round,
                SkipProposalReason::HigherLastKnownProposedRound {
                    last_known: last_known_proposed_round,
                },
            );
        }

        // Silently skip when we already proposed at or above `clock_round`.
        // This branch fires on every accepted block within the same clock round
        if clock_round <= last_proposed_round {
            return false;
        }

        // Skip if the candidate round does not exceed an approximation of the
        // quorum commit round. Blocks at or below it cannot improve the commit
        // rule.
        let quorum_commit_index = self.commit_vote_monitor.quorum_commit_index();
        let approx_quorum_round = self.approx_quorum_commit_round();
        if clock_round <= approx_quorum_round {
            return self.skip_proposal(
                clock_round,
                SkipProposalReason::BehindQuorumCommitRound {
                    approx_quorum: approx_quorum_round,
                },
            );
        }

        // We are about to propose: refresh DagState's known quorum commit
        // index so the eviction of `pending_commit_votes` is bounded.
        self.dag_state
            .write()
            .set_last_known_quorum_commit_index(quorum_commit_index);

        true
    }

    /// Approximates the round the quorum has committed up to, from the quorum
    /// commit index relative to the local commit. Blocks at or below it
    /// cannot improve the commit rule.
    fn approx_quorum_commit_round(&self) -> Round {
        let (local_commit_index, local_commit_round) = {
            let dag_state = self.dag_state.read();
            (dag_state.last_commit_index(), dag_state.last_commit_round())
        };
        let quorum_commit_index = self.commit_vote_monitor.quorum_commit_index();
        local_commit_round + quorum_commit_index.saturating_sub(local_commit_index)
    }

    /// Records a skipped proposal: emits the per-reason `debug!` line and
    /// increments `core_skipped_proposals` with the matching label. Always
    /// returns `false` so call sites can `return self.skip_proposal(...)`.
    fn skip_proposal(&self, clock_round: Round, reason: SkipProposalReason) -> bool {
        match reason {
            SkipProposalReason::NoQuorumSubscriber => {
                debug!(
                    "Skip proposing for round {clock_round}, don't have a quorum of subscribers."
                );
            }
            SkipProposalReason::NoLastKnownProposedRound => {
                debug!(
                    "Skip proposing for round {clock_round}, last known proposed round has not been synced yet."
                );
            }
            SkipProposalReason::HigherLastKnownProposedRound { last_known } => {
                debug!(
                    "Skip proposing for round {clock_round} as last known proposed round is {last_known}"
                );
            }
            SkipProposalReason::BehindQuorumCommitRound { approx_quorum } => {
                debug!(
                    "Skip proposing for round {clock_round}, behind approximate quorum commit round {approx_quorum}"
                );
            }
            SkipProposalReason::BlockRateLimited => {
                debug!("Skip proposing for round {clock_round}, block rate budget exhausted");
            }
            SkipProposalReason::NoParentQuorumWithoutExcluded => {
                debug!(
                    "Skip proposing for round {clock_round}, the parent round has no quorum without authorities excluded for equivocating"
                );
            }
        }
        self.context
            .metrics
            .node_metrics
            .core_skipped_proposals
            .with_label_values(&[reason.label()])
            .inc();
        false
    }

    /// Retrieves the next ancestors to propose to form a block at `clock_round`
    /// round, leaving out the authorities in `excluded_for_equivocating`.
    /// Returns `None` when the rest have no quorum at the parent round, unless
    /// `use_excluded_parents` is set and it is completed by parent-round blocks
    /// of excluded authorities, in versions that blocks at `clock_round` of
    /// authorities not excluded have as parents.
    fn ancestors_to_propose(
        &mut self,
        clock_round: Round,
        excluded_for_equivocating: &AuthoritySet,
        use_excluded_parents: bool,
    ) -> Option<Vec<VerifiedBlockHeader>> {
        // Take the ancestors before the clock_round (excluded) for each authority.
        let all_ancestors = self
            .dag_state
            .read()
            .get_last_cached_block_header_per_authority(clock_round);

        assert_eq!(
            all_ancestors.len(),
            self.context.committee.size(),
            "Fatal error, number of returned ancestors don't match committee size."
        );

        let quorum_round = clock_round.saturating_sub(1);

        // Skip ancestors too old to ever be linearized once our block is
        // committed. If we are a leader at `clock_round`, a successful commit
        // of our own block uses `gc_round = clock_round - gc_depth`; otherwise
        // the earliest leader that could commit our block is at
        // `clock_round + 1`, giving `gc_round = clock_round - (gc_depth - 1)`.
        // Any ancestor below that bound would be filtered by the linearizer
        // anyway — dropping it here avoids pointless header-synchronizer
        // fetches by other validators. Gated by the fast commit sync protocol
        // flag so behavior is unchanged on networks without it.
        let min_ancestor_round = self.min_ancestor_round(clock_round);

        // Propose only ancestors of higher rounds than what has already been proposed.
        // And always include own last proposed block first among ancestors.
        let own_ancestor = self.last_proposed_block_header();
        let candidates = all_ancestors
            .into_iter()
            .filter_map(|(ancestor, _)| {
                if ancestor.author() == self.context.own_index {
                    return None;
                }
                if ancestor.round() < min_ancestor_round {
                    return None;
                }
                if let Some(last_block_ref) = self.last_included_ancestors[ancestor.author()] {
                    if last_block_ref.round >= ancestor.round() {
                        return None;
                    }
                }
                Some(ancestor)
            })
            .collect::<Vec<_>>();

        let mut parent_round_quorum = StakeAggregator::<QuorumThreshold>::new();

        // Make a sanity check that the total stake of quorum clock round ancestors is
        // above a quorum threshold. This must be guaranteed by a threshold
        // clock component that advanced the round.
        for ancestor in iter::once(&own_ancestor)
            .chain(&candidates)
            .filter(|a| a.round() == quorum_round)
        {
            parent_round_quorum.add(ancestor.author(), &self.context.committee);
        }

        assert!(
            parent_round_quorum.reached_threshold(&self.context.committee),
            "Fatal error, quorum not reached for parent round when proposing for round {clock_round}. Possible mismatch between DagState and Core."
        );

        // Leave out authorities excluded for equivocating, so other validators
        // do not fetch their other headers for the same rounds.
        let mut included_ancestors = iter::once(own_ancestor)
            .chain(
                candidates
                    .into_iter()
                    .filter(|ancestor| !excluded_for_equivocating.contains(ancestor.author())),
            )
            .collect::<Vec<_>>();
        let mut kept_parent_round_stake = StakeAggregator::<QuorumThreshold>::new();
        for ancestor in included_ancestors
            .iter()
            .filter(|a| a.round() == quorum_round)
        {
            kept_parent_round_stake.add(ancestor.author(), &self.context.committee);
        }
        if kept_parent_round_stake.reached_threshold(&self.context.committee) {
            return Some(included_ancestors);
        }
        if !use_excluded_parents {
            return None;
        }

        // Use an excluded authority's parent-round block only in a version a
        // block at `clock_round` of a non-excluded authority has as a parent:
        // every validator holding that block has fetched it already.
        let dag_state = self.dag_state.read();
        let mut excluded_parents = BTreeMap::new();
        for ancestor in dag_state
            .get_block_headers_at_round_above_last_commit(clock_round)
            .iter()
            .filter(|header| !excluded_for_equivocating.contains(header.author()))
            .flat_map(|header| header.ancestors())
            .filter(|ancestor| {
                ancestor.round == quorum_round
                    && excluded_for_equivocating.contains(ancestor.author)
            })
        {
            excluded_parents.entry(ancestor.author).or_insert(*ancestor);
        }
        let excluded_parents = excluded_parents.into_values().collect::<Vec<_>>();
        for parent in dag_state
            .get_cached_block_headers(&excluded_parents)
            .into_iter()
            .flatten()
        {
            if kept_parent_round_stake.reached_threshold(&self.context.committee) {
                break;
            }
            kept_parent_round_stake.add(parent.author(), &self.context.committee);
            included_ancestors.push(parent);
        }
        kept_parent_round_stake
            .reached_threshold(&self.context.committee)
            .then_some(included_ancestors)
    }

    /// The strong-vote payload of a block of ours voting on `leader_header`,
    /// absent without the leader block.
    fn strong_vote_for(&self, leader_header: Option<&VerifiedBlockHeader>) -> Option<StrongVote> {
        leader_header.map(|header| Self::compute_strong_vote(&self.dag_state.read(), header))
    }

    /// Builds the `StrongVote` payload for a block voting on `leader_header`:
    /// pins the leader's authority and records the set of authorities (the
    /// leader itself and those it acknowledges) whose transactions are not
    /// locally available. An empty `missing` set means a strong vote; a
    /// non-empty set means strong blame.
    pub(crate) fn compute_strong_vote(
        dag_state: &DagState,
        leader_header: &VerifiedBlockHeader,
    ) -> StrongVote {
        let mut missing = AuthoritySet::new();

        let leader_ref = leader_header.reference();
        if !dag_state.are_transactions_available(&leader_ref) {
            missing.insert(leader_ref.author);
        }

        for ack_ref in leader_header.acknowledgments() {
            if !dag_state.are_transactions_available(ack_ref) {
                missing.insert(ack_ref.author);
            }
        }

        StrongVote {
            leader_authority: leader_header.author(),
            missing,
        }
    }

    /// Feeds freshly-accepted headers to the acknowledgment statistics,
    /// marking the leader block of each round.
    fn record_acknowledgment_stats(&mut self, block_headers: &[VerifiedBlockHeader]) {
        if block_headers.is_empty() || !self.context.adaptive_acknowledgments_enabled() {
            return;
        }
        self.acknowledgment_stats
            .halve_if_due(self.dag_state.read().threshold_clock_round());
        for header in block_headers {
            let leader_block = self.leader(header.round()) == header.author();
            self.acknowledgment_stats
                .record_header(&self.context, header, leader_block);
        }
    }

    /// Counts the strong blames against this node's leader blocks among
    /// freshly-accepted blocks.
    fn record_strong_blame_metrics(&self, blocks: &[VerifiedBlockHeader]) {
        let own_index = self.context.own_index;
        for block in blocks {
            // Use the producer's pinned leader (in the strong-vote payload),
            // not the local canonical leader. The local view can disagree
            // across schedule rotations — same misattribution surface fixed
            // for the commit path in StarfishSpeed.
            if !block.is_strong_blame_for(own_index) || block.round() == GENESIS_ROUND + 1 {
                continue;
            }
            let Some(strong_vote) = block.strong_vote() else {
                continue;
            };
            let voter = &self.context.committee.authority(block.author()).hostname;
            self.context
                .metrics
                .node_metrics
                .strong_blames_received_from_voter
                .with_label_values(&[voter])
                .inc();
            for missing_author in strong_vote.missing.iter() {
                let hostname = &self.context.committee.authority(missing_author).hostname;
                self.context
                    .metrics
                    .node_metrics
                    .strong_blames_received_for_author
                    .with_label_values(&[hostname])
                    .inc();
            }
        }
    }

    /// Returns true when 2f+1 stake of blocks at `voting_round` carry a strong
    /// vote pinned to `expected_leader`. A block at round R with
    /// `is_strong_vote` certifies the leader at R-1, so a quorum at
    /// `voting_round` certifies `expected_leader` at `voting_round - 1`.
    /// Strong votes whose pinned leader doesn't match, and those of authorities
    /// excluded for equivocating, are ignored.
    fn has_strong_vote_quorum(&self, voting_round: Round, expected_leader: AuthorityIndex) -> bool {
        let dag_state = self.dag_state.read();
        let blocks = dag_state.get_last_cached_block_header_per_authority(voting_round + 1);
        let excluded_for_equivocating = dag_state
            .misbehavior_store()
            .authorities_excluded_for_equivocating();
        let mut strong_votes = StakeAggregator::<QuorumThreshold>::new();
        for (block, _equivocating) in &blocks {
            if block.round() == voting_round
                && !excluded_for_equivocating.contains(block.author())
                && block.is_strong_vote_for(expected_leader)
            {
                strong_votes.add(block.author(), &self.context.committee);
            }
        }
        strong_votes.reached_threshold(&self.context.committee)
    }

    /// Returns the leader block header for `round` if it is present in the
    /// DAG and the leader is not excluded for equivocating. Starfish has
    /// exactly one leader per round.
    fn leader_header(&self, round: Round) -> Option<VerifiedBlockHeader> {
        let slot = self.committer.elect_leader(round);
        let dag_state = self.dag_state.read();
        if dag_state
            .misbehavior_store()
            .is_excluded_for_equivocating(slot.authority)
        {
            return None;
        }
        dag_state.get_cached_block_header_at_slot(slot)
    }

    /// Lowest ancestor round we are willing to reference from a block we
    /// propose at `clock_round`. Ancestors strictly below this round are
    /// dropped — the linearizer would filter them out anyway, so keeping
    /// them only costs other validators header-synchronizer round-trips.
    fn min_ancestor_round(&self, clock_round: Round) -> Round {
        self.context.min_ref_round(clock_round)
    }

    /// Returns the leader of the round.
    fn leader(&self, round: Round) -> AuthorityIndex {
        self.committer.elect_leader(round).authority
    }

    fn last_proposed_timestamp_ms(&self) -> BlockTimestampMs {
        self.last_proposed_block_header().timestamp_ms()
    }

    fn last_proposed_round(&self) -> Round {
        self.last_proposed_block_header().round()
    }

    fn last_proposed_block_header(&self) -> VerifiedBlockHeader {
        self.dag_state.read().get_last_proposed_block_header()
    }

    #[cfg(test)]
    fn last_proposed_block(&self) -> VerifiedBlock {
        self.dag_state
            .read()
            .get_last_own_non_genesis_block()
            .expect("a block should have been proposed")
    }
}

/// Senders of signals from Core, for outputs and events (ex new block
/// produced).
pub(crate) struct CoreSignals {
    tx_block_broadcast: broadcast::Sender<VerifiedBlock>,
    new_round_sender: watch::Sender<Round>,
    context: Arc<Context>,
}

impl CoreSignals {
    pub fn new(context: Arc<Context>) -> (Self, CoreSignalsReceivers) {
        // Blocks buffered in broadcast channel should be roughly equal to those cached
        // in dag state, since the underlying blocks are ref counted so a lower
        // buffer here will not reduce memory usage significantly. The floor holds
        // one full burst of `burst` back-to-back blocks so a freshly drained burst
        // is not dropped before subscribers consume it.
        let capacity = (context.parameters.dag_state_cached_rounds as usize)
            .max(context.parameters.block_rate_burst() as usize);
        let (tx_block_broadcast, rx_block_broadcast) =
            broadcast::channel::<VerifiedBlock>(capacity);
        let (new_round_sender, new_round_receiver) = watch::channel(0);

        let me = Self {
            tx_block_broadcast,
            new_round_sender,
            context,
        };

        let receivers = CoreSignalsReceivers {
            rx_block_broadcast,
            new_round_receiver,
        };

        (me, receivers)
    }

    /// Sends a signal to all the waiters that a new block has been produced.
    /// The method will return true if block has reached even one
    /// subscriber, false otherwise.
    pub(crate) fn new_block(&self, verified_block: VerifiedBlock) -> ConsensusResult<()> {
        // When there is only one authority in committee, it is unnecessary to broadcast
        // the block which will fail anyway without subscribers to the signal.
        if self.context.committee.size() > 1 {
            if verified_block.round() == GENESIS_ROUND {
                debug!("Ignoring broadcasting genesis block to peers");
                return Ok(());
            }

            if let Err(err) = self.tx_block_broadcast.send(verified_block) {
                warn!("Couldn't broadcast the block to any receiver: {err}");
                return Err(ConsensusError::Shutdown);
            }
        } else {
            debug!(
                "Did not broadcast block {verified_block:?} to receivers as committee size is <= 1"
            );
        }
        Ok(())
    }

    /// Sends a signal that threshold clock has advanced to new round. The
    /// `round_number` is the round at which the threshold clock has
    /// advanced to.
    pub(crate) fn new_round(&mut self, round_number: Round) {
        let _ = self.new_round_sender.send_replace(round_number);
    }
}

/// Receivers of signals from Core.
/// Intentionally un-cloneable. Components should only subscribe to channels
/// they need.
pub(crate) struct CoreSignalsReceivers {
    rx_block_broadcast: broadcast::Receiver<VerifiedBlock>,
    new_round_receiver: watch::Receiver<Round>,
}

impl CoreSignalsReceivers {
    pub(crate) fn block_broadcast_receiver(&self) -> broadcast::Receiver<VerifiedBlock> {
        self.rx_block_broadcast.resubscribe()
    }

    pub(crate) fn new_round_receiver(&self) -> watch::Receiver<Round> {
        self.new_round_receiver.clone()
    }
}

/// Creates cores for the specified number of authorities for their
/// corresponding stakes. The method returns the cores and their respective
/// signal receivers are returned in `AuthorityIndex` order asc.
#[cfg(test)]
pub(crate) async fn create_cores(
    context: Context,
    authorities: Vec<Stake>,
) -> Vec<CoreTestFixture> {
    let mut cores = Vec::new();

    for index in 0..authorities.len() {
        let own_index = AuthorityIndex::new_for_test(index as u8);
        let core = CoreTestFixture::new(
            context.clone(),
            authorities.clone(),
            own_index,
            false,
            false,
            None,
        )
        .await;
        cores.push(core);
    }
    cores
}

#[cfg(test)]
pub(crate) struct CoreTestFixture {
    pub core: Core,
    pub signal_receivers: CoreSignalsReceivers,
    pub block_receiver: broadcast::Receiver<VerifiedBlock>,
    pub commit_receiver: UnboundedReceiver<CommittedSubDag>,
    pub store: Arc<dyn Store>,
}

#[cfg(test)]
impl CoreTestFixture {
    async fn new(
        context: Context,
        authorities: Vec<Stake>,
        own_index: AuthorityIndex,
        sync_last_known_own_block: bool,
        with_rocksdb: bool,
        store: Option<Arc<dyn Store>>,
    ) -> Self {
        let (committee, mut signers) = local_committee_and_keys(0, authorities);
        let context = Arc::new(
            context
                .with_committee(committee)
                .with_authority_index(own_index),
        );
        // Reuse an existing store to model a restart (recovery from persisted
        // state); otherwise start from a fresh one.
        let store: Arc<dyn Store> = match store {
            Some(store) => store,
            None if !with_rocksdb => Arc::new(MemStore::new()),
            None => {
                let store_path = context.parameters.db_path.as_path().to_str().unwrap();
                Arc::new(RocksDBStore::new(store_path))
            }
        };
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));

        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let leader_schedule = Arc::new(
            LeaderSchedule::from_store(context.clone(), dag_state.clone())
                .with_num_commits_per_schedule(10),
        );
        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        // Need at least one subscriber to the block broadcast channel.
        let block_receiver = signal_receivers.block_broadcast_receiver();

        let (commit_sender, commit_receiver) = unbounded_channel("consensus_output");
        let commit_observer = CommitObserver::new(
            context.clone(),
            CommitConsumer::new(commit_sender, 0),
            dag_state.clone(),
            store.clone(),
            leader_schedule.clone(),
        )
        .await;

        let block_signer = signers.remove(own_index.value()).1;

        let commit_vote_monitor = Arc::new(CommitVoteMonitor::new(context.clone()));
        let core = Core::new(
            context,
            leader_schedule,
            transaction_consumer,
            block_manager,
            true,
            commit_observer,
            signals,
            block_signer,
            dag_state,
            sync_last_known_own_block,
            commit_vote_monitor,
        );

        Self {
            core,
            signal_receivers,
            block_receiver,
            commit_receiver,
            store,
        }
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::{BTreeSet, HashSet},
        iter,
        time::Duration,
    };

    use futures::{StreamExt, stream::FuturesUnordered};
    use iota_metrics::monitored_mpsc::{self, unbounded_channel};
    use iota_protocol_config::ProtocolConfig;
    use rstest::rstest;
    use serial_test::serial;
    use starfish_config::{AuthorityIndex, Parameters};
    use tokio::time::sleep;

    use super::*;
    use crate::{
        CommitConsumer, CommitIndex, Transaction,
        block_header::{
            BlockHeaderDigest, TestBlockHeader, TestBlockHeaderVersion, TransactionsCommitment,
            genesis_block_headers, genesis_blocks,
        },
        block_verifier::{BlockVerifier, SignedBlockVerifier},
        commit::{CommitAPI, CommitDigest, CommitInfo, CommitRange, CommitRef},
        cordial_knowledge::{CordialKnowledgeMessage, EvictionRounds},
        leader_scoring::ReputationScores,
        storage::{Store, WriteBatch, mem_store::MemStore},
        test_dag_builder::DagBuilder,
        transaction::{BlockStatus, NoopTransactionVerifier, Priority, TransactionClient},
        transaction_ref::TransactionRef,
    };

    /// Recover Core and continue proposing from the last round which forms a
    /// quorum.
    #[tokio::test]
    async fn test_core_recover_from_store_for_full_round() {
        telemetry_subscribers::init_for_testing();
        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());
        let mut block_status_subscriptions = FuturesUnordered::new();

        // Create a fully connected DAG with 6 rounds.
        let num_rounds = 6;
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=num_rounds).build();
        dag_builder.print();

        // Subscribe to all created "own" blocks. We know that for our node (A) we'll be
        // able to commit transactions up to round 2.
        for block in dag_builder.block_headers(1..=2) {
            if block.author() == context.own_index {
                let transaction_ref = TransactionRef {
                    round: block.round(),
                    author: block.author(),
                    transactions_commitment: block.transactions_commitment(),
                };
                let subscription =
                    transaction_consumer.subscribe_for_block_status_testing(transaction_ref);
                block_status_subscriptions.push(subscription);
            }
        }

        // write headers and transactions in store
        store
            .write(
                WriteBatch::default()
                    .block_headers(dag_builder.block_headers(1..=num_rounds))
                    .transactions(dag_builder.transactions(1..=num_rounds)),
            )
            .expect("We should expect a successful storing of headers");

        // create dag state after all blocks have been written to store
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));
        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_observer = CommitObserver::new(
            context.clone(),
            CommitConsumer::new(sender.clone(), 0),
            dag_state.clone(),
            store.clone(),
            leader_schedule.clone(),
        )
        .await;

        // Check no commits have been persisted to dag_state or store.
        let last_commit = store.read_last_commit().unwrap();
        assert!(last_commit.is_none());
        assert_eq!(dag_state.read().last_commit_index(), 0);

        // Now spin up core
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        // Need at least one subscriber to the block broadcast channel.
        let mut block_receiver = signal_receivers.block_broadcast_receiver();
        let _core = Core::new(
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

        // New round should be num_round + 1
        let mut new_round = signal_receivers.new_round_receiver();
        assert_eq!(*new_round.borrow_and_update(), num_rounds + 1);

        // Block for round 6 should have been proposed.
        let proposed_block = block_receiver
            .recv()
            .await
            .expect("A block should have been created");
        assert_eq!(proposed_block.round(), num_rounds + 1);
        let ancestors = proposed_block.ancestors();

        // Only ancestors of round 4 should be included.
        assert_eq!(ancestors.len(), 4);
        for ancestor in ancestors {
            assert_eq!(ancestor.round, num_rounds);
        }

        let last_commit = store
            .read_last_commit()
            .unwrap()
            .expect("We expect that the last commit is properly defined");

        // We should commit leaders in round 1 & 2 & 3 & 4 as the new block for round 7
        // is proposed.
        assert_eq!(last_commit.index(), num_rounds - 2);
        assert_eq!(dag_state.read().last_commit_index(), num_rounds - 2);
        let all_stored_commits = store.scan_commits((0..=CommitIndex::MAX).into()).unwrap();
        assert_eq!(all_stored_commits.len(), num_rounds as usize - 2);

        // And ensure that our "own" transaction data of blocks from rounds 1 & 2 sent
        // to TransactionConsumer as notification
        while let Some(result) = block_status_subscriptions.next().await {
            let status = result.unwrap();
            assert!(matches!(status, BlockStatus::Sequenced(_)));
        }
    }

    /// Recover Core and continue proposing when having a partial last round
    /// which doesn't form a quorum and we haven't proposed for that round
    /// yet.
    #[tokio::test]
    async fn test_core_recover_from_store_for_partial_round() {
        telemetry_subscribers::init_for_testing();

        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());

        // Create test blocks for all authorities except our's (index = 0). For
        // round 4 only produce f+1 blocks, so skip authority 1 as well.
        let mut dag_builder = DagBuilder::new(context.clone());
        let own_authority = vec![context.own_index];
        let round_4_skipped = (0..context.committee.validity_threshold() as u8)
            .map(AuthorityIndex::new_for_test)
            .collect();
        dag_builder
            .layers(1..=3)
            .authorities(own_authority)
            .skip_block()
            .build();
        dag_builder
            .layer(4)
            .authorities(round_4_skipped)
            .skip_block()
            .build();
        let all_blocks = genesis_blocks(&context)
            .into_iter()
            .chain(dag_builder.blocks(1..=4))
            .collect::<Vec<_>>();

        // write them in store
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

        // create dag state after all blocks have been written to store
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));
        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_observer = CommitObserver::new(
            context.clone(),
            CommitConsumer::new(sender.clone(), 0),
            dag_state.clone(),
            store.clone(),
            leader_schedule.clone(),
        )
        .await;

        // Check no commits have been persisted to dag_state & store
        let last_commit = store.read_last_commit().unwrap();
        assert!(last_commit.is_none());
        assert_eq!(dag_state.read().last_commit_index(), 0);

        // Now spin up core
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        // Need at least one subscriber to the block broadcast channel.
        let mut block_receiver = signal_receivers.block_broadcast_receiver();
        let mut core = Core::new(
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

        // Clock round should have advanced to 5 during recovery because
        // a quorum has formed in round 4.
        let mut new_round = signal_receivers.new_round_receiver();
        assert_eq!(*new_round.borrow_and_update(), 5);

        // During recovery the core first proposes for rounds 2 and 3, which
        // the clock passed while it was down (round 1 is the local commit
        // round), then for round 4.
        for round in 2..=4 {
            let proposed_block = block_receiver
                .recv()
                .await
                .expect("A block should have been created");
            assert_eq!(proposed_block.round(), round);
            let ancestors = proposed_block.ancestors();

            assert_eq!(ancestors.len(), 4);
            for ancestor in ancestors {
                if ancestor.author == context.own_index && round == 2 {
                    assert_eq!(ancestor.round, 0);
                } else {
                    assert_eq!(ancestor.round, round - 1);
                }
            }
        }

        // Run commit rule.
        core.try_commit(CommittedSubDagSource::Consensus).ok();
        let last_commit = store
            .read_last_commit()
            .unwrap()
            .expect("last commit should be set");

        // There were no commits prior to the core starting up but there was completed
        // rounds up to round 4. So we should commit leaders in round 1 & 2 as soon
        // as the new block for round 4 is proposed.
        assert_eq!(last_commit.index(), 2);
        assert_eq!(dag_state.read().last_commit_index(), 2);
        let all_stored_commits = store.scan_commits((0..=CommitIndex::MAX).into()).unwrap();
        assert_eq!(all_stored_commits.len(), 2);
    }

    #[tokio::test]
    async fn test_core_propose_after_genesis() {
        telemetry_subscribers::init_for_testing();
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_consensus_max_transaction_size_bytes_for_testing(2_000);
            config.set_consensus_max_transactions_in_block_bytes_for_testing(2_000);
            config
        });

        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));

        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let (transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        // Need at least one subscriber to the block broadcast channel.
        let mut block_receiver = signal_receivers.block_broadcast_receiver();
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_observer = CommitObserver::new(
            context.clone(),
            CommitConsumer::new(sender.clone(), 0),
            dag_state.clone(),
            store.clone(),
            leader_schedule.clone(),
        )
        .await;
        let mut encoder = create_encoder(&context);

        // First send some transactions, since the block will be created once we recover
        // core
        let mut total = 0;
        let mut index = 0;
        let mut transactions = vec![];
        loop {
            let transaction =
                bcs::to_bytes(&format!("Transaction {index}")).expect("Shouldn't fail");
            transactions.push(Transaction::new(transaction.clone()));
            total += transaction.len();
            index += 1;
            let _w = transaction_client
                .submit_no_wait(vec![transaction], Priority::Normal)
                .await
                .unwrap();

            // Create total size of transactions up to 1KB
            if total >= 1_000 {
                break;
            }
        }

        // Second set dummy acknowledgments in DagState. First `num_acks`
        // acknowledgments are from an eligible round; the rest are from the
        // clock round, thereby they will not be taken when creating a block.
        let mut acknowledgments = vec![];
        let num_acks = 2 * context.committee.size();
        let mut num_pending_acks = 0;
        let mut rng = &mut rand::rng();
        loop {
            acknowledgments.push(BlockRef::new(
                0,
                AuthorityIndex::new_for_test(2),
                BlockHeaderDigest::random(&mut rng),
            ));
            num_pending_acks += 1;
            if num_pending_acks >= num_acks {
                break;
            }
        }

        loop {
            acknowledgments.push(BlockRef::new(
                1,
                AuthorityIndex::new_for_test(3),
                BlockHeaderDigest::random(&mut rng),
            ));
            num_pending_acks += 1;
            if num_pending_acks >= 500 {
                break;
            }
        }

        dag_state
            .write()
            .set_pending_acknowledgments(acknowledgments.clone());

        // Recover core and immoderately create a new block
        let mut core = Core::new(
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

        // Manually check the transaction commitment that is expected to be computed in
        // next block
        let serialized_transactions = Transaction::serialize(&transactions)
            .expect("we should expect correct serialization for transactions");
        // Compute transaction commitment that will be included in the block header
        let transactions_commitment = TransactionsCommitment::compute_transactions_commitment(
            &serialized_transactions,
            &context,
            &mut encoder,
        )
        .expect("we should expect correct computation of the transactions commitment");

        // a new block should have been created during recovery.
        let verified_block = block_receiver
            .recv()
            .await
            .expect("A new block should have been created");

        // A new block created - assert the details
        assert_eq!(verified_block.round(), 1);
        assert_eq!(verified_block.author().value(), 0);
        assert_eq!(verified_block.ancestors().len(), 4);
        assert_eq!(
            verified_block.transactions_commitment(),
            transactions_commitment
        );
        assert_eq!(verified_block.acknowledgments().len(), num_acks);

        // genesis blocks should be referenced
        let all_genesis = genesis_block_headers(&context);

        for ancestor in verified_block.ancestors() {
            all_genesis
                .iter()
                .find(|block| block.reference() == *ancestor)
                .expect("Block should be found amongst genesis blocks");
        }

        // Try to propose again - with or without ignore leaders check, it will not
        // return any block
        let (new_block_opt, missing_committed_txns) = core
            .try_propose(ReasonToCreateBlock::MinBlockDelayTimeout)
            .unwrap();
        assert!(new_block_opt.is_none());
        assert!(missing_committed_txns.is_empty());

        let (new_block_opt, missing_committed_txns) = core
            .try_propose(ReasonToCreateBlock::MaxLeaderTimeout)
            .unwrap();
        assert!(new_block_opt.is_none());
        assert!(missing_committed_txns.is_empty());
        // Check no commits have been persisted to dag_state & store
        let last_commit = store.read_last_commit().unwrap();
        assert!(last_commit.is_none());
        assert_eq!(dag_state.read().last_commit_index(), 0);
    }

    #[tokio::test]
    async fn test_core_propose_once_receiving_a_quorum() {
        telemetry_subscribers::init_for_testing();
        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);

        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));

        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));

        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        // Need at least one subscriber to the block broadcast channel.
        let _block_receiver = signal_receivers.block_broadcast_receiver();

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_observer = CommitObserver::new(
            context.clone(),
            CommitConsumer::new(sender.clone(), 0),
            dag_state.clone(),
            store.clone(),
            leader_schedule.clone(),
        )
        .await;

        let mut core = Core::new(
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

        let mut expected_ancestors = BTreeSet::new();

        // A round 1 block votes on the genesis leader, whose transactions are
        // always available, so peers send a strong vote for it.
        let round_1_strong_vote = Some(StrongVote {
            leader_authority: core.leader_schedule.elect_leader(GENESIS_ROUND),
            missing: AuthoritySet::new(),
        });
        let round_1_block = |author: u8| {
            VerifiedBlock::new_for_test(
                TestBlockHeader::new(1, author)
                    .set_version(TestBlockHeaderVersion::V2)
                    .set_strong_vote(round_1_strong_vote)
                    .build(),
            )
        };

        // Adding one block now will trigger the creation of new block for round 1
        let verified_block = round_1_block(1);
        expected_ancestors.insert(verified_block.reference());
        // Wait for min block delay to allow blocks to be proposed.
        sleep(context.parameters.min_block_delay).await;
        // add blocks to trigger proposal.
        _ = core.add_blocks(vec![verified_block], DataSource::Test);

        assert_eq!(core.last_proposed_round(), 1);
        expected_ancestors.insert(core.last_proposed_block_header().reference());
        // attempt to create a block - none will be produced.
        let (new_block_opt, missing_committed_txns) = core
            .try_propose(ReasonToCreateBlock::MinBlockDelayTimeout)
            .unwrap();
        assert!(new_block_opt.is_none());
        assert!(missing_committed_txns.is_empty());

        // Adding another block now forms a quorum for round 1, so block at round 2 will
        // be proposed
        let block_3 = round_1_block(2);
        expected_ancestors.insert(block_3.reference());
        // Wait for min block delay to allow blocks to be proposed.
        sleep(context.parameters.min_block_delay).await;
        // add blocks to trigger proposal.
        _ = core.add_blocks(vec![block_3], DataSource::Test);

        assert_eq!(core.last_proposed_round(), 2);

        let proposed_block = core.last_proposed_block_header();
        assert_eq!(proposed_block.round(), 2);
        assert_eq!(proposed_block.author(), context.own_index);
        assert_eq!(proposed_block.ancestors().len(), 3);
        let ancestors = proposed_block.ancestors();
        let ancestors = ancestors.iter().cloned().collect::<BTreeSet<_>>();
        assert_eq!(ancestors, expected_ancestors);

        // Check no commits have been persisted to dag_state & store
        let last_commit = store.read_last_commit().unwrap();
        assert!(last_commit.is_none());
        assert_eq!(dag_state.read().last_commit_index(), 0);
    }

    /// Validates `min_ancestor_round`, the helper driving
    /// `ancestors_to_propose`'s drop-too-old filter.
    ///
    /// Two properties are checked:
    ///   1. `saturating_sub` clamps small `clock_round`s to `0`, so the strict-`<` filter in
    ///      `ancestors_to_propose` self-disables there and genesis/quorum-round ancestors can never
    ///      be accidentally dropped.
    ///   2. Well above `gc_depth`, the helper returns `clock_round - gc_depth` (matching
    ///      `Context::min_ref_round` and the verifier's bound).
    #[tokio::test]
    async fn test_min_ancestor_round() {
        telemetry_subscribers::init_for_testing();
        let (context, _) = Context::new_for_test(4);
        let gc_depth = context.protocol_config.gc_depth();

        let fixture = CoreTestFixture::new(
            context.clone(),
            vec![1; 4],
            AuthorityIndex::new_for_test(0),
            false,
            false,
            None,
        )
        .await;
        let core = &fixture.core;

        // (1) saturating_sub clamps small clock_rounds to 0.
        for clock_round in 0..=1 {
            assert_eq!(
                core.min_ancestor_round(clock_round),
                GENESIS_ROUND,
                "min_ancestor_round({clock_round}) should clamp to GENESIS_ROUND",
            );
        }

        // (2) Well above gc_depth, the value is exactly clock_round - gc_depth.
        for clock_round in (gc_depth + 2)..(gc_depth + 20) {
            assert_eq!(
                core.min_ancestor_round(clock_round),
                clock_round - gc_depth,
                "min_ancestor_round({clock_round}) should be clock_round - gc_depth (gc_depth={gc_depth})",
            );
        }
    }

    #[tokio::test]
    async fn test_core_set_min_propose_round() {
        telemetry_subscribers::init_for_testing();
        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context.with_parameters(Parameters {
            sync_last_known_own_block_timeout: Duration::from_millis(2_000),
            ..Default::default()
        }));

        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));

        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));

        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        // Need at least one subscriber to the block broadcast channel.
        let _block_receiver = signal_receivers.block_broadcast_receiver();

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_observer = CommitObserver::new(
            context.clone(),
            CommitConsumer::new(sender, 0),
            dag_state.clone(),
            store,
            leader_schedule.clone(),
        )
        .await;

        let mut core = Core::new(
            context.clone(),
            leader_schedule,
            transaction_consumer,
            block_manager,
            true,
            commit_observer,
            signals,
            key_pairs.remove(context.own_index.value()).1,
            dag_state,
            true,
            Arc::new(CommitVoteMonitor::new(context.clone())),
        );

        // No new block should have been produced
        assert_eq!(
            core.last_proposed_round(),
            GENESIS_ROUND,
            "No block should have been created other than genesis"
        );

        // Trying to explicitly propose a block will not produce anything
        let (new_block_opt, missing_committed_txns) = core
            .try_propose(ReasonToCreateBlock::MaxLeaderTimeout)
            .unwrap();
        assert!(new_block_opt.is_none());
        assert!(missing_committed_txns.is_empty());

        // Create blocks for the whole network - even "our" node in order to replicate
        // an "amnesia" recovery.
        let mut builder = DagBuilder::new(context.clone());
        builder.layers(1..=10).build();

        // Process all the blocks
        let (missing_ancestors, missing_committed_txns) = core
            .add_blocks(builder.blocks(1..=10), DataSource::Test)
            .unwrap();

        assert!(missing_ancestors.is_empty());
        assert!(missing_committed_txns.is_empty());

        // Try to propose - no block should be produced.
        let (new_block_opt, missing_committed_txns) = core
            .try_propose(ReasonToCreateBlock::MaxLeaderTimeout)
            .unwrap();
        assert!(new_block_opt.is_none());
        assert!(missing_committed_txns.is_empty());

        // Now set the last known proposed round which is the highest round for which
        // the network informed us that we do have proposed a block about.
        core.set_last_known_proposed_round(10);

        let (new_block_opt, missing_committed_txns) = core
            .try_propose(ReasonToCreateBlock::KnownLastBlock)
            .expect("No error");
        assert!(missing_committed_txns.is_empty());

        let block = new_block_opt.unwrap();
        assert_eq!(block.round(), 11);
        assert_eq!(block.ancestors().len(), 4);

        let our_ancestor_included = block.ancestors()[0];
        assert_eq!(our_ancestor_included.author, context.own_index);
        assert_eq!(our_ancestor_included.round, 10);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_core_try_new_block_leader_timeout() {
        telemetry_subscribers::init_for_testing();

        // Since we run the test with started_paused = true, any time-dependent
        // operations using Tokio's time facilities, such as tokio::time::sleep
        // or tokio::time::Instant, will not advance. So practically each Core's
        // clock will have initialised potentially with different values but it never
        // advances. To ensure that blocks won't get rejected by cores we'll
        // need to manually wait for the time diff before processing them. By
        // calling the `tokio::time::sleep` we implicitly also advance the tokio
        // clock.
        async fn wait_blocks(blocks: &[VerifiedBlock], context: &Context) {
            // Simulate the time wait before processing a block to ensure that
            // block.timestamp <= now
            let now = context.clock.timestamp_utc_ms();
            let max_timestamp = blocks
                .iter()
                .max_by_key(|block| block.timestamp_ms() as BlockTimestampMs)
                .map(|block| block.timestamp_ms())
                .unwrap_or(0);

            let wait_time = Duration::from_millis(max_timestamp.saturating_sub(now));
            sleep(wait_time).await;
        }

        let (context, _) = Context::new_for_test(4);
        // Create the cores for all authorities
        let mut all_cores = create_cores(context, vec![1, 1, 1, 1]).await;

        // Create blocks for rounds 1..=3 from all Cores except last Core of authority
        // 3, so we miss the block from it. As it will be the leader of round 3
        // then no-one will be able to progress to round 4 unless we explicitly trigger
        // the block creation.
        // create the cores and their signals for all the authorities
        let (_last_core, cores) = all_cores.split_last_mut().unwrap();

        // Now iterate over a few rounds and ensure the corresponding signals are
        // created while network advances
        let mut last_round_blocks = Vec::<VerifiedBlock>::new();
        for round in 1..=3 {
            let mut this_round_blocks = Vec::new();

            for core_fixture in cores.iter_mut() {
                wait_blocks(&last_round_blocks, &core_fixture.core.context).await;

                core_fixture
                    .core
                    .add_blocks(last_round_blocks.clone(), DataSource::Test)
                    .unwrap();

                // Only when round > 1 and using non-genesis parents.
                if let Some(r) = last_round_blocks.first().map(|b| b.round()) {
                    assert_eq!(round - 1, r);
                    if core_fixture.core.last_proposed_round() == r {
                        // Force propose new block regardless of min block delay.
                        let (new_block_opt, missing_committed_txns) = core_fixture
                            .core
                            .try_propose(ReasonToCreateBlock::MaxLeaderTimeout)
                            .unwrap();
                        assert!(missing_committed_txns.is_empty());
                        new_block_opt.unwrap_or_else(|| {
                            panic!("Block should have been proposed for round {round}")
                        });
                    }
                }

                assert_eq!(core_fixture.core.last_proposed_round(), round);

                this_round_blocks.push(core_fixture.core.last_proposed_block());
            }

            last_round_blocks = this_round_blocks;
        }

        // Try to create the blocks for round 4 by calling the try_propose() method. No
        // block should be created as the leader - authority 3 - hasn't proposed
        // any block.
        for core_fixture in cores.iter_mut() {
            wait_blocks(&last_round_blocks, &core_fixture.core.context).await;

            core_fixture
                .core
                .add_blocks(last_round_blocks.clone(), DataSource::Test)
                .unwrap();
            let (new_block_opt, missing_committed_txns) = core_fixture
                .core
                .try_propose(ReasonToCreateBlock::AddBlockHeader)
                .unwrap();
            assert!(new_block_opt.is_none());
            assert!(missing_committed_txns.is_empty());
        }

        // Now try to create the blocks for round 4 via the leader timeout method which
        // should ignore any leader checks or min block delay.
        for core_fixture in cores.iter_mut() {
            let (new_block, missing_committed_txns) = core_fixture
                .core
                .new_block(4, ReasonToCreateBlock::MaxLeaderTimeout)
                .unwrap();
            assert!(missing_committed_txns.is_empty());
            assert!(new_block.is_some());

            assert_eq!(core_fixture.core.last_proposed_round(), 4);

            // Check commits have been persisted to store
            let last_commit = core_fixture
                .store
                .read_last_commit()
                .unwrap()
                .expect("last commit should be set");
            // There are 1 leader rounds with rounds completed up to and including
            // round 4
            assert_eq!(last_commit.index(), 1);
            let all_stored_commits = core_fixture
                .store
                .scan_commits((0..=CommitIndex::MAX).into())
                .unwrap();
            assert_eq!(all_stored_commits.len(), 1);
        }
    }

    #[tokio::test]
    async fn test_core_set_subscriber_exists() {
        telemetry_subscribers::init_for_testing();
        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));

        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));

        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        // Need at least one subscriber to the block broadcast channel.
        let _block_receiver = signal_receivers.block_broadcast_receiver();

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_observer = CommitObserver::new(
            context.clone(),
            CommitConsumer::new(sender, 0),
            dag_state.clone(),
            store,
            leader_schedule.clone(),
        )
        .await;

        let mut core = Core::new(
            context.clone(),
            leader_schedule,
            transaction_consumer,
            block_manager,
            // Set to no subscriber exists initially.
            false,
            commit_observer,
            signals,
            key_pairs.remove(context.own_index.value()).1,
            dag_state,
            false,
            Arc::new(CommitVoteMonitor::new(context.clone())),
        );

        // There is no proposal during recovery because there is no subscriber.
        assert_eq!(
            core.last_proposed_round(),
            GENESIS_ROUND,
            "No block should have been created other than genesis"
        );

        // There is no proposal even with forced proposing.
        let (new_block_opt, missing_committed_txns) = core
            .try_propose(ReasonToCreateBlock::MaxLeaderTimeout)
            .unwrap();
        assert!(new_block_opt.is_none());
        assert!(missing_committed_txns.is_empty());

        // Let Core know subscriber exists.
        core.set_quorum_subscribers_exists(true);

        // Proposing now would succeed.
        let (new_block_opt, missing_committed_txns) = core
            .try_propose(ReasonToCreateBlock::QuorumSubscribersExist)
            .unwrap();
        assert!(new_block_opt.is_some());
        assert!(missing_committed_txns.is_empty());
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_leader_schedule_change() {
        telemetry_subscribers::init_for_testing();
        let default_params = Parameters::default();

        let (context, _) = Context::new_for_test(4);
        // create the cores and their signals for all the authorities
        let mut cores = create_cores(context, vec![1, 1, 1, 1]).await;

        // Advance the gossip network round by round; `gossip_one_round` asserts
        // each round is healthy and fully connected.
        let mut rounds_needing_timeout = BTreeSet::new();
        let mut last_round_blocks = Vec::new();
        for round in 1..=30 {
            last_round_blocks = gossip_one_round(
                &mut cores,
                round,
                &last_round_blocks,
                default_params.min_block_delay,
                &mut rounds_needing_timeout,
            )
            .await;
        }
        // The ordinary path proposes every round: every authority scores the
        // same, so no rotation swaps a leader.
        assert_eq!(rounds_needing_timeout, BTreeSet::new());

        for core_fixture in cores {
            // Check commits have been persisted to store
            let last_commit = core_fixture
                .store
                .read_last_commit()
                .unwrap()
                .expect("last commit should be set");
            // There are 28 leader rounds with rounds completed up to and including
            // round 29. Round 30 blocks will only include their own blocks, so the
            // 28th leader will not be committed.
            assert_eq!(last_commit.index(), 27);
            let all_stored_commits = core_fixture
                .store
                .scan_commits((0..=CommitIndex::MAX).into())
                .unwrap();
            assert_eq!(all_stored_commits.len(), 27);
            // Every authority has the same score, so all are good and none are
            // bad.
            assert!(
                core_fixture
                    .core
                    .leader_schedule
                    .leader_swap_table
                    .read()
                    .bad_nodes
                    .is_empty()
            );
            assert_eq!(
                core_fixture
                    .core
                    .leader_schedule
                    .leader_swap_table
                    .read()
                    .good_nodes
                    .len(),
                4
            );
            // Commits 1..=17 are scored (the window lags the boundary at 20 by
            // 3). Each credits every authority the full committee stake (4),
            // doubled for strong votes.
            let expected_reputation_scores =
                ReputationScores::new((11..=20).into(), vec![136, 136, 136, 136]);
            assert_eq!(
                core_fixture
                    .core
                    .leader_schedule
                    .leader_swap_table
                    .read()
                    .reputation_scores,
                expected_reputation_scores
            );
        }
    }

    /// Drives a fully-connected gossip network forward by one block-round:
    /// feeds the previous round's proposed blocks to every core (which
    /// runs the real `try_commit`) and returns the blocks proposed this
    /// round, to be used as ancestors for the next round. A uniform,
    /// fully-connected DAG keeps the reputation scores equal across all
    /// authorities, so the resulting leader schedule is independent of RNG
    /// seed and topology.
    ///
    /// Stands in for the soft timeout where the ordinary path did not propose,
    /// recording the round in `rounds_needing_timeout`. That happens in the
    /// round after a schedule rotation that swaps a leader: the strong votes of
    /// the previous round are pinned to the leader the previous schedule
    /// elected, not the one now elected.
    async fn gossip_one_round(
        cores: &mut [CoreTestFixture],
        round: u32,
        last_round_blocks: &[VerifiedBlock],
        min_block_delay: Duration,
        rounds_needing_timeout: &mut BTreeSet<Round>,
    ) -> Vec<VerifiedBlock> {
        let mut this_round_blocks = Vec::new();
        // Wait for min block delay to allow blocks to be proposed.
        sleep(min_block_delay).await;
        for core_fixture in cores.iter_mut() {
            core_fixture
                .core
                .add_blocks(last_round_blocks.to_vec(), DataSource::Test)
                .unwrap();
            if core_fixture.core.last_proposed_round() < round {
                rounds_needing_timeout.insert(round);
                core_fixture
                    .core
                    .new_block(round, ReasonToCreateBlock::SoftTimeout)
                    .unwrap();
            }
            // Feeding the previous round's blocks advances this core a round and
            // triggers a proposal; assert the round signal and a healthy,
            // fully-connected proposed block.
            let new_round = receive(
                Duration::from_secs(1),
                core_fixture.signal_receivers.new_round_receiver(),
            )
            .await;
            assert_eq!(new_round, round);
            let proposed_block =
                tokio::time::timeout(Duration::from_secs(1), core_fixture.block_receiver.recv())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(proposed_block.round(), round);
            assert_eq!(proposed_block.author(), core_fixture.core.context.own_index);
            assert_eq!(
                proposed_block.ancestors().len(),
                core_fixture.core.context.committee.size()
            );
            if round > 1 {
                for ancestor in proposed_block.ancestors() {
                    assert!(
                        last_round_blocks.iter().any(|b| b.reference() == *ancestor),
                        "reference from previous round should be added"
                    );
                }
            }
            this_round_blocks.push(proposed_block);
        }
        this_round_blocks
    }

    /// Drives the gossip network until `cores[0]` has performed at least one
    /// leader-schedule rotation and then sits mid-interval: its count of
    /// commits since the last schedule update is strictly between 0 and
    /// `num_commits_per_schedule` (10 here,
    /// matching `CoreTestFixture`'s `with_num_commits_per_schedule(10)`). It
    /// loops until that state holds rather than running a fixed number of
    /// gossip rounds, because the number of commits per round is not fixed.
    async fn drive_to_post_rotation_mid_interval(
        cores: &mut [CoreTestFixture],
        min_block_delay: Duration,
    ) {
        const NUM_COMMITS_PER_SCHEDULE: u64 = 10;
        // Generous safety ceiling; the loop actually breaks dynamically below.
        const MAX_ROUNDS: u32 = 6 * NUM_COMMITS_PER_SCHEDULE as u32;
        let mut round = 0u32;
        let mut last_round_blocks = Vec::new();
        let mut rotated = false;
        loop {
            round += 1;
            assert!(
                round <= MAX_ROUNDS,
                "network did not reach a post-rotation mid-interval state within {MAX_ROUNDS} rounds"
            );
            last_round_blocks = gossip_one_round(
                cores,
                round,
                &last_round_blocks,
                min_block_delay,
                &mut BTreeSet::new(),
            )
            .await;

            // A rotation has occurred once the in-effect swap table carries
            // persisted reputation scores (a non-empty commit range).
            if cores[0]
                .core
                .leader_schedule
                .leader_swap_table
                .read()
                .reputation_scores
                .commit_range
                != CommitRange::default()
            {
                rotated = true;
            }

            let count = cores[0]
                .core
                .dag_state
                .read()
                .commits_since_schedule_update() as u64;
            if rotated && count > 0 && count < NUM_COMMITS_PER_SCHEDULE {
                break;
            }
        }
    }

    /// Drives a real 4-core network past one leader-schedule rotation to a
    /// mid-interval commit, flushes, then rebuilds authority 0 from the same
    /// store via the real recovery path (`DagState::new` +
    /// `LeaderSchedule::from_store`) and asserts the rotation count is
    /// restart-invariant: a recovered node resumes with the same
    /// commits-until-next-rotation as one that never restarted.
    ///
    /// The scorer's scored frontier lags the rotation boundary by
    /// `MAX_PENDING_COMMITS = 3`, while recovery counts commits from the
    /// persisted `commit_range.end() + 1`. The count stays invariant because the
    /// persisted end is the rotation boundary (the last committed index), not
    /// the lagging frontier. The assertions compare live vs. restarted directly
    /// (no hard-coded count).
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_leader_schedule_restart_invariant_rotation() {
        telemetry_subscribers::init_for_testing();
        let default_params = Parameters::default();

        let (mut context, _) = Context::new_for_test(4);
        // Pin the rotation interval small and keep `window_size >=
        // commits_per_schedule`.
        context
            .protocol_config
            .set_commits_per_schedule_for_testing(10);
        context
            .protocol_config
            .set_leader_schedule_window_size_for_testing(20);

        // Drive a real 4-core network until it has done >= 1 rotation and sits
        // mid-interval, persisting a real `CommitInfo`.
        let mut cores = create_cores(context.clone(), vec![1, 1, 1, 1]).await;
        drive_to_post_rotation_mid_interval(&mut cores, default_params.min_block_delay).await;

        // Flush so the persisted `CommitInfo` reaches the store, then restart the
        // node by rebuilding it from the same store via the real recovery path.
        cores[0].core.dag_state.write().flush();
        let restarted = CoreTestFixture::new(
            context,
            vec![1, 1, 1, 1],
            AuthorityIndex::new_for_test(0),
            false,
            false,
            Some(cores[0].store.clone()),
        )
        .await;

        // Root cause: the rotation count is restart-invariant.
        assert_eq!(
            restarted
                .core
                .dag_state
                .read()
                .commits_since_schedule_update(),
            cores[0]
                .core
                .dag_state
                .read()
                .commits_since_schedule_update(),
            "commits_since_schedule_update must be restart-invariant"
        );
        // The same fact, as commits-until-next-rotation.
        assert_eq!(
            restarted
                .core
                .leader_schedule
                .commits_until_leader_schedule_update(restarted.core.dag_state.clone()),
            cores[0]
                .core
                .leader_schedule
                .commits_until_leader_schedule_update(cores[0].core.dag_state.clone()),
            "commits_until_leader_schedule_update must be restart-invariant"
        );

        // The recovered swap table must match the live one exactly, not just
        // the rotation count. It is rebuilt with the rotation boundary as its
        // seed, so equal-scoring authorities shuffle into the same good/bad
        // split on both sides.
        let restarted_table = restarted.core.leader_schedule.leader_swap_table.read();
        let live_table = cores[0].core.leader_schedule.leader_swap_table.read();
        assert_eq!(
            restarted_table.good_nodes, live_table.good_nodes,
            "recovered good_nodes must match the live node"
        );
        assert_eq!(
            restarted_table.bad_nodes, live_table.bad_nodes,
            "recovered bad_nodes must match the live node"
        );
    }

    /// Schedule interval of `CoreTestFixture`.
    const COMMITS_PER_SCHEDULE: CommitIndex = 10;

    /// Restarts a node in the middle of fast sync: commits
    /// `1..=2 * COMMITS_PER_SCHEDULE` are stored without their headers,
    /// together with the `CommitInfo` of the schedule update at
    /// `COMMITS_PER_SCHEDULE`. The last commit is a schedule boundary, and the
    /// scores of that update come with the next commit, which is not fetched
    /// yet. Returns the restarted node and the builder of the DAG the commits
    /// come from.
    async fn restart_during_fast_sync_at_schedule_boundary() -> (CoreTestFixture, DagBuilder) {
        let (context, _) = Context::new_for_test(4);
        let mut dag_builder = DagBuilder::new(Arc::new(context.clone()));
        dag_builder.layers(1..=2 * COMMITS_PER_SCHEDULE + 1).build();
        let commits = dag_builder
            .get_sub_dag_and_commits(1..=2 * COMMITS_PER_SCHEDULE)
            .into_iter()
            .map(|(_, commit)| commit)
            .collect::<Vec<_>>();
        let commit_info = CommitInfo {
            committed_rounds: vec![0; 4],
            reputation_scores: ReputationScores::new((1..=COMMITS_PER_SCHEDULE).into(), vec![1; 4]),
        };
        let update_commit_ref = commits[COMMITS_PER_SCHEDULE as usize - 1].reference();
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        store
            .write(
                WriteBatch {
                    fast_commit_sync_flag: Some(true),
                    ..Default::default()
                }
                .commits(commits)
                .commit_info(vec![(update_commit_ref, commit_info)]),
            )
            .unwrap();

        let fixture = CoreTestFixture::new(
            context,
            vec![1; 4],
            AuthorityIndex::new_for_test(0),
            false,
            false,
            Some(store),
        )
        .await;
        (fixture, dag_builder)
    }

    /// A node restarting during fast sync with a full schedule interval of
    /// commits past the last stored `CommitInfo` does not update the leader
    /// schedule itself, so the scores the next fetched commit carries are
    /// applied.
    #[tokio::test]
    async fn test_restart_during_fast_sync_at_schedule_boundary_applies_fetched_scores() {
        telemetry_subscribers::init_for_testing();
        let (fixture, _) = restart_during_fast_sync_at_schedule_boundary().await;
        assert_eq!(
            fixture.core.dag_state.read().last_schedule_update_index(),
            COMMITS_PER_SCHEDULE
        );

        // Fast sync fetches commit 21 and applies the scores it carries.
        let scores_desc = [(3, 8), (2, 6), (1, 4), (0, 2)]
            .map(|(index, score)| (AuthorityIndex::new_for_test(index), score));
        fixture
            .core
            .leader_schedule
            .update_from_commit_scores(
                &mut fixture.core.dag_state.write(),
                2 * COMMITS_PER_SCHEDULE + 1,
                &scores_desc,
            )
            .unwrap();
        assert_eq!(
            fixture
                .core
                .leader_schedule
                .leader_swap_table
                .read()
                .reputation_scores,
            ReputationScores::new(
                (COMMITS_PER_SCHEDULE + 1..=2 * COMMITS_PER_SCHEDULE).into(),
                vec![2, 4, 6, 8]
            )
        );
    }

    /// When fast sync ends exactly at a schedule boundary, the node updates the
    /// leader schedule itself, from the scorer rebuilt from the fetched headers.
    #[tokio::test]
    async fn test_fast_sync_ending_at_schedule_boundary_updates_schedule_from_replayed_scorer() {
        telemetry_subscribers::init_for_testing();
        let (mut fixture, dag_builder) = restart_during_fast_sync_at_schedule_boundary().await;

        fixture
            .core
            .reinitialize_components(dag_builder.block_headers(1..=2 * COMMITS_PER_SCHEDULE + 1))
            .await
            .unwrap();
        fixture
            .core
            .try_commit(CommittedSubDagSource::Consensus)
            .unwrap();

        assert_eq!(
            fixture.core.dag_state.read().last_schedule_update_index(),
            2 * COMMITS_PER_SCHEDULE
        );
        // The scorer replays commits 1..=20 and scores 1..=17 (it lags the last
        // commit by 3). In a fully connected DAG each scored commit credits every
        // authority the full committee stake (4), doubled for strong votes.
        assert_eq!(
            fixture
                .core
                .leader_schedule
                .leader_swap_table
                .read()
                .reputation_scores,
            ReputationScores::new(
                (COMMITS_PER_SCHEDULE + 1..=2 * COMMITS_PER_SCHEDULE).into(),
                vec![136; 4]
            )
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_sequenced_transactions_no_headers() {
        telemetry_subscribers::init_for_testing();
        let committee_size = 10;
        let (context, _key_pairs) = Context::new_for_test(committee_size);
        let own_index = AuthorityIndex::new_for_test(0);
        let core_fixture_own = CoreTestFixture::new(
            context.clone(),
            vec![1; committee_size],
            own_index,
            true,
            false,
            None,
        )
        .await;
        // create a DAG of 2*gc_depth rounds
        let mut dag_builder = DagBuilder::new(Arc::new(context.clone()));
        let gc_depth = context.protocol_config.gc_depth();
        let cached_rounds = core_fixture_own
            .core
            .context
            .parameters
            .dag_state_cached_rounds;
        // One authority will try to catch up, so it does not create any block
        let catch_up_index = AuthorityIndex::new_for_test((committee_size - 1) as u8);
        let core_fixture_catch_up = CoreTestFixture::new(
            context.clone(),
            vec![1; committee_size],
            catch_up_index,
            true,
            true,
            None,
        )
        .await;
        let active_authorities = (0..(committee_size - 1) as u8)
            .map(AuthorityIndex::new_for_test)
            .collect::<Vec<_>>();
        // Blocks of one authority will not be referenced, but acknowledged
        let authority_to_skip = AuthorityIndex::new_for_test((committee_size - 2) as u8);
        let authorities_to_skip_ancestors = vec![authority_to_skip, catch_up_index];

        let num_rounds_with_skip_ancestors = cached_rounds + gc_depth;
        let total_rounds = 2 * num_rounds_with_skip_ancestors;
        dag_builder
            .layers(1..=num_rounds_with_skip_ancestors)
            .authorities(active_authorities.clone())
            .skip_ancestor_links(authorities_to_skip_ancestors)
            .build();
        let authorities_to_skip_ancestors = vec![catch_up_index];
        dag_builder
            .layers(num_rounds_with_skip_ancestors + 1..=total_rounds)
            .authorities(active_authorities)
            .skip_ancestor_links(authorities_to_skip_ancestors)
            .build();
        let sub_dags_and_commits = dag_builder.get_sub_dag_and_commits(1..=total_rounds);

        let (mut core_own, mut commit_receiver_own) =
            (core_fixture_own.core, core_fixture_own.commit_receiver);
        let _ = core_own.add_blocks(dag_builder.blocks(1..=total_rounds), DataSource::Test);
        let mut existing_headers = HashSet::new();
        let mut all_sequenced_transactions = Vec::new();
        // Check the commits that are produced after processing blocks.
        // Record traversed headers and sequenced transactions
        while let Some(sub_dag) = commit_receiver_own.recv().await {
            let sub_dag_leader_round = sub_dag.leader.round;
            let CommittedSubDag {
                base,
                transactions,
                misbehavior_counts,
            } = sub_dag;
            assert_eq!(misbehavior_counts.len(), committee_size);

            for block_ref in &base.committed_header_refs {
                existing_headers.insert(*block_ref);
            }
            for transaction in &transactions {
                // Every sequenced transaction has its block_ref traversed in the
                // committed sub_dags, so none of authority_to_skip's transactions
                // before num_rounds_with_skip_ancestors is sequenced.
                let block_ref = transaction
                    .block_ref()
                    .expect("block_ref should be set in test");
                assert!(
                    transaction.author() != authority_to_skip
                        || transaction.round() >= num_rounds_with_skip_ancestors,
                    "{block_ref}"
                );
                assert!(existing_headers.contains(&block_ref), "{block_ref}");
            }
            all_sequenced_transactions.extend(transactions);
            if sub_dag_leader_round == total_rounds - 2 {
                break;
            }
        }
        // Now the node that tries to catch up gets only the headers of the committed
        // sub-dags.
        let block_headers = sub_dags_and_commits
            .iter()
            .flat_map(|(sub_dag, _)| sub_dag.headers.clone())
            .collect();
        let mut core_catch_up = core_fixture_catch_up.core;
        let (missing_references, missing_transactions) = core_catch_up
            .add_commit_sync_headers_and_transactions(block_headers, Vec::new())
            .expect("adding commit sync headers and transactions should succeed");
        assert!(missing_references.is_empty());
        let first_missing_transaction_from_skipped = *missing_transactions
            .iter()
            .find(|(a, _)| a.author == authority_to_skip)
            .unwrap()
            .0;
        assert_eq!(
            first_missing_transaction_from_skipped.round,
            num_rounds_with_skip_ancestors
        );
        // The block header corresponding to the first_missing_transaction_from_skipped
        // is in dag_state.
        let is_in_dag_state = {
            let dag = core_catch_up.dag_state.read();
            // resolve_block_refs is empty iff the block header is absent from
            // dag_state, which is exactly the condition we want to check.
            dag.resolve_block_refs(&first_missing_transaction_from_skipped)
                .iter()
                .any(|block_ref| dag.get_verified_block_headers(&[*block_ref])[0].is_some())
        };
        assert!(is_in_dag_state);
        // No commit is solid (with all transactions being locally available) yet:
        // the round 1 leader is committed optimistically, so even the first commit
        // sequences round 1 transactions, and none of them are synced yet.
        assert_eq!(
            core_catch_up
                .dag_state
                .read()
                .last_solid_commit_leader_round(),
            None
        );
        // Now assume that the missing transactions were synced by the transaction
        // synchronizer
        let missing_verified_transactions: Vec<_> = all_sequenced_transactions
            .into_iter()
            .filter(|tx| missing_transactions.contains_key(&tx.transaction_ref()))
            .collect();
        core_catch_up
            .add_transactions(
                missing_verified_transactions,
                DataSource::TransactionSynchronizer,
            )
            .unwrap();

        let last_commit_round = core_catch_up.dag_state.read().last_commit_round();
        let last_solid_commit_round = core_catch_up
            .dag_state
            .read()
            .last_solid_commit_leader_round()
            .unwrap();
        // Latest solid (with all transactions being locally available) leader round
        // coincides now with last_commit_round
        assert_eq!(last_solid_commit_round, last_commit_round);
        // Flush to evict verified transactions from first rounds;
        core_catch_up.dag_state.write().flush();
        // A verified transaction from the skipped authority is available, since its
        // header is in dag_state.
        let opt_verified_transaction = core_catch_up
            .dag_state
            .read()
            .get_verified_transactions(&[first_missing_transaction_from_skipped]);
        assert!(opt_verified_transaction[0].is_some());
        // The transaction from the skipped authority was flushed, so its bytes
        // are in the store.
        let opt_serialized_transaction = core_fixture_catch_up
            .store
            .read_serialized_transactions(&[first_missing_transaction_from_skipped])
            .unwrap();
        assert!(opt_serialized_transaction[0].is_some());
    }

    #[tokio::test]
    async fn test_add_commit_sync_headers_and_transactions() {
        telemetry_subscribers::init_for_testing();

        let (context, _key_pairs) = Context::new_for_test(4);
        let context = context.with_parameters(Parameters {
            sync_last_known_own_block_timeout: Duration::from_millis(2_000),
            ..Default::default()
        });

        let authority_index = AuthorityIndex::new_for_test(0);
        let core = CoreTestFixture::new(
            context,
            vec![1, 1, 1, 1],
            authority_index,
            true,
            false,
            None,
        )
        .await;
        let store = core.store.clone();
        let mut core = core.core;

        // No new block should have been produced
        assert_eq!(
            core.last_proposed_round(),
            GENESIS_ROUND,
            "No block should have been created other than genesis"
        );

        // create a DAG of 12 rounds
        let mut dag_builder = DagBuilder::new(core.context.clone());
        dag_builder.layers(1..=12).build();

        // Store all blocks up to round 6 which should be enough to decide up to leader
        // 4
        dag_builder.print();
        let block_headers = dag_builder.block_headers(1..=6);

        for block_header in block_headers {
            core.dag_state
                .write()
                .accept_block_header(block_header, DataSource::Test);
        }

        // Get all the committed sub dags up to round 10
        let sub_dags_and_commits = dag_builder.get_sub_dag_and_commits(1..=10);

        // Now try to commit up to the latest leader (round = 4). Do not provide any
        // certified commits.
        let (committed_sub_dags, _) = core.try_commit(CommittedSubDagSource::Consensus).unwrap();

        // We should have committed up to round 4
        assert_eq!(committed_sub_dags.len(), 4);

        let last_commit = store
            .read_last_commit()
            .unwrap()
            .expect("Last commit should be set");
        assert_eq!(last_commit.reference().index, 4);

        println!("Case 1. Provide no certified commits. No commit should happen.");

        let last_commit = store
            .read_last_commit()
            .unwrap()
            .expect("Last commit should be set");
        assert_eq!(last_commit.reference().index, 4);

        println!(
            "Case 2. Provide certified commits that before and after the last committed round and also there are additional blocks so can run the direct decide rule as well."
        );

        // The commits of leader rounds 5-8 should be committed via the certified
        // commits.
        let certified_block_headers = sub_dags_and_commits
            .iter()
            .skip(3)
            .take(5)
            .flat_map(|(sub_dag, _)| sub_dag.headers.clone())
            .collect();

        // Now only add the blocks of rounds 8..=12. The blocks up to round 7 should be
        // accepted via the certified commits processing.
        let block_headers = dag_builder.block_headers(8..=12);
        for block_header in block_headers {
            core.dag_state
                .write()
                .accept_block_header(block_header, DataSource::Test);
        }

        // The corresponding blocks of the certified commits should be accepted and
        // stored before linearizing and committing the DAG.
        core.add_commit_sync_headers_and_transactions(certified_block_headers, Vec::new())
            .expect("Should not fail");

        let commits = store.scan_commits((6..=10).into()).unwrap();

        // We expect all the sub dags up to leader round 10 to be committed.
        assert_eq!(commits.len(), 5);

        for i in 6..=10 {
            let commit = &commits[i - 6];
            assert_eq!(commit.reference().index, i as u32);
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_commit_on_leader_schedule_change_boundary_without_multileader() {
        telemetry_subscribers::init_for_testing();
        let default_params = Parameters::default();

        let (context, _) = Context::new_for_test(6);

        // create the cores and their signals for all the authorities
        let mut cores = create_cores(context, vec![1, 1, 1, 1, 1, 1]).await;

        // The other authorities never receive authority 5's blocks, so it never
        // votes in their view, scores 0 and is the bad node after a rotation.
        let withheld = AuthorityIndex::new_for_test(5);

        // Now iterate over a few rounds and ensure the corresponding signals are
        // created while network advances
        let mut rounds_needing_timeout = BTreeSet::new();
        let mut rounds_needing_leader_timeout = BTreeSet::new();
        let mut last_round_blocks = Vec::new();
        for round in 1..=33 {
            let mut this_round_blocks = Vec::new();
            // Wait for min block delay to allow blocks to be proposed.
            sleep(default_params.min_block_delay).await;
            for core_fixture in &mut cores {
                let own_index = core_fixture.core.context.own_index;
                let delivered_blocks = last_round_blocks
                    .iter()
                    .filter(|block: &&VerifiedBlock| {
                        own_index == withheld || block.author() != withheld
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                // add the blocks from last round
                // this will trigger a block creation for the round and a signal should be
                // emitted
                core_fixture
                    .core
                    .add_blocks(delivered_blocks, DataSource::Test)
                    .unwrap();
                // Stand in for the leader timeouts where the ordinary path did not
                // propose. The soft timeout covers a previous-round leader the
                // strong votes were not cast for; the leader timeout covers a
                // previous-round leader this authority does not have.
                if core_fixture.core.last_proposed_round() < round {
                    rounds_needing_timeout.insert(round);
                    core_fixture
                        .core
                        .new_block(round, ReasonToCreateBlock::SoftTimeout)
                        .unwrap();
                }
                if core_fixture.core.last_proposed_round() < round {
                    rounds_needing_leader_timeout.insert(round);
                    core_fixture
                        .core
                        .new_block(round, ReasonToCreateBlock::MaxLeaderTimeout)
                        .unwrap();
                }
                // A "new round" signal should be received given that all the blocks of previous
                // round have been processed
                let new_round = receive(
                    Duration::from_secs(1),
                    core_fixture.signal_receivers.new_round_receiver(),
                )
                .await;
                assert_eq!(new_round, round);
                // Check that a new block has been proposed.
                let verified_block = tokio::time::timeout(
                    Duration::from_secs(1),
                    core_fixture.block_receiver.recv(),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(verified_block.round(), round);
                assert_eq!(verified_block.author(), own_index);

                // ensure that produced block is referring to the blocks of last_round
                // it received
                let committee_size = core_fixture.core.context.committee.size();
                let expected_ancestors = if round == 1 || own_index == withheld {
                    committee_size
                } else {
                    committee_size - 1
                };
                assert_eq!(verified_block.ancestors().len(), expected_ancestors);
                for ancestor in verified_block.ancestors() {
                    if verified_block.round() > 1 {
                        // don't bother with round 1 block which just contains the genesis blocks.
                        assert!(
                            last_round_blocks
                                .iter()
                                .any(|block| block.reference() == *ancestor),
                            "Reference from previous round should be added"
                        );
                    }
                }

                this_round_blocks.push(verified_block);
            }
            last_round_blocks = this_round_blocks;
        }
        // Authority 5 is the leader of rounds 5 and 11 under the first
        // schedule; the others do not have its block, so they propose rounds 6
        // and 12 on the leader timeout, and authority 5 proposes rounds 7 and
        // 13 on the soft timeout since no one else strongly voted for it. From
        // the rotation at commit 10 on, its leader rounds are swapped to good
        // nodes. The rotation at commit 20 (leader round 22) swaps round 23 to a
        // different good node than the first schedule did, after the round 24
        // votes were pinned to the old one, so round 25 needs the soft timeout.
        assert_eq!(rounds_needing_timeout, BTreeSet::from([6, 7, 12, 13, 25]));
        assert_eq!(rounds_needing_leader_timeout, BTreeSet::from([6, 12]));
        for core_fixture in cores {
            // Check commits have been persisted to store
            let last_commit = core_fixture
                .store
                .read_last_commit()
                .unwrap()
                .expect("last commit should be set");
            // Leader rounds 1..=30 are committed, except 5 and 11, which are
            // skipped: the others never voted for authority 5. Round 23 changes
            // its leader at a rotation, but only one leader is committed for it.
            let expected_commit_count = 28;
            assert_eq!(last_commit.index(), expected_commit_count);
            let all_stored_commits = core_fixture
                .store
                .scan_commits((0..=CommitIndex::MAX).into())
                .unwrap();
            assert_eq!(all_stored_commits.len(), expected_commit_count as usize);
            assert_eq!(
                core_fixture
                    .core
                    .leader_schedule
                    .leader_swap_table
                    .read()
                    .bad_nodes
                    .keys()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![withheld]
            );
            assert_eq!(
                core_fixture
                    .core
                    .leader_schedule
                    .leader_swap_table
                    .read()
                    .good_nodes
                    .len(),
                5
            );
            // Commits 1..=17 are scored (the window lags the boundary at 20 by
            // 3). Each credits authorities 0..=4 the stake of its certifiers
            // (5), doubled for strong votes. Authority 5's blocks are in no
            // committed sub-DAG, so it scores 0.
            let expected_reputation_scores =
                ReputationScores::new((11..=20).into(), vec![170, 170, 170, 170, 170, 0]);
            assert_eq!(
                core_fixture
                    .core
                    .leader_schedule
                    .leader_swap_table
                    .read()
                    .reputation_scores,
                expected_reputation_scores
            );
        }
    }

    /// A missing payload committed on both sides of a leader schedule change
    /// in one call is reported once, with the acknowledgers of both headers
    /// that carry it, instead of aborting the node.
    #[tokio::test]
    async fn missing_payload_repeated_across_schedule_change_is_merged() {
        let (context, _) = Context::new_for_test(4);
        let mut fixture = CoreTestFixture::new(
            context,
            vec![1; 4],
            AuthorityIndex::new_for_test(0),
            true,
            false,
            None,
        )
        .await;

        // Every block links all blocks of the previous round, so commit r has
        // leader round r and the schedule changes after commit 10. Authority 3
        // has two headers at round 8 with one payload: authorities 0-2
        // acknowledge the first at round 9, committing the payload in commit
        // 10, and authorities 1-3 the second at round 11, committing it again
        // in commit 12.
        let mut ancestors: Vec<BlockRef> = genesis_block_headers(&fixture.core.context)
            .iter()
            .map(|header| header.reference())
            .collect();
        let mut equivocating_headers = Vec::new();
        let mut transaction_ref = None;
        let mut headers = Vec::new();
        for round in 1..=17 {
            let mut layer = Vec::new();
            for author in 0..4u8 {
                let mut acknowledgments: Vec<BlockRef> = ancestors
                    .iter()
                    .filter(|ancestor| {
                        ancestor.round > 0 && !equivocating_headers.contains(*ancestor)
                    })
                    .copied()
                    .collect();
                match (round, author) {
                    (9, 0..=2) => acknowledgments.push(equivocating_headers[0]),
                    (11, 1..=3) => acknowledgments.push(equivocating_headers[1]),
                    _ => {}
                }
                let copies = if (round, author) == (8, 3) { 2 } else { 1 };
                for copy in 0..copies {
                    let header = VerifiedBlockHeader::new_for_test(
                        TestBlockHeader::new(round, author)
                            .set_ancestors(ancestors.clone())
                            .set_acknowledgments(acknowledgments.clone())
                            .set_timestamp_ms(round as u64 * 1000 + copy)
                            .build(),
                    );
                    if copies == 2 {
                        equivocating_headers.push(header.reference());
                        transaction_ref = Some(header.transaction_ref());
                    }
                    layer.push(header.reference());
                    headers.push(header);
                }
            }
            ancestors = layer;
        }
        let transaction_ref = transaction_ref.unwrap();

        let (_, missing) = fixture
            .core
            .add_block_headers(headers, DataSource::Test)
            .unwrap();

        assert_eq!(
            missing[&transaction_ref],
            (0..4)
                .map(AuthorityIndex::new_for_test)
                .collect::<BTreeSet<_>>()
        );
        assert_eq!(
            fixture
                .core
                .leader_schedule
                .leader_swap_table
                .read()
                .reputation_scores
                .commit_range,
            CommitRange::new(1..=10)
        );
        let commits = fixture
            .store
            .scan_commits((0..=CommitIndex::MAX).into())
            .unwrap();
        assert_eq!(
            commits
                .iter()
                .map(|commit| commit.leader().round)
                .collect::<Vec<_>>(),
            (1..=12).collect::<Vec<_>>()
        );
        let payload_commits: Vec<CommitIndex> = commits
            .iter()
            .filter(|commit| commit.committed_transactions().contains(&transaction_ref))
            .map(|commit| commit.index())
            .collect();
        assert_eq!(payload_commits, [10, 12]);
    }

    #[tokio::test]
    async fn test_core_signals() {
        telemetry_subscribers::init_for_testing();
        let default_params = Parameters::default();

        let (context, _) = Context::new_for_test(4);
        // create the cores and their signals for all the authorities
        let mut cores = create_cores(context, vec![1, 1, 1, 1]).await;

        // Now iterate over a few rounds and ensure the corresponding signals are
        // created while network advances
        let mut rounds_needing_timeout = BTreeSet::new();
        let mut last_round_blocks = Vec::new();
        for round in 1..=10 {
            let mut this_round_blocks = Vec::new();

            // Wait for min block delay to allow blocks to be proposed.
            sleep(default_params.min_block_delay).await;

            for core_fixture in &mut cores {
                // add the blocks from last round
                // this will trigger a block creation for the round and a signal should be
                // emitted
                core_fixture
                    .core
                    .add_blocks(last_round_blocks.clone(), DataSource::Test)
                    .unwrap();
                // Stand in for the leader timeout where the ordinary path did not
                // propose, e.g. the round after a schedule rotation moves the
                // leader the previous round's votes were pinned to.
                if core_fixture.core.last_proposed_round() < round {
                    rounds_needing_timeout.insert(round);
                    core_fixture
                        .core
                        .new_block(round, ReasonToCreateBlock::SoftTimeout)
                        .unwrap();
                }

                // A "new round" signal should be received given that all the blocks of previous
                // round have been processed
                let new_round = receive(
                    Duration::from_secs(1),
                    core_fixture.signal_receivers.new_round_receiver(),
                )
                .await;
                assert_eq!(new_round, round);

                // Check that a new block has been proposed.
                let verified_block = tokio::time::timeout(
                    Duration::from_secs(1),
                    core_fixture.block_receiver.recv(),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(verified_block.round(), round);
                assert_eq!(verified_block.author(), core_fixture.core.context.own_index);

                // ensure that produced block is referring to the blocks of last_round
                assert_eq!(
                    verified_block.ancestors().len(),
                    core_fixture.core.context.committee.size()
                );
                for ancestor in verified_block.ancestors() {
                    if verified_block.round() > 1 {
                        // don't bother with round 1 block which just contains the genesis blocks.
                        assert!(
                            last_round_blocks
                                .iter()
                                .any(|block_header| block_header.reference() == *ancestor),
                            "Reference from previous round should be added"
                        );
                    }
                }

                this_round_blocks.push(verified_block);
            }

            last_round_blocks = this_round_blocks;
        }
        // The ordinary path proposes every round; this run does not cross a
        // schedule rotation.
        assert_eq!(rounds_needing_timeout, BTreeSet::new());

        for core_fixture in cores {
            // Check commits have been persisted to store
            let last_commit = core_fixture
                .store
                .read_last_commit()
                .unwrap()
                .expect("last commit should be set");
            // There are 8 leader rounds with rounds completed up to and including
            // round 9. Round 10 blocks will only include their own blocks, so the
            // 8th leader will not be committed.
            assert_eq!(last_commit.index(), 7);
            let all_stored_commits = core_fixture
                .store
                .scan_commits((0..=CommitIndex::MAX).into())
                .unwrap();
            assert_eq!(all_stored_commits.len(), 7);
        }
    }

    #[tokio::test]
    async fn test_core_compress_proposal_references() {
        telemetry_subscribers::init_for_testing();
        let default_params = Parameters::default();

        let (context, _) = Context::new_for_test(4);
        // create the cores and their signals for all the authorities
        let mut cores = create_cores(context, vec![1, 1, 1, 1]).await;

        let mut last_round_blocks = Vec::new();
        let mut all_blocks = Vec::new();

        let excluded_authority = AuthorityIndex::new_for_test(3);

        for round in 1..=10 {
            let mut this_round_blocks = Vec::new();

            for core_fixture in &mut cores {
                // do not produce any block for authority 3
                if core_fixture.core.context.own_index == excluded_authority {
                    continue;
                }

                // try to propose to ensure that we are covering the case where we miss the
                // leader authority 3
                core_fixture
                    .core
                    .add_blocks(last_round_blocks.clone(), DataSource::Test)
                    .unwrap();
                let (new_block, _) = core_fixture
                    .core
                    .new_block(round, ReasonToCreateBlock::MaxLeaderTimeout)
                    .unwrap();
                // The round 1 block was already proposed while the core recovered.
                let block = new_block.unwrap_or_else(|| core_fixture.core.last_proposed_block());
                assert_eq!(block.round(), round);

                // append the new block to this round blocks
                this_round_blocks.push(block);
            }

            last_round_blocks = this_round_blocks.clone();
            all_blocks.extend(this_round_blocks);
        }

        // Now send all the produced blocks to core of authority 3. It should produce a
        // new block. If no compression is applied then we should expect
        // all the previous blocks to be referenced from round 0..=10. However, since
        // compression is applied only the last round's (10) blocks should be
        // referenced, including the authority's own round-10 block, proposed
        // while catching up on the rounds the clock passed.
        let core_fixture = &mut cores[excluded_authority];
        // Wait for min block delay to allow blocks to be proposed.
        sleep(default_params.min_block_delay).await;
        // add blocks to trigger proposal.
        core_fixture
            .core
            .add_blocks(all_blocks, DataSource::Test)
            .unwrap();

        // Assert that a block has been created for round 11 and it references
        // blocks of round 10 for every authority.
        let block_header = core_fixture.core.last_proposed_block_header();
        assert_eq!(block_header.round(), 11);
        assert_eq!(block_header.ancestors().len(), 4);
        for block_ref in block_header.ancestors() {
            assert_eq!(block_ref.round, 10);
        }

        // Check commits have been persisted to store
        let last_commit = core_fixture
            .store
            .read_last_commit()
            .unwrap()
            .expect("last commit should be set");
        // There are 8 leader rounds with rounds completed up to and including
        // round 10. However because there were no blocks produced for authority 3
        // 2 leader rounds will be skipped.
        assert_eq!(last_commit.index(), 6);
        let all_stored_commits = core_fixture
            .store
            .scan_commits((0..=CommitIndex::MAX).into())
            .unwrap();
        assert_eq!(all_stored_commits.len(), 6);
    }

    pub(crate) async fn receive<T: Copy>(timeout: Duration, mut receiver: watch::Receiver<T>) -> T {
        tokio::time::timeout(timeout, receiver.changed())
            .await
            .expect("Timeout while waiting to read from receiver")
            .expect("Signal receive channel shouldn't be closed");
        *receiver.borrow_and_update()
    }

    #[tokio::test]
    async fn test_commit_and_notify_for_block_status() {
        telemetry_subscribers::init_for_testing();
        let (context, mut key_pairs) = Context::new_for_test(4);

        let context = Arc::new(context);

        let store = Arc::new(MemStore::new());
        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_consumer =
            TransactionConsumer::new(tx_receiver, priority_tx_receiver, context.clone());
        let mut block_status_subscriptions = FuturesUnordered::new();

        // Create a fully connected DAG with 8 rounds.
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=8).build();
        dag_builder.print();

        // Subscribe to all created "own" blocks. We know that for our node (A) we'll be
        // able to commit transactions up to round 4.
        for block in dag_builder.block_headers(1..=4) {
            if block.author() == context.own_index {
                let transaction_ref = TransactionRef {
                    round: block.round(),
                    author: block.author(),
                    transactions_commitment: block.transactions_commitment(),
                };
                let subscription =
                    transaction_consumer.subscribe_for_block_status_testing(transaction_ref);
                block_status_subscriptions.push(subscription);
            }
        }

        // write headers in store
        store
            .write(WriteBatch::default().block_headers(dag_builder.block_headers(1..=8)))
            .expect("We should expect a successful storing of headers");

        // write transactions in store
        store
            .write(WriteBatch::default().transactions(dag_builder.transactions(1..=8)))
            .expect("We should expect a successful storing of transactions");

        // create dag state after all blocks have been written to store
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));
        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));

        let (sender, _receiver) = unbounded_channel("consensus_output");
        let commit_consumer = CommitConsumer::new(sender.clone(), 0);
        let commit_observer = CommitObserver::new(
            context.clone(),
            commit_consumer,
            dag_state.clone(),
            store.clone(),
            leader_schedule.clone(),
        )
        .await;

        // Check no commits have been persisted to dag_state or store.
        let last_commit = store.read_last_commit().unwrap();
        assert!(last_commit.is_none());
        assert_eq!(dag_state.read().last_commit_index(), 0);

        // Now spin up core
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        // Need at least one subscriber to the block broadcast channel.
        let _block_receiver = signal_receivers.block_broadcast_receiver();
        let _core = Core::new(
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

        let last_commit = store
            .read_last_commit()
            .unwrap()
            .expect("last commit should be set");

        // The latest committed leader is from round 6 as the DAG is fully connected
        assert_eq!(last_commit.index(), 6);

        // Add timeout to prevent infinite waiting
        let timeout_duration = Duration::from_secs(10);
        let mut received_notifications = 0;
        let expected_notifications = block_status_subscriptions.len();

        loop {
            tokio::select! {
                result = block_status_subscriptions.next() => {
                    match result {
                        Some(status_result) => {
                            let status = status_result.unwrap();
                            assert!(matches!(status, BlockStatus::Sequenced(_)));
                            received_notifications += 1;

                            // If we received all expected notifications, break
                            if received_notifications >= expected_notifications {
                                break;
                            }
                        }
                        None => {
                            break;
                        }
                    }
                }
                _ = tokio::time::sleep(timeout_duration) => {
                    panic!("Test timed out after {timeout_duration:?}. Received {received_notifications}/{expected_notifications} notifications. \
                           This suggests notifications are not being sent properly.");
                }
            }
        }

        // Verify we got all expected notifications
        assert_eq!(
            received_notifications, expected_notifications,
            "Expected {expected_notifications} notifications but only received {received_notifications}"
        );
    }

    #[tokio::test]
    async fn test_compute_strong_vote() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context, store)));

        // Round-1 ack targets at authorities 2 and 3.
        let r1_a2 = VerifiedBlock::new_for_test(TestBlockHeader::new(1, 2).build());
        let r1_a3 = VerifiedBlock::new_for_test(TestBlockHeader::new(1, 3).build());

        // Leader at round=2, author=1, acknowledging the two round-1 blocks.
        let leader = VerifiedBlock::new_for_test(
            TestBlockHeader::new(2, 1)
                .set_acknowledgments(vec![r1_a2.reference(), r1_a3.reference()])
                .build(),
        );

        let add_data_for = |block: &VerifiedBlock| {
            let mut s = dag_state.write();
            s.accept_block_header(block.verified_block_header.clone(), DataSource::Test);
            s.add_transactions(block.verified_transactions.clone(), DataSource::Test);
        };

        let a1 = AuthorityIndex::new_for_test(1);
        let a2 = AuthorityIndex::new_for_test(2);
        let a3 = AuthorityIndex::new_for_test(3);

        // Empty DagState: leader and both acks are missing.
        {
            let sv = Core::compute_strong_vote(&dag_state.read(), &leader.verified_block_header);
            assert_eq!(sv.leader_authority, a1);
            assert!(sv.missing.contains(a1));
            assert!(sv.missing.contains(a2));
            assert!(sv.missing.contains(a3));
            assert_eq!(sv.missing.len(), 3);
            assert!(!sv.is_strong_vote());
        }

        // Leader and ack at author 2 present; ack at author 3 still missing.
        add_data_for(&leader);
        add_data_for(&r1_a2);
        {
            let sv = Core::compute_strong_vote(&dag_state.read(), &leader.verified_block_header);
            assert_eq!(sv.leader_authority, a1);
            assert!(!sv.missing.contains(a1));
            assert!(!sv.missing.contains(a2));
            assert!(sv.missing.contains(a3));
            assert_eq!(sv.missing.len(), 1);
            assert!(!sv.is_strong_vote());
        }

        // All data present: empty missing, strong vote.
        add_data_for(&r1_a3);
        {
            let sv = Core::compute_strong_vote(&dag_state.read(), &leader.verified_block_header);
            assert_eq!(sv.leader_authority, a1);
            assert!(sv.missing.is_empty());
            assert!(sv.is_strong_vote());
        }
    }

    #[tokio::test]
    async fn test_has_strong_vote_quorum() {
        let (context, _) = Context::new_for_test(4);
        let fixture = CoreTestFixture::new(
            context,
            vec![1; 4],
            AuthorityIndex::new_for_test(0),
            false,
            false,
            None,
        )
        .await;

        let leader = AuthorityIndex::new_for_test(1);
        let strong_vote = StrongVote {
            leader_authority: leader,
            missing: AuthoritySet::new(),
        };
        let mut blame_missing = AuthoritySet::new();
        blame_missing.insert(AuthorityIndex::new_for_test(3));
        let strong_blame = StrongVote {
            leader_authority: leader,
            missing: blame_missing,
        };

        let add_block = |round: Round, author: u8, sv: StrongVote| {
            let header = VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(round, author)
                    .set_version(TestBlockHeaderVersion::V2)
                    .set_strong_vote(Some(sv))
                    .build(),
            );
            fixture
                .core
                .dag_state
                .write()
                .accept_block_header(header, DataSource::Test);
        };

        // Empty DagState at round 5 -> no quorum.
        assert!(!fixture.core.has_strong_vote_quorum(5, leader));

        // 3 strong votes for `leader` at round 5 -> quorum.
        for author in [0u8, 1, 2] {
            add_block(5, author, strong_vote);
        }
        assert!(fixture.core.has_strong_vote_quorum(5, leader));

        // 2 strong votes for `leader` at round 6 -> below quorum.
        for author in [0u8, 1] {
            add_block(6, author, strong_vote);
        }
        assert!(!fixture.core.has_strong_vote_quorum(6, leader));

        // 2 strong votes + 1 strong blame for `leader` at round 7 -> below
        // quorum (blame does not count as vote).
        add_block(7, 0, strong_vote);
        add_block(7, 1, strong_vote);
        add_block(7, 2, strong_blame);
        assert!(!fixture.core.has_strong_vote_quorum(7, leader));

        // 3 strong votes at round 8 pinned to a different leader -> the
        // pinning filter rejects them and the quorum check returns false.
        let other = AuthorityIndex::new_for_test(2);
        let strong_vote_other = StrongVote {
            leader_authority: other,
            missing: AuthoritySet::new(),
        };
        for author in [0u8, 1, 2] {
            add_block(8, author, strong_vote_other);
        }
        assert!(!fixture.core.has_strong_vote_quorum(8, leader));

        // A vote from an authority excluded for equivocating does not count.
        for author in [0u8, 1, 2] {
            add_block(9, author, strong_vote);
        }
        assert!(fixture.core.has_strong_vote_quorum(9, leader));
        let misbehavior_store = fixture.core.dag_state.read().misbehavior_store().clone();
        for round in 1..=3 {
            misbehavior_store.record_equivocating_slot(
                AuthorityIndex::new_for_test(2),
                round,
                Round::MAX,
            );
        }
        assert!(!fixture.core.has_strong_vote_quorum(9, leader));
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn leader_blocks_defer_refs_voters_lack(#[values(false, true)] adaptive_acks: bool) {
        let (mut context, _) = Context::new_for_test(4);
        context
            .parameters
            .enable_starfish_speed_adaptive_acknowledgments = adaptive_acks;
        let min_block_delay = context.parameters.min_block_delay;
        let mut cores = create_cores(context, vec![1, 1, 1, 1]).await;
        let mut last_round_blocks = Vec::new();
        for round in 1..=2 {
            last_round_blocks = gossip_one_round(
                &mut cores,
                round,
                &last_round_blocks,
                min_block_delay,
                &mut BTreeSet::new(),
            )
            .await;
        }

        // Before the leader of round 3 proposes, make the two other voters
        // receive the author's blocks 4 rounds late, so they would lack its
        // round-2 block when voting at round 4.
        let leader = cores[0].core.leader(3);
        let author = AuthorityIndex::new_for_test(((leader.value() + 1) % 4) as u8);
        let lacked_ref = last_round_blocks
            .iter()
            .find(|block| block.author() == author)
            .unwrap()
            .reference();
        let leader_core = &mut cores[leader.value()].core;
        leader_core
            .dag_state
            .write()
            .set_pending_acknowledgments(vec![lacked_ref]);
        for (voter, _) in leader_core.context.committee.authorities() {
            if voter != leader && voter != author {
                leader_core
                    .acknowledgment_stats
                    .set_acknowledgment_depth(voter, author, 4);
            }
        }
        last_round_blocks = gossip_one_round(
            &mut cores,
            3,
            &last_round_blocks,
            min_block_delay,
            &mut BTreeSet::new(),
        )
        .await;
        let leader_block = last_round_blocks
            .iter()
            .find(|block| block.author() == leader)
            .unwrap();
        assert_eq!(
            leader_block.acknowledgments().contains(&lacked_ref),
            !adaptive_acks
        );

        // The leader's next block is not a leader block, so it acknowledges
        // the deferred ref although the voters still lack it.
        let next_blocks = gossip_one_round(
            &mut cores,
            4,
            &last_round_blocks,
            min_block_delay,
            &mut BTreeSet::new(),
        )
        .await;
        let next_block = next_blocks
            .iter()
            .find(|block| block.author() == leader)
            .unwrap();
        assert_eq!(
            next_block.acknowledgments().contains(&lacked_ref),
            adaptive_acks
        );
    }

    #[tokio::test]
    async fn acknowledgment_stats_recorded_only_when_enabled() {
        for adaptive_acks in [false, true] {
            let (mut context, _) = Context::new_for_test(4);
            context
                .parameters
                .enable_starfish_speed_adaptive_acknowledgments = adaptive_acks;
            let mut fixture = CoreTestFixture::new(
                context,
                vec![1; 4],
                AuthorityIndex::new_for_test(0),
                false,
                false,
                None,
            )
            .await;
            let block_ref =
                |round, author: u8| BlockRef::new(round, author.into(), BlockHeaderDigest::MIN);
            let header = VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(2, 1)
                    .set_ancestors(vec![block_ref(1, 1)])
                    .set_acknowledgments(vec![block_ref(1, 2)])
                    .build(),
            );
            fixture.core.record_acknowledgment_stats(&[header]);
            assert_eq!(
                fixture.core.acknowledgment_stats.samples(
                    AuthorityIndex::new_for_test(1),
                    AuthorityIndex::new_for_test(2)
                ),
                u32::from(adaptive_acks),
                "adaptive_acks={adaptive_acks}"
            );
        }
    }

    #[tokio::test]
    async fn strong_blame_metrics_recorded_on_both_ingest_paths() {
        let (context, _) = Context::new_for_test(4);
        let mut fixture = CoreTestFixture::new(
            context,
            vec![1; 4],
            AuthorityIndex::new_for_test(0),
            false,
            false,
            None,
        )
        .await;

        // Strong blame pinned to the local node (authority 0), naming
        // authority 3 as missing.
        let mut missing = AuthoritySet::new();
        missing.insert(AuthorityIndex::new_for_test(3));
        let blame = StrongVote {
            leader_authority: AuthorityIndex::new_for_test(0),
            missing,
        };

        // One blame arrives as a full block, the other as a bare header.
        let full_block = VerifiedBlock::new_for_test(
            TestBlockHeader::new(2, 1)
                .set_version(TestBlockHeaderVersion::V2)
                .set_strong_vote(Some(blame))
                .build(),
        );
        let header = VerifiedBlockHeader::new_for_test(
            TestBlockHeader::new(2, 2)
                .set_version(TestBlockHeaderVersion::V2)
                .set_strong_vote(Some(blame))
                .build(),
        );

        fixture
            .core
            .add_blocks(vec![full_block], DataSource::Test)
            .unwrap();
        fixture
            .core
            .add_block_headers(vec![header], DataSource::Test)
            .unwrap();

        let voter_count = |authority: u8| {
            let hostname = &fixture
                .core
                .context
                .committee
                .authority(AuthorityIndex::new_for_test(authority))
                .hostname;
            fixture
                .core
                .context
                .metrics
                .node_metrics
                .strong_blames_received_from_voter
                .with_label_values(&[hostname])
                .get()
        };
        assert_eq!(voter_count(1), 1);
        assert_eq!(voter_count(2), 1);

        let missing_hostname = &fixture
            .core
            .context
            .committee
            .authority(AuthorityIndex::new_for_test(3))
            .hostname;
        assert_eq!(
            fixture
                .core
                .context
                .metrics
                .node_metrics
                .strong_blames_received_for_author
                .with_label_values(&[missing_hostname])
                .get(),
            2
        );
    }

    #[test]
    fn skipped_rounds_respect_bounds() {
        // Nothing skipped.
        assert!(skipped_rounds_to_propose(5, 4, 0, 0).is_empty());
        // The clock passed one round.
        assert_eq!(skipped_rounds_to_propose(6, 4, 0, 0), 5..6);
        // Not at or below the round peers know we proposed in, nor at or
        // below the approximate quorum commit round.
        assert_eq!(skipped_rounds_to_propose(8, 4, 6, 0), 7..8);
        assert_eq!(skipped_rounds_to_propose(8, 4, 0, 6), 7..8);
        // Far behind: every round since the last proposal.
        assert_eq!(skipped_rounds_to_propose(50, 4, 0, 0), 5..50);
    }

    /// A core that receives the previous round's leader block only after a
    /// quorum of the next round's blocks proposes for the round the clock
    /// passed, voting for that leader, and then for the clock round.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn proposes_for_skipped_rounds() {
        telemetry_subscribers::init_for_testing();
        let (context, _) = Context::new_for_test(4);
        let min_block_delay = context.parameters.min_block_delay;
        let mut cores = create_cores(context, vec![1, 1, 1, 1]).await;

        let mut rounds_needing_timeout = BTreeSet::new();
        let mut last_round_blocks = Vec::new();
        for round in 1..=2 {
            last_round_blocks = gossip_one_round(
                &mut cores,
                round,
                &last_round_blocks,
                min_block_delay,
                &mut rounds_needing_timeout,
            )
            .await;
        }
        let round_2_blocks = last_round_blocks;

        let leader = cores[0].core.leader(2);
        let late = cores
            .iter()
            .position(|fixture| fixture.core.context.own_index != leader)
            .unwrap();
        let late_index = cores[late].core.context.own_index;

        // The other cores hold every round-2 block and propose round 3.
        sleep(min_block_delay).await;
        let mut round_3_blocks = Vec::new();
        for (index, fixture) in cores.iter_mut().enumerate() {
            if index == late {
                continue;
            }
            fixture
                .core
                .add_blocks(round_2_blocks.clone(), DataSource::Test)
                .unwrap();
            if fixture.core.last_proposed_round() < 3 {
                fixture
                    .core
                    .new_block(3, ReasonToCreateBlock::SoftTimeout)
                    .unwrap();
            }
            assert_eq!(fixture.core.last_proposed_round(), 3);
            round_3_blocks.push(fixture.core.last_proposed_block());
        }

        // The late core lacks the round-2 leader block: its clock reaches
        // round 3 but it does not propose, and the round-3 blocks, which
        // reference the leader block, are suspended.
        let late_core = &mut cores[late].core;
        let without_leader: Vec<_> = round_2_blocks
            .iter()
            .filter(|block| block.author() != leader)
            .cloned()
            .collect();
        late_core
            .add_blocks(without_leader, DataSource::Test)
            .unwrap();
        late_core
            .add_blocks(round_3_blocks.clone(), DataSource::Test)
            .unwrap();
        assert_eq!(late_core.last_proposed_round(), 2);
        assert_eq!(late_core.dag_state.read().threshold_clock_round(), 3);

        // The leader block arrives, the clock jumps to round 4 and the core
        // proposes for rounds 3 and 4.
        let leader_block = round_2_blocks
            .iter()
            .find(|block| block.author() == leader)
            .cloned()
            .unwrap();
        late_core
            .add_blocks(vec![leader_block], DataSource::Test)
            .unwrap();
        assert_eq!(late_core.dag_state.read().threshold_clock_round(), 4);
        assert_eq!(late_core.last_proposed_round(), 4);

        let caught_up = late_core
            .dag_state
            .read()
            .get_cached_block_header_at_slot(Slot::new(3, late_index))
            .expect("block for the skipped round");
        assert!(caught_up.is_strong_vote_for(leader));
        assert_eq!(
            late_core
                .context
                .metrics
                .node_metrics
                .proposed_blocks
                .with_label_values(&["CatchUp"])
                .get(),
            1
        );
        assert!(
            late_core
                .last_proposed_block()
                .ancestors()
                .contains(&caught_up.reference())
        );

        // Both were broadcast, oldest first.
        for round in [3, 4] {
            let block =
                tokio::time::timeout(Duration::from_secs(1), cores[late].block_receiver.recv())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(block.round(), round);
        }
    }

    /// After fast sync ends below the node's last commit, execution receives
    /// every commit in order.
    #[tokio::test]
    async fn fast_sync_ending_below_own_commits_sends_every_commit() {
        telemetry_subscribers::init_for_testing();
        // GIVEN a node that formed commits from block headers alone, so none of
        // its commits is solid.
        let (context, _) = Context::new_for_test(4);
        let mut fixture = CoreTestFixture::new(
            context.clone(),
            vec![1; 4],
            AuthorityIndex::new_for_test(0),
            true,
            false,
            None,
        )
        .await;
        let mut dag_builder = DagBuilder::new(Arc::new(context));
        dag_builder.layers(1..=8).build();
        fixture
            .core
            .add_block_headers(dag_builder.block_headers(1..=8), DataSource::Test)
            .unwrap();
        let own_last_commit_index = fixture.core.dag_state.read().last_commit_index();
        assert!(own_last_commit_index > 2);
        assert!(fixture.commit_receiver.try_recv().is_err());

        // WHEN fast sync delivers the same commits up to an index below the
        // node's last commit, and the components are reinitialized.
        fixture.core.dag_state.write().flush();
        let fast_sync_end = own_last_commit_index - 2;
        let commits = fixture
            .store
            .scan_commits((1..=fast_sync_end).into())
            .unwrap();
        let transactions: BTreeMap<TransactionRef, CommitmentVerifiedTransactions> = dag_builder
            .transactions(1..=8)
            .into_iter()
            .map(|transactions| (transactions.transaction_ref(), transactions))
            .collect();
        let misbehavior_counts = fixture
            .core
            .dag_state
            .read()
            .misbehavior_store()
            .snapshot_totals();
        let committed_subdags = commits
            .iter()
            .map(|commit| {
                CommittedSubDag::new(
                    commit.leader(),
                    vec![],
                    commit.block_headers().to_vec(),
                    commit
                        .committed_transactions()
                        .iter()
                        .map(|tx_ref| transactions[tx_ref].clone())
                        .collect(),
                    commit.timestamp_ms(),
                    commit.reference(),
                    commit.reputation_scores().to_vec(),
                    misbehavior_counts.clone(),
                )
            })
            .collect();
        fixture
            .core
            .handle_committed_sub_dags_from_fast_sync(FastSyncOutput {
                commits,
                committed_subdags,
                voting_block_headers: vec![],
            })
            .unwrap();
        fixture
            .core
            .reinitialize_components(dag_builder.block_headers(1..=8))
            .await
            .unwrap();

        // THEN once the payloads arrive and the DAG grows, execution receives
        // every commit index in order.
        fixture
            .core
            .add_transactions(dag_builder.transactions(1..=8), DataSource::Test)
            .unwrap();
        dag_builder.layers(9..=12).build();
        fixture
            .core
            .add_blocks(dag_builder.blocks(9..=12), DataSource::Test)
            .unwrap();
        let last_commit_index = fixture.core.dag_state.read().last_commit_index();
        assert!(last_commit_index > own_last_commit_index);
        let mut sent_indices = Vec::new();
        while let Ok(sub_dag) = fixture.commit_receiver.try_recv() {
            sent_indices.push(sub_dag.commit_ref.index);
        }
        assert_eq!(sent_indices, (1..=last_commit_index).collect::<Vec<_>>());
    }

    /// When fast sync ends, a node proposes and broadcasts a block without
    /// waiting for another header if a proposal is due, and signals the
    /// current round either way.
    #[rstest]
    #[case::proposal_due(0, Some(5), 6)]
    #[case::behind_quorum_commit_round(5, None, 5)]
    #[tokio::test]
    async fn fast_sync_reinitialization_proposes_only_when_due(
        #[case] quorum_commit_index: CommitIndex,
        #[case] proposed_round: Option<Round>,
        #[case] signaled_round: Round,
    ) {
        telemetry_subscribers::init_for_testing();
        // GIVEN a node that stored peer headers before fast sync: authorities
        // 1, 2 and 3 up to round 4, and only 1 and 2 at round 5, so a quorum at
        // round 5 needs this node's block. The node has no commits and peers
        // voted for commits up to `quorum_commit_index`; at 5 the approximate
        // quorum commit round reaches round 5, so no proposal is due.
        let (context, _) = Context::new_for_test(4);
        let own_index = AuthorityIndex::new_for_test(0);
        let mut fixture =
            CoreTestFixture::new(context.clone(), vec![1; 4], own_index, false, false, None).await;
        let mut dag_builder = DagBuilder::new(Arc::new(context));
        dag_builder
            .layers(1..=4)
            .authorities(vec![own_index])
            .skip_block()
            .build();
        dag_builder
            .layers(5..=5)
            .authorities(vec![own_index, AuthorityIndex::new_for_test(3)])
            .skip_block()
            .build();
        {
            let mut dag_state = fixture.core.dag_state.write();
            dag_state.accept_block_headers(dag_builder.block_headers(1..=5), DataSource::Test);
            dag_state.set_fast_sync_ongoing_flag(true);
            dag_state.flush();
        }
        for author in 1..=3 {
            let header = VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(5, author)
                    .set_commit_votes(vec![CommitRef::new(quorum_commit_index, CommitDigest::MIN)])
                    .build(),
            );
            fixture.core.commit_vote_monitor.observe_block(&header);
        }
        assert_eq!(fixture.core.last_proposed_round(), 1);
        let mut block_receiver = fixture.signal_receivers.block_broadcast_receiver();
        let mut new_round_receiver = fixture.signal_receivers.new_round_receiver();
        new_round_receiver.mark_unchanged();

        // WHEN fast sync ends.
        fixture.core.reinitialize_components(vec![]).await.unwrap();

        // THEN, only if a proposal is due, the node broadcasts blocks up to
        // round 5; it signals the current round either way.
        let last_broadcast_round = iter::from_fn(|| block_receiver.try_recv().ok())
            .last()
            .map(|block| block.round());
        assert_eq!(last_broadcast_round, proposed_round);
        assert_eq!(
            fixture.core.last_proposed_round(),
            proposed_round.unwrap_or(1)
        );
        assert!(new_round_receiver.has_changed().unwrap());
        assert_eq!(*new_round_receiver.borrow(), signaled_round);
    }

    /// When fast sync ends, the first `NewHeader` message for each fetched
    /// header carries the commitment of every fetched header it acknowledges,
    /// whatever order the headers were fetched in.
    #[tokio::test]
    async fn fast_sync_reinitialization_reports_commitments_of_acknowledged_headers() {
        telemetry_subscribers::init_for_testing();
        // GIVEN headers fetched in reverse round order, where each header above
        // round 1 acknowledges every header of the round before.
        let (context, _) = Context::new_for_test(4);
        let mut fixture = CoreTestFixture::new(
            context.clone(),
            vec![1; 4],
            AuthorityIndex::new_for_test(0),
            true,
            false,
            None,
        )
        .await;
        let mut dag_builder = DagBuilder::new(Arc::new(context));
        dag_builder.layers(1..=4).build();
        let headers = dag_builder.block_headers(1..=4);
        let commitments: BTreeMap<BlockRef, TransactionsCommitment> = headers
            .iter()
            .map(|header| (header.reference(), header.transactions_commitment()))
            .collect();
        let (sender, mut receiver) = monitored_mpsc::channel("cordial_knowledge", 1000);
        let (eviction_sender, _eviction_receiver) = watch::channel(EvictionRounds::default());
        fixture
            .core
            .dag_state
            .write()
            .set_cordial_knowledge_senders(sender, eviction_sender);

        // WHEN fast sync ends.
        fixture
            .core
            .reinitialize_components(headers.into_iter().rev().collect())
            .await
            .unwrap();

        // THEN the first message for each header, the one `CordialKnowledge`
        // keeps, comes in round order and has every acknowledged commitment.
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
            if reported.contains(&header.reference()) {
                continue;
            }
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
        assert!(
            commitments
                .keys()
                .all(|block_ref| reported.contains(block_ref))
        );
        assert!(checked_acknowledgments > 0);
    }

    /// Ancestors leave out an authority excluded for equivocating. While the
    /// others have no quorum at the parent round, they include its block only
    /// when allowed, and only in a version a block at the proposal's round has
    /// as a parent.
    #[tokio::test]
    async fn test_ancestors_leave_out_authority_excluded_for_equivocating() {
        let (context, _) = Context::new_for_test(4);
        let mut fixture = CoreTestFixture::new(
            context,
            vec![1; 4],
            AuthorityIndex::new_for_test(0),
            false,
            false,
            None,
        )
        .await;
        let core = &mut fixture.core;
        let equivocator = AuthorityIndex::new_for_test(3);
        let misbehavior_store = core.dag_state.read().misbehavior_store().clone();
        for round in 1..=3 {
            misbehavior_store.record_equivocating_slot(equivocator, round, Round::MAX);
        }
        let excluded_for_equivocating = misbehavior_store.authorities_excluded_for_equivocating();
        core.try_propose(ReasonToCreateBlock::MaxLeaderTimeout)
            .unwrap();
        assert_eq!(core.last_proposed_round(), 1);
        let own = core.last_proposed_block_header().reference();

        let accept = |core: &Core, header: TestBlockHeader| {
            let header = VerifiedBlockHeader::new_for_test(header.build());
            let reference = header.reference();
            core.dag_state
                .write()
                .accept_block_header(header, DataSource::Test);
            reference
        };
        let round_1_ancestors = |core: &mut Core, use_excluded_parents: bool| {
            core.ancestors_to_propose(2, &excluded_for_equivocating, use_excluded_parents)
                .map(|ancestors| {
                    ancestors
                        .iter()
                        .filter(|ancestor| ancestor.round() == 1)
                        .map(|ancestor| ancestor.reference())
                        .collect::<Vec<_>>()
                })
        };

        let authority_1 = accept(core, TestBlockHeader::new(1, 1));
        let versions = [10, 20].map(|timestamp_ms| {
            accept(
                core,
                TestBlockHeader::new(1, 3).set_timestamp_ms(timestamp_ms),
            )
        });
        // The round-2 block below has the lower version as a parent; the two
        // versions must differ for the check of which one is used.
        let referenced = *versions.iter().min().unwrap();
        assert_ne!(referenced, *versions.iter().max().unwrap());
        assert_eq!(round_1_ancestors(core, false), None);
        assert_eq!(round_1_ancestors(core, true), None);

        accept(
            core,
            TestBlockHeader::new(2, 2).set_ancestors(vec![authority_1, referenced]),
        );
        assert_eq!(round_1_ancestors(core, false), None);
        assert_eq!(
            round_1_ancestors(core, true),
            Some(vec![own, authority_1, referenced])
        );

        let authority_2 = accept(core, TestBlockHeader::new(1, 2));
        for use_excluded_parents in [false, true] {
            assert_eq!(
                round_1_ancestors(core, use_excluded_parents),
                Some(vec![own, authority_1, authority_2])
            );
        }
    }

    /// A forced proposal that finds the parent round without a quorum once an
    /// authority is excluded for equivocating creates no block. A later
    /// attempt at the same round is forced too, and creates the block once a
    /// block at that round has the excluded authority's block as a parent.
    #[tokio::test]
    async fn test_forced_proposal_waits_for_block_with_excluded_parent() {
        let (context, _) = Context::new_for_test(4);
        let mut fixture = CoreTestFixture::new(
            context,
            vec![1; 4],
            AuthorityIndex::new_for_test(0),
            false,
            false,
            None,
        )
        .await;
        let core = &mut fixture.core;
        core.try_propose(ReasonToCreateBlock::MaxLeaderTimeout)
            .unwrap();
        assert_eq!(core.last_proposed_round(), 1);

        let accept = |core: &Core, header: TestBlockHeader| {
            let header = VerifiedBlockHeader::new_for_test(header.build());
            let reference = header.reference();
            core.dag_state
                .write()
                .accept_block_header(header, DataSource::Test);
            reference
        };
        let equivocator = AuthorityIndex::new_for_test(3);
        let authority_1 = accept(core, TestBlockHeader::new(1, 1));
        let equivocator_block = accept(core, TestBlockHeader::new(1, 3));
        // The clock counted the equivocator's block before it was excluded.
        assert_eq!(core.dag_state.read().threshold_clock_round(), 2);
        let misbehavior_store = core.dag_state.read().misbehavior_store().clone();
        for round in 1..=3 {
            misbehavior_store.record_equivocating_slot(equivocator, round, Round::MAX);
        }

        core.try_propose(ReasonToCreateBlock::MaxLeaderTimeout)
            .unwrap();
        assert_eq!(core.last_proposed_round(), 1);

        accept(
            core,
            TestBlockHeader::new(2, 2).set_ancestors(vec![authority_1, equivocator_block]),
        );
        core.try_propose(ReasonToCreateBlock::AddBlockHeader)
            .unwrap();
        assert_eq!(core.last_proposed_round(), 2);
        assert!(
            core.last_proposed_block()
                .ancestors()
                .contains(&equivocator_block)
        );
    }

    /// Proposals wait neither for the block of a leader excluded for
    /// equivocating nor, once that block arrives, for strong votes for it.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_no_wait_for_leader_excluded_for_equivocating() {
        let (context, _) = Context::new_for_test(4);
        let min_block_delay = context.parameters.min_block_delay;
        let mut all_cores = create_cores(context, vec![1, 1, 1, 1]).await;
        // Authority 3 leads round 3 and stops proposing after it. Its round-3
        // block reaches the others a round late.
        let leader = AuthorityIndex::new_for_test(3);
        for core_fixture in &all_cores[..3] {
            assert_eq!(core_fixture.core.leader(3), leader);
            let misbehavior_store = core_fixture
                .core
                .dag_state
                .read()
                .misbehavior_store()
                .clone();
            for round in 1..=3 {
                misbehavior_store.record_equivocating_slot(leader, round, Round::MAX);
            }
        }

        let mut last_round_blocks = Vec::<VerifiedBlock>::new();
        let mut leader_block = None;
        for round in 1..=5 {
            let proposers = if round <= 3 { 4 } else { 3 };
            match round {
                4 => leader_block = last_round_blocks.pop(),
                5 => last_round_blocks.extend(leader_block.take()),
                _ => {}
            }
            let mut this_round_blocks = Vec::new();
            for core_fixture in &mut all_cores[..proposers] {
                sleep(min_block_delay).await;
                core_fixture
                    .core
                    .add_blocks(last_round_blocks.clone(), DataSource::Test)
                    .unwrap();
                if core_fixture.core.last_proposed_round() < round {
                    let reason = if round <= 3 {
                        ReasonToCreateBlock::MaxLeaderTimeout
                    } else {
                        ReasonToCreateBlock::AddBlockHeader
                    };
                    core_fixture.core.try_propose(reason).unwrap();
                }
                assert_eq!(core_fixture.core.last_proposed_round(), round);
                this_round_blocks.push(core_fixture.core.last_proposed_block());
            }
            last_round_blocks = this_round_blocks;
        }
    }

    /// A block carries no strong vote for a leader excluded for equivocating,
    /// whether or not it keeps the leader's block for the parent quorum, and
    /// passes the block verifier.
    #[tokio::test]
    async fn test_no_strong_vote_for_leader_excluded_for_equivocating() {
        let leader = AuthorityIndex::new_for_test(1);
        let strong_vote = Some(StrongVote {
            leader_authority: leader,
            missing: AuthoritySet::new(),
        });
        // Leaving out the leader's block, round 1 has a quorum only with
        // authority 3's block.
        for (round_1_authors, keeps_leader) in [([1, 2].as_slice(), true), (&[1, 2, 3], false)] {
            let (context, _) = Context::new_for_test(4);
            let mut fixture = CoreTestFixture::new(
                context,
                vec![1; 4],
                AuthorityIndex::new_for_test(0),
                false,
                false,
                None,
            )
            .await;
            let core = &mut fixture.core;
            core.try_propose(ReasonToCreateBlock::MaxLeaderTimeout)
                .unwrap();
            assert_eq!(core.last_proposed_round(), 1);
            assert_eq!(core.leader(1), leader);
            let misbehavior_store = core.dag_state.read().misbehavior_store().clone();
            for round in 101..=103 {
                misbehavior_store.record_equivocating_slot(leader, round, Round::MAX);
            }
            let mut leader_block = Vec::new();
            for &author in round_1_authors {
                let header =
                    VerifiedBlockHeader::new_for_test(TestBlockHeader::new(1, author).build());
                if header.author() == leader {
                    leader_block.push(header.reference());
                }
                core.dag_state
                    .write()
                    .accept_block_header(header, DataSource::Test);
            }
            // Authority 2's round-2 block has the leader's block as a parent.
            let header = VerifiedBlockHeader::new_for_test(
                TestBlockHeader::new(2, 2)
                    .set_ancestors(leader_block)
                    .build(),
            );
            core.dag_state
                .write()
                .accept_block_header(header, DataSource::Test);

            let excluded_for_equivocating =
                misbehavior_store.authorities_excluded_for_equivocating();
            let ancestors = core
                .ancestors_to_propose(2, &excluded_for_equivocating, true)
                .unwrap();
            let block = core.build_block(
                2,
                strong_vote,
                ReasonToCreateBlock::MaxLeaderTimeout,
                &excluded_for_equivocating,
                ancestors,
            );
            assert!(block.strong_vote().is_none());
            assert_eq!(
                block
                    .ancestors()
                    .iter()
                    .any(|ancestor| Slot::from(*ancestor) == Slot::new(1, leader)),
                keeps_leader
            );
            let verifier = SignedBlockVerifier::new(
                core.context.clone(),
                Arc::new(NoopTransactionVerifier {}),
            );
            let signed: SignedBlockHeader =
                bcs::from_bytes(block.verified_block_header.serialized()).unwrap();
            verifier.verify(&signed).unwrap();
        }
    }
}
