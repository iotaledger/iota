// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! CommitSyncer implements efficient synchronization of committed data.
//!
//! During the operation of a committee of authorities for consensus, one or
//! more authorities can fall behind the quorum in their received and accepted
//! blocks. This can happen due to network disruptions, host crash, or other
//! reasons. Authorities fell behind need to catch up to the quorum to be able
//! to vote on the latest leaders. So efficient synchronization is necessary
//! to minimize the impact of temporary disruptions and maintain smooth
//! operations of the network.
//! CommitSyncer achieves efficient synchronization by relying on the following:
//! when blocks are included in commits with >= 2f+1 certifiers by stake, these
//! blocks must have passed verifications on some honest validators, so
//! re-verifying them is unnecessary. In fact, the quorum certified commits
//! themselves can be trusted to be sent to IOTA directly, but for simplicity
//! this is not done. Blocks from trusted commits still go through Core and
//! committer.
//!
//! Another way CommitSyncer improves the efficiency of synchronization is
//! parallel fetching: commits have a simple dependency graph (linear), so it is
//! easy to fetch ranges of commits in parallel.
//!
//! Commit synchronization is an expensive operation, involving transferring
//! large amount of data via the network. And it is not on the critical path of
//! block processing. So the heuristics for synchronization, including triggers
//! and retries, should be chosen to favor throughput and efficient resource
//! usage, over faster reactions.

pub mod fast;
pub mod regular;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use bytes::Bytes;
use itertools::Itertools;
use parking_lot::RwLock;
#[cfg(not(test))]
use rand::prelude::SliceRandom as _;
use rand::{SeedableRng as _, rng, rngs::StdRng};
use starfish_config::AuthorityIndex;
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{Instant, sleep},
};
use tracing::{info, warn};

use crate::{
    BlockRef, CommitConsumerMonitor, CommitIndex, Transaction, VerifiedBlockHeader,
    block_header::{
        BlockHeaderAPI, CommitmentVerifiedTransactions, GENESIS_ROUND, SignedBlockHeader,
        TransactionsCommitment,
    },
    block_verifier::{BlockVerifier, serialized_transactions_size_limit},
    commit::{Commit, CommitAPI as _, CommitDigest, CommitRange, CommitRef, TrustedCommit},
    commit_vote_monitor::CommitVoteMonitor,
    context::Context,
    core_thread::CoreThreadDispatcher,
    dag_state::{DagState, DataSource},
    encoder::{ShardEncoder, create_encoder},
    error::{ConsensusError, ConsensusResult},
    header_synchronizer::HeaderSynchronizerHandle,
    misbehavior_store::MisbehaviorStore,
    network::NetworkClient,
    stake_aggregator::{QuorumThreshold, StakeAggregator},
    transaction_ref::TransactionRef,
};

/// Allowed multiplicity of commit vote headers per authority in a
/// fetch-commits response.
// TODO: Reduce to 1 once all networks serve certifier votes deduplicated by
// author, so a response never needs more than one header per authority.
pub(crate) const MAX_COMMIT_VOTE_HEADERS_PER_AUTHORITY: usize = 2;

pub(crate) enum CommitSyncType {
    Fast,
    Regular,
}

impl CommitSyncType {
    pub(crate) fn commit_sync_batch_size(&self, context: &Context) -> u32 {
        match self {
            CommitSyncType::Fast => context.parameters.fast_commit_sync_batch_size,
            CommitSyncType::Regular => context.parameters.commit_sync_batch_size,
        }
    }

    /// Maximum number of commits a peer may return for `commit_range`. This is
    /// the bound `verify_commits` enforces and the same bound the streaming
    /// fetch loop applies before buffering. Fast sync extends past the
    /// requested range end to reach a certifiable commit, so it accepts up to
    /// twice the requested range; regular sync stays within it.
    pub(crate) fn max_commits_per_response(&self, commit_range: &CommitRange) -> usize {
        match self {
            CommitSyncType::Fast => 2 * commit_range.size(),
            CommitSyncType::Regular => commit_range.size(),
        }
    }

    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            CommitSyncType::Fast => "fast_commit_sync",
            CommitSyncType::Regular => "commit_sync",
        }
    }

    /// Fetch source under which peer responsiveness is tracked. The two sync
    /// types are tracked separately because they call different endpoints: fast
    /// sync asks one request for the commits and their transactions and keeps
    /// only the prefix the peer covered, while regular sync fetches headers and
    /// transactions in requests of their own and tolerates a peer that returns
    /// no transactions. A peer that consistently fails one may serve the other
    /// well.
    pub(crate) fn data_source(&self) -> DataSource {
        match self {
            CommitSyncType::Fast => DataSource::FastCommitSyncer,
            CommitSyncType::Regular => DataSource::CommitSyncer,
        }
    }

    pub(crate) fn should_schedule(
        &self,
        gap: u32,
        commit_sync_gap_threshold: u32,
        fast_commit_sync_enabled: bool,
    ) -> bool {
        match self {
            CommitSyncType::Fast => fast_commit_sync_enabled && gap > commit_sync_gap_threshold,
            CommitSyncType::Regular => {
                !fast_commit_sync_enabled || gap <= commit_sync_gap_threshold
            }
        }
    }
}

/// Verifies that each fetched header is one of the requested ones and comes at
/// most once, in any order. Requested refs must be distinct. Fewer headers than
/// requested are accepted, since an honest peer leaves out the headers it does
/// not store.
pub(crate) fn verify_fetched_headers(
    peer: AuthorityIndex,
    request_block_refs: &[BlockRef],
    serialized_block_headers: Vec<Bytes>,
) -> ConsensusResult<Vec<VerifiedBlockHeader>> {
    if serialized_block_headers.len() > request_block_refs.len() {
        return Err(ConsensusError::TooManyFetchedHeadersReturned {
            peer,
            requested: request_block_refs.len(),
            received: serialized_block_headers.len(),
        });
    }
    let mut pending_refs: BTreeSet<BlockRef> = request_block_refs.iter().cloned().collect();
    serialized_block_headers
        .into_iter()
        .map(|serialized| {
            let header = VerifiedBlockHeader::new_from_bytes(serialized)?;
            if !pending_refs.remove(&header.reference()) {
                return Err(ConsensusError::UnexpectedBlockHeaderForCommit {
                    peer,
                    received: header.reference(),
                });
            }
            Ok(header)
        })
        .collect()
}

// Handle to stop the CommitSyncer loop.
pub(crate) struct CommitSyncerHandle {
    schedule_task: JoinHandle<()>,
    tx_shutdown: oneshot::Sender<()>,
}

impl CommitSyncerHandle {
    pub(crate) async fn stop(self) {
        let _ = self.tx_shutdown.send(());
        // Do not abort schedule task, which waits for fetches to shut down.
        if let Err(e) = self.schedule_task.await {
            if e.is_panic() {
                std::panic::resume_unwind(e.into_panic());
            }
        }
    }
}

pub(crate) struct Inner<C: NetworkClient> {
    pub(crate) context: Arc<Context>,
    pub(crate) core_thread_dispatcher: Arc<dyn CoreThreadDispatcher>,
    pub(crate) commit_vote_monitor: Arc<CommitVoteMonitor>,
    pub(crate) commit_consumer_monitor: Arc<CommitConsumerMonitor>,
    pub(crate) network_client: Arc<C>,
    pub(crate) block_verifier: Arc<dyn BlockVerifier>,
    pub(crate) dag_state: Arc<RwLock<DagState>>,
    pub(crate) header_synchronizer: Arc<HeaderSynchronizerHandle>,
    pub(crate) misbehavior_store: Arc<MisbehaviorStore>,
    pub(crate) sync_type: CommitSyncType,
    /// Present only when `FastCommitSyncer` is enabled. The atomic is seeded at
    /// startup from the durable `DagState::fast_sync_ongoing()` flag so
    /// that a restart during fast sync correctly pauses regular syncing
    /// before fast sync's own loop has had a chance to run. After
    /// startup, fast sync owns the atomic and updates it each schedule
    /// iteration — the durable flag is not reactive enough for runtime
    /// gating. `None` on deployments where fast sync is disabled.
    pub(crate) fast_sync_active: Option<Arc<AtomicBool>>,
}

impl<C: NetworkClient> Inner<C> {
    /// Verifies the commits and also certifies them using the provided vote
    /// blocks for the last commit. The method returns the trusted commits
    /// and the verified voting block headers.
    pub(crate) fn verify_commits(
        &self,
        peer: AuthorityIndex,
        commit_range: CommitRange,
        serialized_commits: Vec<Bytes>,
        serialized_vote_blocks_headers: Vec<Bytes>,
        max_commits: usize,
    ) -> ConsensusResult<(Vec<TrustedCommit>, Vec<VerifiedBlockHeader>)> {
        verify_commits(
            &self.context,
            self.block_verifier.as_ref(),
            &self.misbehavior_store,
            peer,
            commit_range,
            serialized_commits,
            serialized_vote_blocks_headers,
            max_commits,
        )
    }

    /// Moves the peers that have voted for `commit_index` or later, other than
    /// those in `excluded`, ahead of the rest, keeping the order within each
    /// group. Does nothing unless
    /// `enable_commit_sync_peer_selection_by_commit_votes` is set.
    pub(crate) fn order_voters_first(
        &self,
        authorities: &mut [AuthorityIndex],
        commit_index: CommitIndex,
        excluded: &BTreeSet<AuthorityIndex>,
    ) {
        if !self
            .context
            .parameters
            .enable_commit_sync_peer_selection_by_commit_votes
        {
            return;
        }
        authorities.sort_by_cached_key(|authority| {
            excluded.contains(authority)
                || !self
                    .commit_vote_monitor
                    .has_voted_for_commit(*authority, commit_index)
        });
    }
}

/// Rejects a deserialized commit that is not V3, the only variant honest peers
/// create. Called on commits received over the network in `verify_commits`;
/// recovery from local store is trusted and skips this check.
pub(crate) fn check_commit_version(commit: &Commit) -> ConsensusResult<()> {
    let actual = match commit {
        Commit::V1(_) => "V1",
        Commit::V2(_) => "V2",
        Commit::V3(_) => return Ok(()),
    };
    Err(ConsensusError::WrongCommitVersion { actual })
}

/// Validates every `AuthorityIndex` carried by a fetched commit against the
/// committee, so malformed indices are rejected at ingress with peer
/// attribution instead of panicking later when commit content is indexed
/// into per-authority state.
fn verify_commit_authority_indices(
    context: &Context,
    peer: AuthorityIndex,
    commit: &Commit,
) -> ConsensusResult<()> {
    let committee = &context.committee;
    let check = |index: AuthorityIndex| -> ConsensusResult<()> {
        if !committee.is_valid_index(index) {
            return Err(ConsensusError::InvalidAuthorityIndexRequested {
                index,
                max: committee.size(),
                peer,
            });
        }
        Ok(())
    };
    check(commit.leader().author)?;
    for block_ref in commit.block_headers() {
        check(block_ref.author)?;
    }
    for transaction_ref in commit.committed_transactions() {
        check(transaction_ref.author)?;
    }
    for (index, _) in commit.reputation_scores() {
        check(*index)?;
    }
    Ok(())
}

/// Free-function form of `Inner::verify_commits`, taking only the inputs the
/// verification actually uses (`Context` and `BlockVerifier`). Lets tests
/// exercise the full deserialize-and-verify path without constructing a full
/// `Inner<C>` fixture.
pub(crate) fn verify_commits(
    context: &Arc<Context>,
    block_verifier: &dyn BlockVerifier,
    misbehavior_store: &MisbehaviorStore,
    peer: AuthorityIndex,
    commit_range: CommitRange,
    serialized_commits: Vec<Bytes>,
    serialized_vote_blocks_headers: Vec<Bytes>,
    max_commits: usize,
) -> ConsensusResult<(Vec<TrustedCommit>, Vec<VerifiedBlockHeader>)> {
    // Every rejection is recorded once against the serving peer, except a vote
    // header that fails verification, which also charges its author when its
    // signature is valid.
    let reject = |e: ConsensusError| {
        misbehavior_store.record_fault(&e, None, [peer]);
        e
    };

    // Validate response size - peer should not return more than max_commits
    if serialized_commits.len() > max_commits {
        return Err(reject(ConsensusError::TooManyCommitsFromPeer {
            peer,
            count: serialized_commits.len() as CommitIndex,
            limit: max_commits as CommitIndex,
        }));
    }

    // One vote header per authority certifies a commit, but servers that do
    // not dedup votes by author may legitimately serve a few more (e.g. an
    // author re-including its vote in a block after crash recovery), so allow
    // some multiplicity while still bounding signature verification work.
    let max_vote_headers = context
        .committee
        .size()
        .saturating_mul(MAX_COMMIT_VOTE_HEADERS_PER_AUTHORITY);
    if serialized_vote_blocks_headers.len() > max_vote_headers {
        return Err(reject(ConsensusError::TooManyCommitVoteHeaders {
            peer,
            count: serialized_vote_blocks_headers.len(),
            limit: max_vote_headers,
        }));
    }

    // Parse and verify commits.
    let mut commits = Vec::new();
    for serialized in &serialized_commits {
        let commit: Commit =
            bcs::from_bytes(serialized).map_err(|e| reject(ConsensusError::MalformedCommit(e)))?;
        check_commit_version(&commit).map_err(reject)?;
        verify_commit_authority_indices(context, peer, &commit).map_err(reject)?;
        let digest = TrustedCommit::compute_digest(serialized);
        if commits.is_empty() {
            // start is inclusive, so first commit must be at the start index.
            if commit.index() != commit_range.start() {
                return Err(reject(ConsensusError::UnexpectedStartCommit {
                    peer,
                    start: commit_range.start(),
                    commit: Box::new(commit),
                }));
            }
        } else {
            // Verify next commit increments index and references the previous digest.
            let (last_commit_digest, last_commit): &(CommitDigest, Commit) =
                commits.last().unwrap();
            if commit.index() != last_commit.index() + 1
                || &commit.previous_digest() != last_commit_digest
            {
                return Err(reject(ConsensusError::UnexpectedCommitSequence {
                    peer,
                    prev_commit: Box::new(last_commit.clone()),
                    curr_commit: Box::new(commit),
                }));
            }
        }
        commits.push((digest, commit));
    }
    let Some((end_commit_digest, end_commit)) = commits.last() else {
        return Err(reject(ConsensusError::NoCommitReceived { peer }));
    };

    // Parse and verify blocks. Then accumulate votes on the end commit.
    let end_commit_ref = CommitRef::new(end_commit.index(), *end_commit_digest);
    let mut stake_aggregator = StakeAggregator::<QuorumThreshold>::new();
    let mut verified_voting_headers = Vec::new();
    for serialized_block_header in serialized_vote_blocks_headers {
        let signed_block_header: SignedBlockHeader = bcs::from_bytes(&serialized_block_header)
            .map_err(|e| reject(ConsensusError::MalformedHeader(e)))?;
        // The block signature needs to be verified.
        if let Err(e) = block_verifier.verify(&signed_block_header) {
            misbehavior_store.record_fault(&e, Some(signed_block_header.slot()), [peer]);
            return Err(e);
        }
        for vote in signed_block_header.commit_votes() {
            if *vote == end_commit_ref {
                stake_aggregator.add(signed_block_header.author(), &context.committee);
            }
        }
        // Store the verified voting block header
        verified_voting_headers.push(VerifiedBlockHeader::new_verified(
            signed_block_header,
            serialized_block_header,
        ));
    }

    // Check if the end commit has enough votes.
    if !stake_aggregator.reached_threshold(&context.committee) {
        return Err(reject(ConsensusError::NotEnoughCommitVotes {
            stake: stake_aggregator.stake(),
            peer,
            commit: Box::new(end_commit.clone()),
        }));
    }

    let trusted_commits = commits
        .into_iter()
        .zip(serialized_commits)
        .map(|((_d, c), s)| TrustedCommit::new_trusted(c, s))
        .collect();
    Ok((trusted_commits, verified_voting_headers))
}

/// Verifies each payload of a committed block against the transactions
/// commitment in its ref and returns the payloads keyed by transaction
/// reference. Records each rejection against `peer`.
pub(crate) fn verify_transactions_commitments(
    context: &Arc<Context>,
    misbehavior_store: &MisbehaviorStore,
    peer: AuthorityIndex,
    serialized_transactions: BTreeMap<TransactionRef, Bytes>,
) -> ConsensusResult<BTreeMap<TransactionRef, CommitmentVerifiedTransactions>> {
    let mut verified_transactions_map = BTreeMap::new();
    let mut encoder = create_encoder(context);
    let size_limit = serialized_transactions_size_limit(context);
    for (transaction_ref, inner_serialized_transactions) in serialized_transactions {
        let verified_transactions = verify_transactions_commitment(
            context,
            &mut encoder,
            size_limit,
            peer,
            transaction_ref,
            inner_serialized_transactions,
        )
        .inspect_err(|e| misbehavior_store.record_fault(e, None, [peer]))?;
        verified_transactions_map.insert(transaction_ref, verified_transactions);
    }

    Ok(verified_transactions_map)
}

/// Checks one payload against the commitment in `transaction_ref`, then
/// parses it. A parse failure is returned only for a payload that matches the
/// commitment.
fn verify_transactions_commitment(
    context: &Arc<Context>,
    encoder: &mut Box<dyn ShardEncoder + Send + Sync>,
    size_limit: usize,
    peer: AuthorityIndex,
    transaction_ref: TransactionRef,
    inner_serialized_transactions: Bytes,
) -> ConsensusResult<CommitmentVerifiedTransactions> {
    // Range-check the author and round before any consumer indexes the
    // committee by author.
    if !context.committee.is_valid_index(transaction_ref.author) {
        return Err(ConsensusError::InvalidAuthorityIndexRequested {
            index: transaction_ref.author,
            max: context.committee.size(),
            peer,
        });
    }
    if transaction_ref.round == GENESIS_ROUND {
        return Err(ConsensusError::UnexpectedGenesisRequested { peer });
    }
    // Bound the peer-supplied payload before erasure-encoding it.
    if inner_serialized_transactions.len() > size_limit {
        return Err(ConsensusError::SerializedTransactionsTooLarge {
            size: inner_serialized_transactions.len(),
            limit: size_limit,
        });
    }
    // Step 1: Verify that the transaction commitment matches.
    if transaction_ref.transactions_commitment
        != TransactionsCommitment::compute_transactions_commitment(
            &inner_serialized_transactions,
            context,
            encoder,
        )?
    {
        return Err(ConsensusError::TransactionCommitmentFailure {
            round: transaction_ref.round,
            author: transaction_ref.author,
            peer,
        });
    }

    // Step 2: Deserialize the actual transactions vector. A quorum acknowledged
    // this committed payload, so an honest authority parsed it; this fails only
    // with Byzantine stake beyond the fault model.
    let transactions: Vec<Transaction> = bcs::from_bytes(&inner_serialized_transactions)
        .map_err(ConsensusError::MalformedTransactions)?;

    // Step 3: Create a CommitmentVerifiedTransactions instance.
    Ok(CommitmentVerifiedTransactions::new(
        transactions,
        transaction_ref,
        None,
        inner_serialized_transactions,
    ))
}

/// How much of a requested commit range a fetch response actually delivered.
/// Implemented by both syncers' payload types so [`fetch_loop`] can scale the
/// latency it feeds to [`crate::peer_responsiveness::PeerResponsiveness`].
pub(crate) trait FetchedCommits {
    fn delivered_commits(&self) -> usize;
}

/// Factor by which a peer's measured latency is inflated when it delivered less
/// than it was asked for. A peer that answers a large request with a short
/// prefix is as costly as a slow one, because the remainder has to be fetched
/// again, so it must not rank as fast. Never below 1.0: fast sync may
/// legitimately return more commits than requested.
pub(crate) fn shortfall_factor(requested: usize, delivered: usize) -> f64 {
    (requested as f64 / delivered.max(1) as f64).max(1.0)
}

/// Base timeout of one commit-sync request; every failed round adds one more
/// of these, up to `MAX_FETCH_TIMEOUT_MULTIPLIER` times.
#[cfg(not(test))]
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_millis(500);
/// Cap on the escalation: at the extreme a request waits 120 s.
pub(crate) const MAX_FETCH_TIMEOUT_MULTIPLIER: u32 = 12;
/// A whole fetch attempt may take this many request timeouts: the regular
/// syncer pipelines several requests per attempt, the fast syncer sends one.
pub(crate) const REGULAR_FETCH_ATTEMPT_MULTIPLIER: u32 = 4;
pub(crate) const FAST_FETCH_ATTEMPT_MULTIPLIER: u32 = 2;
/// The longest any commit syncer waits for one fetch attempt, 480 s in the
/// node.
pub(crate) fn max_fetch_attempt_timeout() -> Duration {
    FETCH_TIMEOUT
        * MAX_FETCH_TIMEOUT_MULTIPLIER
        * REGULAR_FETCH_ATTEMPT_MULTIPLIER.max(FAST_FETCH_ATTEMPT_MULTIPLIER)
}

/// Generic fetch loop that retries fetching data from available authorities
/// until a request succeeds. This is shared between RegularCommitSyncer and
/// FastCommitSyncer.
///
/// # Type Parameters
/// - `C`: Network client type
/// - `T`: Fetched data type (`RegularSyncOutput` for regular, `FastSyncOutput` for fast)
/// - `F`: Fetch function type
/// - `Fut`: Future returned by fetch function
///
/// # Parameters
/// - `inner`: Shared context and dependencies
/// - `commit_range`: The range of commits to fetch
/// - `fetch_timeout_multiplier`: Multiplier for timeout calculation (4 for regular, 2 for fast)
/// - `fetch_once_fn`: Implementation-specific fetch function
///
/// # Returns
/// Tuple of (end_commit_index, fetched_data)
#[cfg_attr(test, tracing::instrument(skip_all, fields(authority = %inner.context.own_index)))]
pub(crate) async fn fetch_loop<C, T, F, Fut>(
    inner: Arc<Inner<C>>,
    commit_range: CommitRange,
    fetch_timeout_multiplier: u32,
    fetch_once_fn: F,
) -> (CommitIndex, T)
where
    C: NetworkClient,
    T: Send + FetchedCommits,
    F: Fn(Arc<Inner<C>>, AuthorityIndex, CommitRange, Duration) -> Fut,
    Fut: std::future::Future<Output = ConsensusResult<T>> + Send,
{
    // timeout * max number of targets should be reasonably small, so the
    // system can adjust to slow network or large data sizes quickly.
    const MAX_NUM_TARGETS: usize = 24;
    let mut timeout_multiplier = 0;

    // A failed attempt is reported at this fixed scale rather than at the
    // escalating `fetch_timeout` below. The tracker keeps the worst latency it
    // has seen for a peer and only decays it on success, so feeding the
    // escalated value would leave a peer looking slow for many rounds after it
    // recovered.
    let failure_penalty = FETCH_TIMEOUT * fetch_timeout_multiplier;
    let data_source = inner.sync_type.data_source();
    let mut rng = StdRng::from_rng(&mut rng());

    let _timer = inner
        .context
        .metrics
        .node_metrics
        .commit_sync_fetch_loop_latency
        .start_timer();
    info!(
        "[{}] Starting to fetch commits in {commit_range:?} ...",
        inner.sync_type.as_str()
    );
    loop {
        // Attempt to fetch commits and blocks through min(committee size,
        // MAX_NUM_TARGETS) peers.
        let mut target_authorities = inner
            .context
            .committee
            .authorities()
            .filter_map(|(i, _)| {
                if i != inner.context.own_index {
                    Some(i)
                } else {
                    None
                }
            })
            .collect_vec();
        // Ranking runs before the truncation, so the peers actually tried are
        // the best-ranked ones rather than a random subset of a committee
        // larger than MAX_NUM_TARGETS. This changes which peers are reached in
        // a round: a peer whose last attempt failed is ordered last and can
        // fall outside the cut. That is safe here because a single peer serving
        // the range is enough, one success clears the failed state, and the
        // exploration fraction keeps drawing every peer - though on a committee
        // much larger than MAX_NUM_TARGETS a given peer comes back slowly.
        if inner.context.parameters.enable_peer_responsiveness_ranking {
            inner.context.peer_responsiveness.prioritize(
                data_source,
                &mut target_authorities,
                &mut rng,
            );
        } else {
            #[cfg(not(test))]
            target_authorities.shuffle(&mut rng);
        }
        // A peer that has voted for the end of the range has solidified every
        // commit in it, so it is the one worth asking. A peer that has not may
        // still serve the range: votes are only seen from blocks we received,
        // and serving additionally needs the certifying headers in the peer's
        // storage. So it is ordered behind, keeping the order chosen above
        // within each group. Since the truncation below runs after this, a
        // committee with more voters than MAX_NUM_TARGETS fills every round
        // with voters, and a peer whose headers do not reach us is not asked
        // until they do. Accepted: rounds retry forever over the up-to-24 peers
        // that provably solidified the range, and any header from a
        // behind-listed peer carrying a recent commit vote promotes it
        // immediately.
        inner.order_voters_first(
            &mut target_authorities,
            commit_range.end(),
            &BTreeSet::new(),
        );
        target_authorities.truncate(MAX_NUM_TARGETS);
        // Increase timeout multiplier for each loop until MAX_TIMEOUT_MULTIPLIER.
        timeout_multiplier = (timeout_multiplier + 1).min(MAX_FETCH_TIMEOUT_MULTIPLIER);
        let request_timeout = FETCH_TIMEOUT * timeout_multiplier;

        let fetch_timeout = request_timeout * fetch_timeout_multiplier;
        // Try fetching from the selected target authority.
        for authority in target_authorities {
            // Spans fetch and verification, so the cost of checking what a peer
            // sent counts against it rather than only its time on the wire.
            let started = Instant::now();
            match tokio::time::timeout(
                fetch_timeout,
                fetch_once_fn(
                    inner.clone(),
                    authority,
                    commit_range.clone(),
                    request_timeout,
                ),
            )
            .await
            {
                Ok(Ok(data)) => {
                    // A failure is the ceiling of the scale: however short the
                    // delivery, a peer that returned something never records
                    // worse than one that failed.
                    inner.context.peer_responsiveness.record_success(
                        data_source,
                        authority,
                        started
                            .elapsed()
                            .mul_f64(shortfall_factor(
                                commit_range.size(),
                                data.delivered_commits(),
                            ))
                            .min(failure_penalty),
                    );
                    info!(
                        "[{}] Finished fetching commits in {commit_range:?}",
                        inner.sync_type.as_str()
                    );
                    return (commit_range.end(), data);
                }
                Ok(Err(e)) => {
                    inner
                        .context
                        .peer_responsiveness
                        .record_failure_with_timeout(data_source, authority, failure_penalty);
                    let hostname = inner
                        .context
                        .committee
                        .authority(authority)
                        .hostname
                        .clone();
                    warn!(
                        "[{}] Failed to fetch {commit_range:?} from {hostname}: {}",
                        inner.sync_type.as_str(),
                        e
                    );
                    let error: &'static str = e.into();
                    inner
                        .context
                        .metrics
                        .node_metrics
                        .commit_sync_fetch_once_errors
                        .with_label_values(&[hostname.as_str(), error, inner.sync_type.as_str()])
                        .inc();
                }
                Err(_) => {
                    inner
                        .context
                        .peer_responsiveness
                        .record_failure_with_timeout(data_source, authority, failure_penalty);
                    let hostname = inner
                        .context
                        .committee
                        .authority(authority)
                        .hostname
                        .clone();
                    warn!(
                        "[{}] Timed out fetching {commit_range:?} from {authority}",
                        inner.sync_type.as_str()
                    );
                    inner
                        .context
                        .metrics
                        .node_metrics
                        .commit_sync_fetch_once_errors
                        .with_label_values(&[
                            hostname.as_str(),
                            "FetchTimeout",
                            inner.sync_type.as_str(),
                        ])
                        .inc();
                }
            }
        }
        // Avoid busy looping, by waiting for a while before retrying.
        sleep(FETCH_TIMEOUT).await;
    }
}

/// Generic function to start pending fetches while respecting parallelism
/// limits. This is shared between RegularCommitSyncer and FastCommitSyncer.
///
/// # Parameters
/// - `inner`: Shared context and dependencies
/// - `pending_fetches`: Set of commit ranges pending fetch
/// - `fetched_ranges_count`: Number of fetched ranges waiting to be processed
/// - `inflight_fetches_count`: Number of currently in-flight fetch tasks
/// - `synced_commit_index`: Latest synced commit index
/// - `spawn_fn`: Closure to spawn a new fetch task
///
/// # Returns
/// Updated counts after spawning new fetches
pub(crate) fn try_start_fetches<C, F>(
    inner: &Arc<Inner<C>>,
    pending_fetches: &mut BTreeSet<CommitRange>,
    fetched_ranges_count: usize,
    inflight_fetches_count: usize,
    synced_commit_index: CommitIndex,
    mut spawn_fn: F,
) -> (usize, usize)
where
    C: NetworkClient,
    F: FnMut(CommitRange),
{
    // Cap parallel fetches based on configured limit and committee size, to avoid
    // overloading the network. Also when there are too many fetched block headers
    // that cannot be sent to Core before an earlier fetch has not finished,
    // reduce parallelism so the earlier fetch can retry on a better host and
    // succeed.
    let target_parallel_fetches = inner
        .context
        .parameters
        .commit_sync_parallel_fetches
        .min(inner.context.committee.size() * 2 / 3)
        .min(
            inner
                .context
                .parameters
                .commit_sync_batches_ahead
                .saturating_sub(fetched_ranges_count),
        )
        .max(1);

    let mut new_inflight_count = inflight_fetches_count;

    // Start new fetches if there are pending batches and available slots.
    loop {
        if new_inflight_count >= target_parallel_fetches {
            break;
        }
        if !pending_fetches.is_empty() {
            info!(
                "[{}] Pending fetches: {:?}, target parallel fetches: {}, inflight fetch number: {}",
                inner.sync_type.as_str(),
                pending_fetches,
                target_parallel_fetches,
                new_inflight_count
            );
        }
        let Some(commit_range) = pending_fetches.pop_first() else {
            break;
        };
        spawn_fn(commit_range);
        new_inflight_count += 1;
    }

    let metrics = &inner.context.metrics.node_metrics;
    let sync_label = inner.sync_type.as_str();
    metrics
        .commit_sync_inflight_fetches
        .with_label_values(&[sync_label])
        .set(new_inflight_count as i64);
    metrics
        .commit_sync_pending_fetches
        .with_label_values(&[sync_label])
        .set(pending_fetches.len() as i64);
    metrics
        .commit_sync_highest_synced_index
        .with_label_values(&[sync_label])
        .set(synced_commit_index as i64);

    (new_inflight_count, pending_fetches.len())
}

// =============================================================================
// Shared helper functions for scheduling and error handling
// =============================================================================

/// Result of scheduling commit range fetches.
pub(crate) struct ScheduleResult {
    /// The new highest scheduled commit index (if any ranges were scheduled).
    pub new_highest_scheduled: Option<CommitIndex>,
    /// The commit ranges that were scheduled for fetching.
    pub ranges_scheduled: Vec<CommitRange>,
}

/// Creates commit range batches for fetching, respecting backpressure.
///
/// This function is shared between RegularCommitSyncer and FastCommitSyncer.
/// It calculates which commit ranges should be fetched next based on:
/// - The current gap between local and quorum commit indices
/// - Backpressure from unhandled commits
///
/// # Parameters
/// - `inner`: Shared context and dependencies
/// - `fetch_after_index`: Start fetching from commits after this index
/// - `quorum_commit_index`: The commit index that quorum has reached
/// - `highest_handled_index`: The highest commit index that has been processed
/// - `unhandled_commits_threshold`: Threshold for applying backpressure
///
/// # Returns
/// A `ScheduleResult` with the new highest scheduled index and ranges to fetch.
pub(crate) fn schedule_commit_ranges<C: NetworkClient>(
    inner: &Inner<C>,
    fetch_after_index: CommitIndex,
    quorum_commit_index: CommitIndex,
    highest_handled_index: CommitIndex,
    unhandled_commits_threshold: CommitIndex,
) -> ScheduleResult {
    let step = inner.sync_type.commit_sync_batch_size(&inner.context);
    let mut result = ScheduleResult {
        new_highest_scheduled: None,
        ranges_scheduled: Vec::new(),
    };

    for prev_end in (fetch_after_index..=quorum_commit_index).step_by(step as usize) {
        let range_start = prev_end + 1;
        let range_end = prev_end + step;

        // Don't schedule incomplete batches
        if quorum_commit_index < range_end {
            break;
        }

        // Apply backpressure if handler is lagging
        if highest_handled_index + unhandled_commits_threshold < range_end {
            warn!(
                "[{}] Skip scheduling new commit fetches: handler lagging. \
                 highest_handled={}, threshold={}",
                inner.sync_type.as_str(),
                highest_handled_index,
                unhandled_commits_threshold
            );
            break;
        }

        result
            .ranges_scheduled
            .push((range_start..=range_end).into());
        result.new_highest_scheduled = Some(range_end);
    }

    result
}

/// Handles JoinError from fetch tasks.
///
/// # Returns
/// `true` if the syncer should shutdown, `false` otherwise.
pub(crate) fn handle_fetch_join_error(
    error: &tokio::task::JoinError,
    sync_type: &CommitSyncType,
) -> bool {
    if error.is_panic() {
        // Re-panic in the main task
        return true;
    }
    warn!(
        "[{}] Fetch cancelled. Shutting down: {}",
        sync_type.as_str(),
        error
    );
    true // Signal to shutdown
}

/// Re-queues unfetched portion of a commit range for retry.
///
/// When a fetch returns partial results (fewer commits than requested),
/// this function queues the remaining range for another fetch attempt.
pub(crate) fn requeue_partial_range(
    pending_fetches: &mut BTreeSet<CommitRange>,
    commit_end: CommitIndex,
    target_end: CommitIndex,
) {
    if commit_end < target_end {
        pending_fetches.insert((commit_end + 1..=target_end).into());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::{StreamExt as _, stream};

    use super::*;
    use crate::{
        Round,
        block_header::{BlockHeaderDigest, TestBlockHeader},
        block_verifier::NoopBlockVerifier,
        commit::{CommitV1, CommitV2},
        network::{BlockBundleStream, FetchedCommitsAndTransactions, SerializedTransactionsV2},
        transaction_ref::TransactionRef,
    };

    /// Fake `NetworkClient` for commit syncer tests, serving preset responses.
    /// With no preset response, `fetch_commits_and_transactions` fails the
    /// fetch, `fetch_block_headers` answers from `stored_block_headers`,
    /// `fetch_transactions` answers from `stored_transactions`, while the other
    /// fetch endpoints panic as unimplemented.
    #[derive(Default)]
    pub(crate) struct FakeNetworkClient {
        pub(crate) commits_and_transactions: Option<(Vec<Bytes>, Vec<Bytes>, Vec<Bytes>)>,
        /// When set, the canned response is served as a stream cut by this
        /// error, the way the tonic client reports a mid-stream failure.
        pub(crate) stream_error_message: Option<String>,
        /// Entries per transaction chunk; all in one chunk when unset.
        pub(crate) transactions_per_chunk: Option<usize>,
        /// Transaction chunks the fetches have read, the cut included.
        pub(crate) chunks_read: Arc<AtomicUsize>,
        /// Waited out before answering, so a test can pin the latency the fetch
        /// loop records.
        pub(crate) response_delay: Duration,
        /// Every peer asked for commits, in the order it was asked.
        pub(crate) requested_peers: parking_lot::Mutex<Vec<AuthorityIndex>>,
        /// Preset `fetch_commits` response: commits and certifier headers.
        pub(crate) commits: Option<(Vec<Bytes>, Vec<Bytes>)>,
        /// Preset `fetch_block_headers` response.
        pub(crate) block_headers: Option<Vec<Bytes>>,
        /// Preset `fetch_transactions` response.
        pub(crate) transactions: Option<Vec<Bytes>>,
        /// Every peer asked for block headers, in the order it was asked.
        pub(crate) requested_header_peers: parking_lot::Mutex<Vec<AuthorityIndex>>,
        /// Headers `fetch_block_headers` serves by requested ref when no preset
        /// response is set; a ref without an entry is left out of the answer.
        pub(crate) stored_block_headers: BTreeMap<BlockRef, Bytes>,
        /// Peers whose `fetch_block_headers` fails as a connection error.
        pub(crate) unreachable_header_peers: Vec<AuthorityIndex>,
        /// Payloads `fetch_transactions` serves by requested ref when no preset
        /// response is set; a ref without an entry is left out of the answer.
        pub(crate) stored_transactions: BTreeMap<TransactionRef, Bytes>,
        /// Every transaction ref asked for, in the order it was asked.
        pub(crate) requested_transaction_refs: parking_lot::Mutex<Vec<TransactionRef>>,
        /// Refs a peer leaves out of its `fetch_block_headers` answer when no
        /// preset response is set, as a peer that does not store them.
        pub(crate) missing_headers_by_peer: BTreeMap<AuthorityIndex, BTreeSet<BlockRef>>,
        /// The refs of every `fetch_block_headers` request, in the order they
        /// were asked.
        pub(crate) requested_header_refs: parking_lot::Mutex<Vec<Vec<BlockRef>>>,
    }

    #[async_trait::async_trait]
    impl NetworkClient for FakeNetworkClient {
        async fn subscribe_block_bundles(
            &self,
            _peer: AuthorityIndex,
            _last_received: Round,
            _timeout: Duration,
        ) -> ConsensusResult<BlockBundleStream> {
            unimplemented!("Unimplemented")
        }

        async fn fetch_transactions(
            &self,
            _peer: AuthorityIndex,
            transaction_refs: Vec<TransactionRef>,
            _timeout: Duration,
        ) -> ConsensusResult<Vec<Bytes>> {
            self.requested_transaction_refs
                .lock()
                .extend(transaction_refs.iter().copied());
            match &self.transactions {
                Some(response) => Ok(response.clone()),
                None => Ok(transaction_refs
                    .iter()
                    .filter_map(|transaction_ref| {
                        self.stored_transactions.get(transaction_ref).cloned()
                    })
                    .collect()),
            }
        }

        async fn fetch_block_headers(
            &self,
            peer: AuthorityIndex,
            block_refs: Vec<BlockRef>,
            _highest_accepted_rounds: Vec<Round>,
            _timeout: Duration,
        ) -> ConsensusResult<Vec<Bytes>> {
            self.requested_header_peers.lock().push(peer);
            self.requested_header_refs.lock().push(block_refs.clone());
            if self.unreachable_header_peers.contains(&peer) {
                return Err(ConsensusError::NetworkClientConnection(format!(
                    "{peer} is unreachable"
                )));
            }
            let missing = self.missing_headers_by_peer.get(&peer);
            match &self.block_headers {
                Some(response) => Ok(response.clone()),
                None => Ok(block_refs
                    .iter()
                    .filter(|block_ref| !missing.is_some_and(|missing| missing.contains(block_ref)))
                    .filter_map(|block_ref| self.stored_block_headers.get(block_ref).cloned())
                    .collect()),
            }
        }

        async fn fetch_commits(
            &self,
            peer: AuthorityIndex,
            _commit_range: CommitRange,
            _timeout: Duration,
        ) -> ConsensusResult<(Vec<Bytes>, Vec<Bytes>)> {
            self.requested_peers.lock().push(peer);
            match &self.commits {
                Some(response) => Ok(response.clone()),
                None => unimplemented!("Unimplemented"),
            }
        }

        async fn fetch_commits_and_transactions(
            &self,
            peer: AuthorityIndex,
            _commit_range: CommitRange,
            _timeout: Duration,
        ) -> ConsensusResult<FetchedCommitsAndTransactions> {
            self.requested_peers.lock().push(peer);
            sleep(self.response_delay).await;
            match &self.commits_and_transactions {
                Some((commits, headers, transactions)) => {
                    let per_chunk = self
                        .transactions_per_chunk
                        .unwrap_or(transactions.len())
                        .max(1);
                    let chunks: Vec<_> = transactions
                        .chunks(per_chunk)
                        .map(|chunk| Ok(chunk.to_vec()))
                        .collect();
                    let cut = self
                        .stream_error_message
                        .clone()
                        .map(|message| Err(ConsensusError::NetworkRequest(message)));
                    let chunks_read = self.chunks_read.clone();
                    Ok(FetchedCommitsAndTransactions {
                        commits: commits.clone(),
                        certifier_block_headers: headers.clone(),
                        transactions: stream::iter(chunks.into_iter().chain(cut))
                            .inspect(move |_| {
                                chunks_read.fetch_add(1, Ordering::Relaxed);
                            })
                            .boxed(),
                    })
                }
                None => Err(ConsensusError::NoCommitReceived { peer }),
            }
        }

        async fn fetch_latest_block_headers(
            &self,
            _peer: AuthorityIndex,
            _authorities: Vec<AuthorityIndex>,
            _timeout: Duration,
        ) -> ConsensusResult<Vec<Bytes>> {
            unimplemented!("Unimplemented")
        }
    }

    /// Asserts the peers' unprovable fault counts and that no provable
    /// fault was recorded.
    pub(crate) fn assert_unprovable_faults(inner: &Inner<FakeNetworkClient>, expected: Vec<u64>) {
        assert_eq!(
            inner.misbehavior_store.in_memory_faulty_blocks_unprovable(),
            expected
        );
        assert_eq!(
            inner.misbehavior_store.in_memory_faulty_blocks_provable(),
            vec![0; 4]
        );
    }

    /// The ref of one block payload and the response entry carrying it.
    pub(crate) fn payload_entry(
        context: &Arc<Context>,
        encoder: &mut Box<dyn ShardEncoder + Send + Sync>,
        round: u32,
        author: u8,
        transactions: &[Transaction],
    ) -> (TransactionRef, Bytes) {
        let serialized = Transaction::serialize(transactions).unwrap();
        let transaction_ref = TransactionRef {
            round,
            author: AuthorityIndex::new_for_test(author),
            transactions_commitment: TransactionsCommitment::compute_transactions_commitment(
                &serialized,
                context,
                encoder,
            )
            .unwrap(),
        };
        let entry = bcs::to_bytes(&SerializedTransactionsV2 {
            transaction_ref,
            serialized_transactions: serialized,
        })
        .unwrap()
        .into();
        (transaction_ref, entry)
    }

    /// Builds a single-commit byte stream from `commit` and runs it through
    /// `verify_commits`. The version check fires before the index check, so
    /// the default commit index of 0 is fine here. Also returns the unprovable
    /// faults charged to the serving peer.
    fn run_verify(commit: Commit) -> (ConsensusResult<()>, u64) {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let misbehavior_store = MisbehaviorStore::new(&context);
        let peer = AuthorityIndex::new_for_test(1);
        let serialized = commit.serialize().unwrap();
        let result = verify_commits(
            &context,
            &NoopBlockVerifier,
            &misbehavior_store,
            peer,
            CommitRange::new(1..=1),
            vec![serialized],
            vec![],
            10,
        )
        .map(|_| ());
        let counts = misbehavior_store.snapshot_totals();
        (
            result,
            counts[peer.value()].as_v2().faulty_blocks_unprovable,
        )
    }

    #[rstest::rstest]
    #[case::v1(Commit::V1(CommitV1::default()), "V1")]
    #[case::v2(Commit::V2(CommitV2::default()), "V2")]
    #[tokio::test]
    async fn verify_commits_rejects_wrong_version(
        #[case] commit: Commit,
        #[case] expected_variant: &'static str,
    ) {
        let (result, unprovable) = run_verify(commit);
        let Err(ConsensusError::WrongCommitVersion { actual }) = result else {
            panic!("expected WrongCommitVersion, got {result:?}");
        };
        assert_eq!(actual, expected_variant);
        assert_eq!(unprovable, 1);
    }

    #[tokio::test]
    async fn verify_commits_rejects_out_of_range_authority_index() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let misbehavior_store = MisbehaviorStore::new(&context);
        let peer = AuthorityIndex::new_for_test(1);
        let invalid_author = AuthorityIndex::new_for_test(4);
        let leader = BlockRef::new(1, invalid_author, BlockHeaderDigest::MIN);
        let commit = Commit::new(
            1,
            CommitDigest::MIN,
            0,
            leader,
            vec![leader],
            vec![],
            vec![],
            false,
        );
        let serialized = commit.serialize().unwrap();

        let result = verify_commits(
            &context,
            &NoopBlockVerifier,
            &misbehavior_store,
            peer,
            CommitRange::new(1..=1),
            vec![serialized],
            vec![],
            10,
        );
        assert!(matches!(
            result,
            Err(ConsensusError::InvalidAuthorityIndexRequested {
                index,
                max,
                peer: error_peer,
            }) if index == invalid_author && max == 4 && error_peer == peer
        ));
        let counts = misbehavior_store.snapshot_totals();
        assert_eq!(counts[peer.value()].as_v2().faulty_blocks_unprovable, 1);
    }

    /// Serializes a commit at `index` whose leader is in the committee.
    fn serialized_commit(index: CommitIndex) -> Bytes {
        let leader = BlockRef::new(1, AuthorityIndex::new_for_test(0), BlockHeaderDigest::MIN);
        Commit::new(
            index,
            CommitDigest::MIN,
            0,
            leader,
            vec![leader],
            vec![],
            vec![],
            false,
        )
        .serialize()
        .unwrap()
    }

    /// A rejected commit list charges the serving peer one unprovable fault,
    /// except an empty one, which an honest peer sends when it has no
    /// certified commit in the range.
    #[rstest::rstest]
    #[case::malformed_commit("MalformedCommit", 1)]
    #[case::unexpected_start_commit("UnexpectedStartCommit", 1)]
    #[case::unexpected_commit_sequence("UnexpectedCommitSequence", 1)]
    #[case::not_enough_commit_votes("NotEnoughCommitVotes", 1)]
    #[case::no_commit_received("NoCommitReceived", 0)]
    #[tokio::test]
    async fn verify_commits_charges_rejected_commit_lists(
        #[case] expected_error: &'static str,
        #[case] expected_unprovable: u64,
    ) {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let misbehavior_store = MisbehaviorStore::new(&context);
        let peer = AuthorityIndex::new_for_test(1);
        let serialized_commits = match expected_error {
            "MalformedCommit" => vec![Bytes::from_static(b"garbage")],
            "UnexpectedStartCommit" => vec![serialized_commit(2)],
            "UnexpectedCommitSequence" => vec![serialized_commit(1), serialized_commit(2)],
            "NotEnoughCommitVotes" => vec![serialized_commit(1)],
            _ => vec![],
        };

        let result = verify_commits(
            &context,
            &NoopBlockVerifier,
            &misbehavior_store,
            peer,
            CommitRange::new(1..=2),
            serialized_commits,
            vec![],
            10,
        );

        let error = result.expect_err("the commit list must be rejected");
        assert_eq!(error.name(), expected_error);
        let counts = misbehavior_store.snapshot_totals();
        assert_eq!(
            counts[peer.value()].as_v2().faulty_blocks_unprovable,
            expected_unprovable
        );
    }

    #[tokio::test]
    async fn verify_transactions_commitments_rejects_oversized_payload_before_encoding() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let peer = AuthorityIndex::new_for_test(1);
        let size_limit = serialized_transactions_size_limit(&context);
        let transaction_ref = TransactionRef {
            round: 1,
            author: AuthorityIndex::new_for_test(0),
            transactions_commitment: TransactionsCommitment::MIN,
        };
        let serialized_transactions =
            BTreeMap::from([(transaction_ref, Bytes::from(vec![0u8; size_limit + 1]))]);

        let result = verify_transactions_commitments(
            &context,
            &MisbehaviorStore::new(&context),
            peer,
            serialized_transactions,
        );
        assert!(matches!(
            result,
            Err(ConsensusError::SerializedTransactionsTooLarge { size, limit })
                if size == size_limit + 1 && limit == size_limit
        ));
    }

    #[tokio::test]
    async fn verify_transactions_commitments_rejects_out_of_range_author() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let peer = AuthorityIndex::new_for_test(1);
        let out_of_range_author = AuthorityIndex::new_for_test(context.committee.size() as u8);

        let inner_serialized_transactions =
            Bytes::from(bcs::to_bytes(&Vec::<Transaction>::new()).unwrap());
        let mut encoder = create_encoder(&context);
        let transactions_commitment = TransactionsCommitment::compute_transactions_commitment(
            &inner_serialized_transactions,
            &context,
            &mut encoder,
        )
        .unwrap();
        let transaction_ref = TransactionRef {
            round: 1,
            author: out_of_range_author,
            transactions_commitment,
        };
        let serialized_transactions =
            BTreeMap::from([(transaction_ref, inner_serialized_transactions)]);

        let result = verify_transactions_commitments(
            &context,
            &MisbehaviorStore::new(&context),
            peer,
            serialized_transactions,
        );
        assert!(matches!(
            result,
            Err(ConsensusError::InvalidAuthorityIndexRequested {
                index,
                max,
                peer: error_peer,
            }) if index == out_of_range_author && max == context.committee.size() && error_peer == peer
        ));
    }

    #[tokio::test]
    async fn verify_transactions_commitments_rejects_genesis_round() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let peer = AuthorityIndex::new_for_test(1);

        let inner_serialized_transactions =
            Bytes::from(bcs::to_bytes(&Vec::<Transaction>::new()).unwrap());
        let mut encoder = create_encoder(&context);
        let transactions_commitment = TransactionsCommitment::compute_transactions_commitment(
            &inner_serialized_transactions,
            &context,
            &mut encoder,
        )
        .unwrap();
        let transaction_ref = TransactionRef {
            round: GENESIS_ROUND,
            author: AuthorityIndex::new_for_test(0),
            transactions_commitment,
        };
        let serialized_transactions =
            BTreeMap::from([(transaction_ref, inner_serialized_transactions)]);

        let result = verify_transactions_commitments(
            &context,
            &MisbehaviorStore::new(&context),
            peer,
            serialized_transactions,
        );
        assert!(matches!(
            result,
            Err(ConsensusError::UnexpectedGenesisRequested { peer: error_peer })
                if error_peer == peer
        ));
    }

    #[tokio::test]
    async fn verify_transactions_commitments_charges_peer_for_unparsable_payload() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let misbehavior_store = MisbehaviorStore::new(&context);
        let peer = AuthorityIndex::new_for_test(1);
        let author = AuthorityIndex::new_for_test(0);
        // A length prefix with no transaction after it.
        let inner_serialized_transactions = Bytes::from(vec![1u8]);
        let transactions_commitment = TransactionsCommitment::compute_transactions_commitment(
            &inner_serialized_transactions,
            &context,
            &mut create_encoder(&context),
        )
        .unwrap();
        let transaction_ref = TransactionRef {
            round: 1,
            author,
            transactions_commitment,
        };

        let result = verify_transactions_commitments(
            &context,
            &misbehavior_store,
            peer,
            BTreeMap::from([(transaction_ref, inner_serialized_transactions)]),
        );
        assert!(matches!(
            result,
            Err(ConsensusError::MalformedTransactions(_))
        ));
        let counts = misbehavior_store.snapshot_totals();
        assert_eq!(counts[author.value()].as_v2().faulty_blocks_provable, 0);
        assert_eq!(counts[peer.value()].as_v2().faulty_blocks_unprovable, 1);
    }

    #[tokio::test]
    async fn verify_commits_rejects_excessive_vote_headers_before_parsing() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let peer = AuthorityIndex::new_for_test(1);
        let misbehavior_store = MisbehaviorStore::new(&context);
        let limit = context.committee.size() * MAX_COMMIT_VOTE_HEADERS_PER_AUTHORITY;
        let result = verify_commits(
            &context,
            &NoopBlockVerifier,
            &misbehavior_store,
            peer,
            CommitRange::new(1..=1),
            vec![],
            vec![Bytes::new(); limit + 1],
            10,
        );

        assert!(matches!(
            result,
            Err(ConsensusError::TooManyCommitVoteHeaders {
                peer: error_peer,
                count,
                limit: error_limit,
            }) if error_peer == peer && count == limit + 1 && error_limit == limit
        ));
        let counts = misbehavior_store.snapshot_totals();
        assert_eq!(counts[peer.value()].as_v2().faulty_blocks_unprovable, 1);
    }

    #[tokio::test]
    async fn verify_commits_charges_peer_for_too_many_commits() {
        let (context, _) = Context::new_for_test(4);
        let context = Arc::new(context);
        let peer = AuthorityIndex::new_for_test(1);
        let misbehavior_store = MisbehaviorStore::new(&context);
        let result = verify_commits(
            &context,
            &NoopBlockVerifier,
            &misbehavior_store,
            peer,
            CommitRange::new(1..=2),
            vec![Bytes::new(); 3],
            vec![],
            2,
        );

        assert!(matches!(
            result,
            Err(ConsensusError::TooManyCommitsFromPeer {
                peer: error_peer,
                count: 3,
                limit: 2,
            }) if error_peer == peer
        ));
        let counts = misbehavior_store.snapshot_totals();
        assert_eq!(counts[peer.value()].as_v2().faulty_blocks_unprovable, 1);
    }

    #[test]
    fn shortfall_factor_penalizes_short_responses() {
        assert_eq!(shortfall_factor(10, 10), 1.0);
        assert_eq!(shortfall_factor(10, 2), 5.0);
        // Fast sync may return more commits than requested.
        assert_eq!(shortfall_factor(10, 20), 1.0);
        // Never divides by zero, even though the fetch paths reject empty
        // responses before reaching this point.
        assert_eq!(shortfall_factor(10, 0), 10.0);
    }

    /// `n` distinct serialized test headers and their refs.
    fn test_headers(n: u8) -> (Vec<BlockRef>, Vec<Bytes>) {
        (0..n)
            .map(|i| {
                let header = VerifiedBlockHeader::new_for_test(TestBlockHeader::new(1, i).build());
                (header.reference(), header.serialized().clone())
            })
            .unzip()
    }

    #[test]
    fn verify_fetched_headers_accepts_exact_set_in_any_order() {
        let (refs, mut headers) = test_headers(3);
        headers.swap(0, 2);
        let verified =
            verify_fetched_headers(AuthorityIndex::new_for_test(1), &refs, headers).unwrap();
        assert_eq!(verified.len(), 3);
    }

    #[test]
    fn verify_fetched_headers_rejects_unrequested_header() {
        let (refs, headers) = test_headers(3);
        let response = vec![headers[0].clone(), headers[2].clone()];
        let result = verify_fetched_headers(AuthorityIndex::new_for_test(1), &refs[..2], response);
        assert!(matches!(
            result,
            Err(ConsensusError::UnexpectedBlockHeaderForCommit { .. })
        ));
    }

    #[test]
    fn verify_fetched_headers_rejects_duplicate_header() {
        let (refs, headers) = test_headers(2);
        let response = vec![headers[0].clone(), headers[0].clone()];
        let result = verify_fetched_headers(AuthorityIndex::new_for_test(1), &refs, response);
        assert!(matches!(
            result,
            Err(ConsensusError::UnexpectedBlockHeaderForCommit { .. })
        ));
    }

    #[test]
    fn verify_fetched_headers_rejects_malformed_header() {
        let (refs, headers) = test_headers(2);
        let response = vec![headers[0].clone(), Bytes::from_static(b"garbage")];
        let result = verify_fetched_headers(AuthorityIndex::new_for_test(1), &refs, response);
        assert!(matches!(result, Err(ConsensusError::MalformedHeader(_))));
    }

    #[test]
    fn verify_fetched_headers_rejects_extra_headers_before_parsing() {
        let (refs, mut headers) = test_headers(2);
        headers.push(Bytes::from_static(b"garbage"));
        let result = verify_fetched_headers(AuthorityIndex::new_for_test(1), &refs, headers);
        assert!(matches!(
            result,
            Err(ConsensusError::TooManyFetchedHeadersReturned {
                requested: 2,
                received: 3,
                ..
            })
        ));
    }

    #[test]
    fn verify_fetched_headers_accepts_missing_headers() {
        let (refs, mut headers) = test_headers(2);
        headers.truncate(1);
        let verified =
            verify_fetched_headers(AuthorityIndex::new_for_test(1), &refs, headers).unwrap();
        assert_eq!(
            verified
                .iter()
                .map(|header| header.reference())
                .collect::<Vec<_>>(),
            vec![refs[0]]
        );
    }
}
