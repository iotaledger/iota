// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use bytes::Bytes;
use futures::{StreamExt as _, stream::FuturesOrdered};
use iota_metrics::spawn_logged_monitored_task;
use itertools::Itertools as _;
use parking_lot::RwLock;
use starfish_config::AuthorityIndex;
use tokio::{
    sync::oneshot,
    task::JoinSet,
    time::{MissedTickBehavior, sleep},
};
use tracing::{debug, info, warn};

use crate::{
    CommitConsumerMonitor, CommitIndex, VerifiedBlockHeader,
    block_header::CommitmentVerifiedTransactions,
    block_verifier::BlockVerifier,
    commit::{CommitAPI as _, CommitRange, TrustedCommit},
    commit_syncer::{
        CommitSyncType, CommitSyncerHandle, FetchedCommits, Inner,
        REGULAR_FETCH_ATTEMPT_MULTIPLIER,
        fast::{FastSyncPauseSource, paused_by_fast_sync},
        fetch_loop as shared_fetch_loop, handle_fetch_join_error, requeue_partial_range,
        schedule_commit_ranges, try_start_fetches as shared_try_start_fetches,
        verify_fetched_headers, verify_transactions_commitments,
    },
    commit_vote_monitor::CommitVoteMonitor,
    context::Context,
    core_thread::CoreThreadDispatcher,
    dag_state::DagState,
    error::{ConsensusError, ConsensusResult},
    header_synchronizer::HeaderSynchronizerHandle,
    misbehavior_store::MisbehaviorStore,
    network::{NetworkClient, SerializedTransactionsV2},
    task::spawn_blocking,
    transaction_ref::TransactionRef,
};

pub(crate) struct RegularCommitSyncer<C: NetworkClient> {
    // States shared by scheduler and fetch tasks.

    // Shared components' wrapper.
    inner: Arc<Inner<C>>,

    // States only used by the scheduler.

    // Inflight requests to fetch commits from different authorities.
    inflight_fetches: JoinSet<(u32, RegularSyncOutput)>,
    // Additional ranges of commits to fetch.
    pending_fetches: BTreeSet<CommitRange>,
    // Fetched commits and blocks by commit range.
    fetched_ranges: BTreeMap<CommitRange, RegularSyncOutput>,
    // Highest commit index among inflight and pending fetches.
    // Used to determine the start of new ranges to be fetched.
    highest_scheduled_index: Option<CommitIndex>,
    // Highest index among fetched commits, after commits and blocks are verified.
    // Used for metrics.
    highest_fetched_commit_index: CommitIndex,
    // The commit index that is the max of highest local commit index and commit index inflight to
    // Core. Used to determine if fetched blocks can be sent to Core without gaps.
    synced_commit_index: CommitIndex,
}

impl<C: NetworkClient> RegularCommitSyncer<C> {
    pub(crate) fn new(
        context: Arc<Context>,
        core_thread_dispatcher: Arc<dyn CoreThreadDispatcher>,
        commit_vote_monitor: Arc<CommitVoteMonitor>,
        commit_consumer_monitor: Arc<CommitConsumerMonitor>,
        network_client: Arc<C>,
        block_verifier: Arc<dyn BlockVerifier>,
        dag_state: Arc<RwLock<DagState>>,
        header_synchronizer: Arc<HeaderSynchronizerHandle>,
        misbehavior_store: Arc<MisbehaviorStore>,
        fast_sync_active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let inner = Arc::new(Inner {
            context,
            core_thread_dispatcher,
            commit_vote_monitor,
            commit_consumer_monitor,
            network_client,
            block_verifier,
            dag_state,
            header_synchronizer,
            misbehavior_store,
            sync_type: CommitSyncType::Regular,
            fast_sync_active,
        });
        let synced_commit_index = inner.dag_state.read().last_commit_index();
        RegularCommitSyncer {
            inner,
            inflight_fetches: JoinSet::new(),
            pending_fetches: BTreeSet::new(),
            fetched_ranges: BTreeMap::new(),
            highest_scheduled_index: None,
            highest_fetched_commit_index: 0,
            synced_commit_index,
        }
    }

    pub(crate) fn start(self) -> CommitSyncerHandle {
        let (tx_shutdown, rx_shutdown) = oneshot::channel();
        let schedule_task = spawn_logged_monitored_task!(self.schedule_loop(rx_shutdown,));
        CommitSyncerHandle {
            schedule_task,
            tx_shutdown,
        }
    }
    #[cfg_attr(test,tracing::instrument(skip_all, name ="",fields(authority = %self.inner.context.own_index)))]
    async fn schedule_loop(mut self, mut rx_shutdown: oneshot::Receiver<()>) {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                // Periodically, schedule new fetches if the node is falling behind.
                _ = interval.tick() => {
                    self.try_schedule_once();
                }
                // Handles results from fetch tasks.
                Some(result) = self.inflight_fetches.join_next(), if !self.inflight_fetches.is_empty() => {
                    if let Err(ref e) = result {
                        if e.is_panic() {
                            std::panic::resume_unwind(result.unwrap_err().into_panic());
                        }
                        if handle_fetch_join_error(e, &self.inner.sync_type) {
                            // If any fetch is cancelled or panicked, try to shutdown and exit the loop.
                            self.inflight_fetches.shutdown().await;
                            return;
                        }
                    }
                    let (target_end, output) = result.unwrap();
                    self.handle_fetch_result(target_end, output).await;
                }
                _ = &mut rx_shutdown => {
                    // Shutdown requested.
                    info!("[{}] CommitSyncer shutting down ...", self.inner.sync_type.as_str());
                    self.inflight_fetches.shutdown().await;
                    return;
                }
            }

            self.try_start_fetches();
        }
    }

    fn try_schedule_once(&mut self) {
        let quorum_commit_index = self.inner.commit_vote_monitor.quorum_commit_index();
        let dag_state_commit_index = self.inner.dag_state.read().last_commit_index();

        // Skip scheduling depending on sync type and gap threshold.
        let gap = quorum_commit_index.saturating_sub(dag_state_commit_index);
        if !self.inner.sync_type.should_schedule(
            gap,
            self.inner.context.parameters.commit_sync_gap_threshold,
            self.inner.context.parameters.enable_fast_commit_syncer,
        ) {
            return;
        }

        // Pause regular scheduling while the fast commit syncer has any work
        // in flight. Prevents both syncers from racing on overlapping commit
        // ranges and forcing duplicate ancestor fetches through the
        // HeaderSynchronizer. When fast sync is disabled at this deployment,
        // `fast_sync_active` is `None` and this gate short-circuits.
        if paused_by_fast_sync(
            self.inner.fast_sync_active.as_ref(),
            &self.inner.context.metrics.node_metrics,
            FastSyncPauseSource::RegularSchedule,
        ) {
            return;
        }

        let metrics = &self.inner.context.metrics.node_metrics;
        metrics
            .commit_sync_quorum_index
            .set(quorum_commit_index as i64);
        metrics
            .commit_sync_local_index
            .set(dag_state_commit_index as i64);
        let highest_handled_index = self.inner.commit_consumer_monitor.highest_handled_commit();
        let highest_scheduled_index = self.highest_scheduled_index.unwrap_or(0);
        // Update synced_commit_index periodically to make sure it is not smaller than
        // local commit index.
        self.synced_commit_index = self.synced_commit_index.max(dag_state_commit_index);
        let unhandled_commits_threshold =
            self.inner.context.parameters.unhandled_commits_threshold();

        // TODO: cleanup inflight fetches that are no longer needed.
        let fetch_after_index = self
            .synced_commit_index
            .max(self.highest_scheduled_index.unwrap_or(0));

        info!(
            "[{}] Checking to schedule fetches: synced_commit_index={}, highest_handled_index={}, highest_scheduled_index={}, quorum_commit_index={}, unhandled_commits_threshold={}, fetch_after_index={}",
            self.inner.sync_type.as_str(),
            self.synced_commit_index,
            highest_handled_index,
            highest_scheduled_index,
            quorum_commit_index,
            unhandled_commits_threshold,
            fetch_after_index,
        );

        // Schedule commit ranges for fetching using shared helper
        let schedule_result = schedule_commit_ranges(
            &self.inner,
            fetch_after_index,
            quorum_commit_index,
            highest_handled_index,
            unhandled_commits_threshold,
        );

        // Add scheduled ranges to pending fetches
        for range in schedule_result.ranges_scheduled {
            info!(
                "[{}] Scheduling fetch for commit range {}..={}",
                self.inner.sync_type.as_str(),
                range.start(),
                range.end()
            );
            self.pending_fetches.insert(range);
        }

        // Update highest scheduled index
        if let Some(new_highest) = schedule_result.new_highest_scheduled {
            self.highest_scheduled_index = Some(new_highest);
        }
    }

    async fn handle_fetch_result(&mut self, target_end: CommitIndex, output: RegularSyncOutput) {
        assert!(!output.commits.is_empty());

        let total_headers_size_bytes: usize = output
            .block_headers
            .iter()
            .map(|b| b.serialized().len())
            .sum();
        let total_transactions_size_bytes: usize = output
            .transactions
            .iter()
            .map(|t| t.serialized().len())
            .sum();

        let metrics = &self.inner.context.metrics.node_metrics;
        let sync_label = self.inner.sync_type.as_str();
        metrics
            .commit_sync_fetched_commits
            .with_label_values(&[sync_label])
            .inc_by(output.commits.len() as u64);
        metrics
            .commit_sync_fetched_block_headers
            .inc_by(output.block_headers.len() as u64);
        metrics
            .commit_sync_total_fetched_block_headers_size
            .inc_by(total_headers_size_bytes as u64);
        metrics
            .commit_sync_total_fetched_transactions_size
            .with_label_values(&[sync_label])
            .inc_by(total_transactions_size_bytes as u64);

        let (commit_start, commit_end) = (
            output.commits.first().unwrap().index(),
            output.commits.last().unwrap().index(),
        );
        self.highest_fetched_commit_index = self.highest_fetched_commit_index.max(commit_end);
        metrics
            .commit_sync_highest_fetched_index
            .with_label_values(&[sync_label])
            .set(self.highest_fetched_commit_index as i64);

        // Allow returning partial results, and try fetching the rest separately.
        requeue_partial_range(&mut self.pending_fetches, commit_end, target_end);
        // Make sure synced_commit_index is up to date.
        self.synced_commit_index = self
            .synced_commit_index
            .max(self.inner.dag_state.read().last_commit_index());
        // Only add new blocks if at least some of them are not already synced.
        if self.synced_commit_index < commit_end {
            self.fetched_ranges
                .insert((commit_start..=commit_end).into(), output);
        }
        // Try to process as many fetched blocks as possible.
        while let Some(entry) = self.fetched_ranges.first_entry() {
            // Only pop fetched_ranges if there is no gap with blocks already synced.
            // Note: start, end and synced_commit_index are all inclusive.
            if entry.key().start() > self.synced_commit_index + 1 {
                // Found gap between earliest fetched block and latest synced block,
                // so not sending additional blocks to Core.
                metrics
                    .commit_sync_gap_on_processing
                    .with_label_values(&[sync_label])
                    .inc();
                break;
            }
            let (
                fetched_commit_range,
                RegularSyncOutput {
                    commits,
                    block_headers,
                    transactions,
                },
            ) = entry.remove_entry();
            // Avoid sending to Core a whole batch of already synced blocks.
            if fetched_commit_range.end() <= self.synced_commit_index {
                continue;
            }

            debug!(
                "[{}] Fetched certified block headers for commit range {:?}: {}",
                self.inner.sync_type.as_str(),
                fetched_commit_range,
                block_headers
                    .iter()
                    .map(|b| b.reference().to_string())
                    .join(","),
            );

            let expected_transactions: BTreeSet<TransactionRef> = commits
                .iter()
                .flat_map(|c| c.committed_transactions())
                .copied()
                .collect();
            let available_transactions: BTreeSet<TransactionRef> =
                transactions.iter().map(|t| t.transaction_ref()).collect();

            // Find missing transactions
            let missing_transactions: Vec<_> = expected_transactions
                .difference(&available_transactions)
                .collect();

            if !missing_transactions.is_empty() {
                warn!(
                    "[{}] Missing {} out of {} transactions after fetching commit range {:?}: {:?}",
                    sync_label,
                    missing_transactions.len(),
                    expected_transactions.len(),
                    fetched_commit_range,
                    missing_transactions,
                );
            }

            // If core thread cannot handle the incoming blocks, it is ok to block here.
            // Also it is possible to have missing ancestors because an equivocating
            // validator may produce blocks that are not included in commits but
            // are ancestors to other blocks. Synchronizer is needed to fill in
            // the missing ancestors in this case.
            match self
                .inner
                .core_thread_dispatcher
                .add_commit_sync_headers_and_transactions(block_headers, transactions)
                .await
            {
                Ok((missing_headers, missing_committed_txns)) => {
                    if !missing_headers.is_empty() {
                        warn!(
                            "[{}] Fetched block headers have missing ancestors: {:?} for commit range {:?}",
                            sync_label, missing_headers, fetched_commit_range
                        );
                    }
                    for block_ref in missing_headers {
                        let hostname = &self
                            .inner
                            .context
                            .committee
                            .authority(block_ref.author)
                            .hostname;
                        metrics
                            .commit_sync_fetch_missing_block_headers
                            .with_label_values(&[hostname])
                            .inc();
                    }
                    if !missing_committed_txns.is_empty() {
                        warn!(
                            "[{}] Missing committed transactions after adding commit range {:?} to DAG State : {}",
                            sync_label,
                            fetched_commit_range,
                            missing_committed_txns
                                .keys()
                                .map(|b| b.to_string())
                                .join(","),
                        );
                        for (tx_ref, _ack_authorities) in missing_committed_txns {
                            let hostname = &self
                                .inner
                                .context
                                .committee
                                .authority(tx_ref.author)
                                .hostname;
                            metrics
                                .commit_sync_fetch_missing_transactions
                                .with_label_values(&[hostname.as_str(), sync_label])
                                .inc();
                        }
                    }
                }
                Err(e) => {
                    info!(
                        "[{}] Failed to add blocks, shutting down: {}",
                        sync_label, e
                    );
                    return;
                }
            };

            // Once the headers and transactions are sent to Core, ratchet up synced_commit_index
            self.synced_commit_index = self.synced_commit_index.max(fetched_commit_range.end());
        }

        metrics
            .commit_sync_inflight_fetches
            .with_label_values(&[sync_label])
            .set(self.inflight_fetches.len() as i64);
        metrics
            .commit_sync_pending_fetches
            .with_label_values(&[sync_label])
            .set(self.pending_fetches.len() as i64);
        metrics
            .commit_sync_highest_synced_index
            .with_label_values(&[sync_label])
            .set(self.synced_commit_index as i64);
    }

    fn try_start_fetches(&mut self) {
        // Do not move entries from `pending_fetches` into `inflight_fetches`
        // while the fast commit syncer is doing work. Already-inflight fetches
        // are not touched — they complete naturally and their results are
        // deduped against `synced_commit_index` in `handle_fetch_result`.
        if paused_by_fast_sync(
            self.inner.fast_sync_active.as_ref(),
            &self.inner.context.metrics.node_metrics,
            FastSyncPauseSource::RegularStartFetches,
        ) {
            return;
        }

        let inner = self.inner.clone();
        shared_try_start_fetches(
            &self.inner,
            &mut self.pending_fetches,
            self.fetched_ranges.len(),
            self.inflight_fetches.len(),
            self.synced_commit_index,
            |commit_range| {
                self.inflight_fetches
                    .spawn(Self::fetch_loop(inner.clone(), commit_range));
            },
        );
    }

    // Retries fetching commits and block headers from available authorities, until
    // a request succeeds where at least a prefix of the commit range is
    // fetched. Returns the fetched commits and block headers referenced by the
    // commits.
    #[cfg_attr(test,tracing::instrument(skip_all, name ="",fields(authority = %inner.context.own_index)))]
    async fn fetch_loop(
        inner: Arc<Inner<C>>,
        commit_range: CommitRange,
    ) -> (CommitIndex, RegularSyncOutput) {
        // Regular syncer uses 4x timeout multiplier to account for:
        // - Fetching commits and commit certifying block headers
        // - Fetching block headers referenced by the commits
        // - Time spent on pipelining requests
        // - Headroom to allow fetch_once() to timeout gracefully
        shared_fetch_loop(
            inner,
            commit_range,
            REGULAR_FETCH_ATTEMPT_MULTIPLIER,
            Self::fetch_once,
        )
        .await
    }

    // Fetches commits and blocks from a single authority. At a high level, first
    // the commits are fetched and verified. After that, blocks referenced in
    // the certified commits are fetched and sent to Core for processing.
    // When a header answer leaves out headers, returns only the commits before
    // the first commit missing one, and fails if that is the first commit.
    async fn fetch_once(
        inner: Arc<Inner<C>>,
        target_authority: AuthorityIndex,
        commit_range: CommitRange,
        timeout: Duration,
    ) -> ConsensusResult<RegularSyncOutput> {
        // Maximum delay between consecutive pipelined requests, to avoid
        // overwhelming the peer while still maintaining reasonable throughput.
        const MAX_PIPELINE_DELAY: Duration = Duration::from_secs(1);

        let _timer = inner
            .context
            .metrics
            .node_metrics
            .commit_sync_fetch_once_latency
            .with_label_values(&[inner.sync_type.as_str()])
            .start_timer();

        // 1. Fetch commits in the commit range from the target authority.
        let (serialized_commits, serialized_voting_block_headers) = inner
            .network_client
            .fetch_commits(target_authority, commit_range.clone(), timeout)
            .await
            .inspect_err(|e| {
                inner
                    .misbehavior_store
                    .record_fault(e, None, [target_authority]);
            })?;

        // 2. Verify the response contains block headers that can certify the last returned commit,
        // and the returned commits are chained by digest, so earlier commits are
        // certified as well.
        let max_commits = inner.sync_type.max_commits_per_response(&commit_range);
        let (mut commits, _) = spawn_blocking({
            let inner = inner.clone();
            move || {
                inner.verify_commits(
                    target_authority,
                    commit_range,
                    serialized_commits,
                    serialized_voting_block_headers,
                    max_commits,
                )
            }
        })
        .await??;

        // 3. Fetch block headers referenced by the commits, from the same authority.
        let block_refs: Vec<_> = commits
            .iter()
            .flat_map(|c| c.block_headers())
            .cloned()
            .collect();

        // 3a. Collect the committed transaction refs of the commits.
        let committed_tx_refs: Vec<TransactionRef> = commits
            .iter()
            .flat_map(|c| c.committed_transactions())
            .copied()
            .collect();

        let num_chunks = block_refs
            .len()
            .div_ceil(inner.context.parameters.max_headers_per_commit_sync_fetch)
            as u32;
        let mut requests: FuturesOrdered<_> = block_refs
            .chunks(inner.context.parameters.max_headers_per_commit_sync_fetch)
            .enumerate()
            .map(|(i, request_block_refs)| {
                let inner = inner.clone();
                async move {
                    // 4. Send out pipelined fetch requests to avoid overloading the target
                    //    authority.
                    let individual_delay = (timeout / num_chunks).min(MAX_PIPELINE_DELAY);
                    sleep(individual_delay * i as u32).await;
                    // TODO: add some retries.
                    let serialized_block_headers = inner
                        .network_client
                        .fetch_block_headers(
                            target_authority,
                            request_block_refs.to_vec(),
                            vec![],
                            timeout,
                        )
                        .await
                        .inspect_err(|e| {
                            inner
                                .misbehavior_store
                                .record_fault(e, None, [target_authority]);
                        })?;
                    // 5. Verify the returned headers are among the requested ones.
                    verify_fetched_headers(
                        target_authority,
                        request_block_refs,
                        serialized_block_headers,
                    )
                    .map(|block_headers| (request_block_refs.len(), block_headers))
                    .inspect_err(|e| {
                        inner
                            .misbehavior_store
                            .record_fault(e, None, [target_authority]);
                    })
                }
            })
            .collect();

        // 8. Create transaction fetch requests (will be processed concurrently with headers)
        let mut transaction_requests: FuturesOrdered<_> = if !committed_tx_refs.is_empty() {
            let num_tx_chunks = committed_tx_refs.len().div_ceil(
                inner
                    .context
                    .parameters
                    .max_transactions_per_commit_sync_fetch,
            ) as u32;
            committed_tx_refs
                .chunks(
                    inner
                        .context
                        .parameters
                        .max_transactions_per_commit_sync_fetch,
                )
                .enumerate()
                .map(|(i, request_tx_refs)| {
                    let inner = inner.clone();
                    async move {
                        // 9. Send out pipelined fetch requests to avoid overloading the target
                        //    authority. Offset by half delay to interleave with header requests.
                        let individual_delay =
                            (timeout / num_tx_chunks.max(1)).min(MAX_PIPELINE_DELAY);
                        sleep(individual_delay * i as u32 + individual_delay / 2).await;
                        let serialized_transactions = inner
                            .network_client
                            .fetch_transactions(target_authority, request_tx_refs.to_vec(), timeout)
                            .await
                            .inspect_err(|e| {
                                inner
                                    .misbehavior_store
                                    .record_fault(e, None, [target_authority]);
                            })?;

                        // 10. Verify that the number of returned transactions is not greater than
                        //     the number of requested transactions. It's OK if not all requested
                        //     transactions are returned. We don't want to fail the whole fetch in
                        //     this case. TransactionSynchronizer will take care of fetching missing
                        //     transactions later.
                        if request_tx_refs.len() < serialized_transactions.len() {
                            let err = ConsensusError::TooManyFetchedTransactionsReturned(
                                target_authority,
                            );
                            inner
                                .misbehavior_store
                                .record_fault(&err, None, [target_authority]);
                            return Err(err);
                        }
                        let requested_tx_refs_set: BTreeSet<_> =
                            request_tx_refs.iter().cloned().collect();
                        // Deserialize to extract the TransactionRef and build a map
                        // directly
                        let mut result = BTreeMap::new();
                        for serialized_bytes in serialized_transactions {
                            // Truncation drops whole entries and never
                            // corrupts one, so a malformed or unrequested
                            // entry is the peer's fault.
                            let serialized_tx: SerializedTransactionsV2 =
                                bcs::from_bytes(&serialized_bytes)
                                    .map_err(ConsensusError::MalformedTransactions)
                                    .inspect_err(|e| {
                                        inner.misbehavior_store.record_fault(
                                            e,
                                            None,
                                            [target_authority],
                                        )
                                    })?;

                            // 11. Verify the returned transactions match the requested transaction
                            //     refs.
                            let committed_transaction_ref = serialized_tx.transaction_ref;
                            if !requested_tx_refs_set.contains(&committed_transaction_ref) {
                                let err = ConsensusError::UnexpectedTransactionForCommit {
                                    peer: target_authority,
                                    received: committed_transaction_ref,
                                };
                                inner.misbehavior_store.record_fault(
                                    &err,
                                    None,
                                    [target_authority],
                                );
                                return Err(err);
                            }

                            result.insert(
                                committed_transaction_ref,
                                serialized_tx.serialized_transactions,
                            );
                        }

                        Ok::<BTreeMap<TransactionRef, Bytes>, ConsensusError>(result)
                    }
                })
                .collect()
        } else {
            FuturesOrdered::new()
        };

        // 12. Process header and transaction requests concurrently. A short header answer keeps
        //     only the commits before the first missing header, and the fetch waits only for the
        //     requests that cover them.
        let max_transactions_per_fetch = inner
            .context
            .parameters
            .max_transactions_per_commit_sync_fetch;
        let mut fetched_block_headers = BTreeMap::new();
        let mut fetched_transactions = BTreeMap::new();
        let mut num_kept_commits = commits.len();
        let mut num_kept_tx_refs = committed_tx_refs.len();
        let mut transaction_chunks_received = 0;

        loop {
            tokio::select! {
                Some(result) = requests.next() => {
                    let (num_requested, block_headers) = result?;
                    let num_received = block_headers.len();
                    for block_header in block_headers {
                        fetched_block_headers.insert(block_header.reference(), block_header);
                    }
                    if num_received < num_requested {
                        // Refs are requested in commit order, so the later requests only
                        // ask for headers of commits that are not kept.
                        requests = FuturesOrdered::new();
                        num_kept_commits = commits
                            .iter()
                            .take_while(|commit| {
                                commit
                                    .block_headers()
                                    .iter()
                                    .all(|block_ref| fetched_block_headers.contains_key(block_ref))
                            })
                            .count();
                        if num_kept_commits == 0 {
                            return Err(ConsensusError::NotEnoughHeadersFetched {
                                peer: target_authority,
                                requested: num_requested,
                                received: num_received,
                            });
                        }
                        num_kept_tx_refs = commits[..num_kept_commits]
                            .iter()
                            .map(|commit| commit.committed_transactions().len())
                            .sum();
                        info!(
                            "[{}] Authority {} returned {} of {} requested headers, keeping {} of {} commits",
                            inner.sync_type.as_str(),
                            target_authority,
                            num_received,
                            num_requested,
                            num_kept_commits,
                            commits.len(),
                        );
                    }
                }
                Some(result) = transaction_requests.next(),
                    if transaction_chunks_received * max_transactions_per_fetch < num_kept_tx_refs =>
                {
                    fetched_transactions.extend(result?);
                    transaction_chunks_received += 1;
                }
                else => break,
            }
        }

        // 13. Drop the commits that are not kept, and the transactions fetched for them.
        commits.truncate(num_kept_commits);
        let kept_tx_refs = &committed_tx_refs[..num_kept_tx_refs];
        let fetched_transactions: BTreeMap<_, _> = kept_tx_refs
            .iter()
            .filter_map(|tx_ref| fetched_transactions.remove_entry(tx_ref))
            .collect();

        // 14. Verify the transactions against their commitments
        let mut transactions_map = if !fetched_transactions.is_empty() {
            spawn_blocking({
                let inner = inner.clone();
                move || {
                    verify_transactions_commitments(
                        &inner.context,
                        &inner.misbehavior_store,
                        target_authority,
                        fetched_transactions,
                    )
                }
            })
            .await??
        } else {
            BTreeMap::new()
        };

        // 15. Collect the block headers and transactions in commit order. Every header of a kept
        //     commit was fetched.
        let block_headers = commits
            .iter()
            .flat_map(|commit| commit.block_headers())
            .filter_map(|block_ref| fetched_block_headers.remove(block_ref))
            .collect();
        let transactions = kept_tx_refs
            .iter()
            .filter_map(|tx_ref| transactions_map.remove(tx_ref))
            .collect();

        Ok(RegularSyncOutput {
            commits,
            block_headers,
            transactions,
        })
    }
}

/// Commits fetched from one peer, with all their block headers and the
/// transactions the peer returned, both in commit order. Transactions can be
/// missing; the transactions synchronizer fetches them later.
#[derive(Clone, Debug)]
struct RegularSyncOutput {
    commits: Vec<TrustedCommit>,
    block_headers: Vec<VerifiedBlockHeader>,
    transactions: Vec<CommitmentVerifiedTransactions>,
}

impl FetchedCommits for RegularSyncOutput {
    fn delivered_commits(&self) -> usize {
        self.commits.len()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::AtomicBool};

    use parking_lot::RwLock;
    use starfish_config::{AuthorityIndex, Parameters};

    use crate::{
        CommitConsumerMonitor, CommitDigest, CommitRef,
        block_header::{TestBlockHeader, VerifiedBlockHeader},
        block_verifier::NoopBlockVerifier,
        commit_syncer::{regular::RegularCommitSyncer, tests::FakeNetworkClient},
        commit_vote_monitor::CommitVoteMonitor,
        context::Context,
        core_thread::tests::MockCoreThreadDispatcher,
        dag_state::DagState,
        header_synchronizer::HeaderSynchronizer,
        misbehavior_store::MisbehaviorStore,
        storage::{Store, mem_store::MemStore},
    };

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn commit_syncer_start_and_pause_scheduling() {
        // SETUP
        let (context, _) = Context::new_for_test(4);
        // Use smaller batches and fetch limits for testing.
        let context = Context {
            own_index: AuthorityIndex::new_for_test(3),
            parameters: Parameters {
                commit_sync_batch_size: 5,
                commit_sync_batches_ahead: 5,
                commit_sync_parallel_fetches: 5,
                max_headers_per_commit_sync_fetch: 5,
                ..context.parameters
            },
            ..context
        };
        let context = Arc::new(context);
        let block_verifier = Arc::new(NoopBlockVerifier {});
        let core_thread_dispatcher = Arc::new(MockCoreThreadDispatcher::default());
        let network_client = Arc::new(FakeNetworkClient::default());
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));
        let commit_vote_monitor = Arc::new(CommitVoteMonitor::new(context.clone()));
        let commit_consumer_monitor = Arc::new(CommitConsumerMonitor::new(0));

        let transactions_synchronizer =
            crate::transactions_synchronizer::TransactionsSynchronizer::start(
                network_client.clone(),
                context.clone(),
                core_thread_dispatcher.clone(),
                dag_state.clone(),
                block_verifier.clone(),
            );
        let header_synchronizer = HeaderSynchronizer::start(
            network_client.clone(),
            context.clone(),
            core_thread_dispatcher.clone(),
            commit_vote_monitor.clone(),
            transactions_synchronizer,
            block_verifier.clone(),
            dag_state.clone(),
            false,
            None,
            Arc::new(MisbehaviorStore::new(&context)),
        );

        let misbehavior_store = Arc::new(MisbehaviorStore::new(&context));
        let mut commit_syncer = RegularCommitSyncer::new(
            context,
            core_thread_dispatcher,
            commit_vote_monitor.clone(),
            commit_consumer_monitor.clone(),
            network_client,
            block_verifier,
            dag_state,
            header_synchronizer,
            misbehavior_store,
            None,
        );

        // Check initial state.
        assert!(commit_syncer.pending_fetches.is_empty());
        assert!(commit_syncer.fetched_ranges.is_empty());
        assert!(commit_syncer.highest_scheduled_index.is_none());
        assert_eq!(commit_syncer.highest_fetched_commit_index, 0);
        assert_eq!(commit_syncer.synced_commit_index, 0);

        // Observe round 15 blocks voting for commit 10 from authorities 0 to 2 in
        // CommitVoteMonitor
        for i in 0..3 {
            let test_block = TestBlockHeader::new(15, i)
                .set_commit_votes(vec![CommitRef::new(10, CommitDigest::MIN)])
                .build();
            let block = VerifiedBlockHeader::new_for_test(test_block);
            commit_vote_monitor.observe_block(&block);
        }

        // Fetches should be scheduled after seeing progress of other validators.
        commit_syncer.try_schedule_once();

        // Verify state.
        assert_eq!(commit_syncer.pending_fetches.len(), 2);
        assert!(commit_syncer.fetched_ranges.is_empty());
        assert_eq!(commit_syncer.highest_scheduled_index, Some(10));
        assert_eq!(commit_syncer.highest_fetched_commit_index, 0);
        assert_eq!(commit_syncer.synced_commit_index, 0);

        // Observe round 40 blocks voting for commit 35 from authorities 0 to 2 in
        // CommitVoteMonitor
        for i in 0..3 {
            let test_block = TestBlockHeader::new(40, i)
                .set_commit_votes(vec![CommitRef::new(35, CommitDigest::MIN)])
                .build();
            let block = VerifiedBlockHeader::new_for_test(test_block);
            commit_vote_monitor.observe_block(&block);
        }

        // Fetches should be scheduled until the unhandled commits threshold.
        commit_syncer.try_schedule_once();

        // Verify commit syncer is paused after scheduling 15 commits to index 25.
        assert_eq!(
            commit_syncer
                .inner
                .context
                .parameters
                .unhandled_commits_threshold(),
            25
        );
        assert_eq!(commit_syncer.highest_scheduled_index, Some(25));
        assert_eq!(commit_syncer.pending_fetches.len(), 5);

        // Indicate commit index 25 is consumed, and try to schedule again.
        commit_consumer_monitor.set_highest_handled_commit(25);
        commit_syncer.try_schedule_once();

        // Verify commit syncer schedules fetches up to index 35.
        assert_eq!(commit_syncer.highest_scheduled_index, Some(35));
        let pending_fetches = &commit_syncer.pending_fetches;
        assert_eq!(pending_fetches.len(), 7);

        // Verify contiguous ranges are scheduled.
        for (range, start) in pending_fetches.iter().zip((1..35).step_by(5)) {
            assert_eq!(range.start(), start);
            assert_eq!(range.end(), start + 4);
        }
    }

    /// Exercises both branches of the `fast_sync_active` gate on
    /// `try_schedule_once`: when the gate is `None` (fast sync disabled at
    /// this deployment) scheduling proceeds normally; when the gate is
    /// `Some(true)` (fast sync currently active) scheduling is skipped and
    /// the `syncer_paused_by_fast_sync{source="regular_schedule"}` counter
    /// is bumped.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn try_schedule_once_gated_by_fast_sync_active() {
        async fn run_scenario(fast_sync_active: Option<Arc<AtomicBool>>) -> (usize, u64) {
            let (context, _) = Context::new_for_test(4);
            let context = Context {
                own_index: AuthorityIndex::new_for_test(3),
                parameters: Parameters {
                    commit_sync_batch_size: 5,
                    commit_sync_batches_ahead: 5,
                    commit_sync_parallel_fetches: 5,
                    max_headers_per_commit_sync_fetch: 5,
                    ..context.parameters
                },
                ..context
            };
            let context = Arc::new(context);
            let block_verifier = Arc::new(NoopBlockVerifier {});
            let core_thread_dispatcher = Arc::new(MockCoreThreadDispatcher::default());
            let network_client = Arc::new(FakeNetworkClient::default());
            let store: Arc<dyn Store> = Arc::new(MemStore::new());
            let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));
            let commit_vote_monitor = Arc::new(CommitVoteMonitor::new(context.clone()));
            let commit_consumer_monitor = Arc::new(CommitConsumerMonitor::new(0));

            let transactions_synchronizer =
                crate::transactions_synchronizer::TransactionsSynchronizer::start(
                    network_client.clone(),
                    context.clone(),
                    core_thread_dispatcher.clone(),
                    dag_state.clone(),
                    block_verifier.clone(),
                );
            let header_synchronizer = HeaderSynchronizer::start(
                network_client.clone(),
                context.clone(),
                core_thread_dispatcher.clone(),
                commit_vote_monitor.clone(),
                transactions_synchronizer,
                block_verifier.clone(),
                dag_state.clone(),
                false,
                None,
                Arc::new(MisbehaviorStore::new(&context)),
            );

            let misbehavior_store = Arc::new(MisbehaviorStore::new(&context));
            let mut commit_syncer = RegularCommitSyncer::new(
                context.clone(),
                core_thread_dispatcher,
                commit_vote_monitor.clone(),
                commit_consumer_monitor,
                network_client,
                block_verifier,
                dag_state,
                header_synchronizer,
                misbehavior_store,
                fast_sync_active,
            );

            // Push quorum_commit_index to 10 so scheduling has a non-empty gap.
            for i in 0..3 {
                let test_block = TestBlockHeader::new(15, i)
                    .set_commit_votes(vec![CommitRef::new(10, CommitDigest::MIN)])
                    .build();
                let block = VerifiedBlockHeader::new_for_test(test_block);
                commit_vote_monitor.observe_block(&block);
            }

            commit_syncer.try_schedule_once();

            let paused = context
                .metrics
                .node_metrics
                .syncer_paused_by_fast_sync
                .with_label_values(&["regular_schedule"])
                .get();
            (commit_syncer.pending_fetches.len(), paused)
        }

        // Flag off (mainnet-style): scheduling proceeds, gate never fires.
        let (pending, paused) = run_scenario(None).await;
        assert!(
            pending > 0,
            "expected regular sync to schedule ranges when fast_sync_active is None"
        );
        assert_eq!(paused, 0);

        // Fast sync active: scheduling is skipped, metric bumped exactly once.
        let (pending, paused) = run_scenario(Some(Arc::new(AtomicBool::new(true)))).await;
        assert_eq!(
            pending, 0,
            "expected no ranges scheduled while fast sync is active"
        );
        assert_eq!(paused, 1);
    }

    mod fetch_once {
        use std::{
            collections::{BTreeMap, BTreeSet},
            sync::Arc,
            time::Duration,
        };

        use bytes::Bytes;
        use parking_lot::RwLock;
        use starfish_config::AuthorityIndex;

        use crate::{
            BlockRef, CommitConsumerMonitor, CommitIndex, Transaction,
            block_header::{TestBlockHeader, TransactionsCommitment, VerifiedBlockHeader},
            block_verifier::NoopBlockVerifier,
            commit::{CommitAPI as _, CommitDigest, CommitRange, TrustedCommit},
            commit_syncer::{
                Inner,
                regular::{RegularCommitSyncer, RegularSyncOutput},
                tests::FakeNetworkClient,
            },
            commit_vote_monitor::CommitVoteMonitor,
            context::Context,
            core_thread::tests::MockCoreThreadDispatcher,
            dag_state::DagState,
            encoder::create_encoder,
            error::{ConsensusError, ConsensusResult},
            header_synchronizer::HeaderSynchronizer,
            misbehavior_store::MisbehaviorStore,
            network::SerializedTransactionsV2,
            storage::{Store, mem_store::MemStore},
            transaction_ref::TransactionRef,
            transactions_synchronizer::TransactionsSynchronizer,
        };

        fn make_syncer(
            context: Arc<Context>,
            network_client: Arc<FakeNetworkClient>,
        ) -> RegularCommitSyncer<FakeNetworkClient> {
            let block_verifier = Arc::new(NoopBlockVerifier {});
            let core_thread_dispatcher = Arc::new(MockCoreThreadDispatcher::default());
            let store: Arc<dyn Store> = Arc::new(MemStore::new());
            let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store)));
            let commit_vote_monitor = Arc::new(CommitVoteMonitor::new(context.clone()));
            let misbehavior_store = Arc::new(MisbehaviorStore::new(&context));
            let transactions_synchronizer = TransactionsSynchronizer::start(
                network_client.clone(),
                context.clone(),
                core_thread_dispatcher.clone(),
                dag_state.clone(),
                block_verifier.clone(),
            );
            let header_synchronizer = HeaderSynchronizer::start(
                network_client.clone(),
                context.clone(),
                core_thread_dispatcher.clone(),
                commit_vote_monitor.clone(),
                transactions_synchronizer,
                block_verifier.clone(),
                dag_state.clone(),
                false,
                None,
                misbehavior_store.clone(),
            );
            RegularCommitSyncer::new(
                context,
                core_thread_dispatcher,
                commit_vote_monitor,
                Arc::new(CommitConsumerMonitor::new(0)),
                network_client,
                block_verifier,
                dag_state,
                header_synchronizer,
                misbehavior_store,
                None,
            )
        }

        /// A complete regular-sync response set for commit range
        /// 1..=`num_commits`: chained commits, each committing its leader
        /// header, `headers_per_commit - 1` more headers of its round and one
        /// transaction, vote headers from a quorum certifying the last commit,
        /// and every committed header and transaction in commit order.
        fn commit_response(
            context: &Arc<Context>,
            num_commits: u32,
            headers_per_commit: u32,
        ) -> ((Vec<Bytes>, Vec<Bytes>), Vec<Bytes>, Vec<Bytes>) {
            let mut encoder = create_encoder(context);
            let mut commits: Vec<TrustedCommit> = Vec::new();
            let mut block_headers = Vec::new();
            let mut transactions = Vec::new();
            for round in 1..=num_commits {
                let serialized =
                    Transaction::serialize(&[Transaction::new(vec![round as u8; 16])]).unwrap();
                let commitment = TransactionsCommitment::compute_transactions_commitment(
                    &serialized,
                    context,
                    &mut encoder,
                )
                .unwrap();
                let transaction_ref = TransactionRef {
                    round,
                    author: AuthorityIndex::new_for_test(0),
                    transactions_commitment: commitment,
                };
                let headers: Vec<_> = (0..headers_per_commit)
                    .map(|i| {
                        VerifiedBlockHeader::new_for_test(
                            TestBlockHeader::new(round, (round - 1 + i) as u8).build(),
                        )
                    })
                    .collect();
                let previous_digest = commits
                    .last()
                    .map_or(CommitDigest::MIN, |commit| commit.digest());
                commits.push(TrustedCommit::new_for_test(
                    round,
                    previous_digest,
                    0,
                    headers[0].reference(),
                    headers.iter().map(|header| header.reference()).collect(),
                    vec![transaction_ref],
                ));
                block_headers.extend(headers.iter().map(|header| header.serialized().clone()));
                transactions.push(
                    bcs::to_bytes(&SerializedTransactionsV2 {
                        transaction_ref,
                        serialized_transactions: serialized,
                    })
                    .unwrap()
                    .into(),
                );
            }

            let last_commit = commits.last().unwrap().reference();
            let vote_headers: Vec<Bytes> = (0..3)
                .map(|author| {
                    let header = TestBlockHeader::new(num_commits + 1, author)
                        .set_commit_votes(vec![last_commit])
                        .build();
                    VerifiedBlockHeader::new_for_test(header)
                        .serialized()
                        .clone()
                })
                .collect();

            (
                (
                    commits
                        .iter()
                        .map(|commit| commit.serialized().clone())
                        .collect(),
                    vote_headers,
                ),
                block_headers,
                transactions,
            )
        }

        /// Runs `fetch_once` against the preset responses served by
        /// authority 1 and returns the result and the `Inner` whose
        /// misbehavior store the fetch recorded into.
        async fn run_fetch_once(
            commits: (Vec<Bytes>, Vec<Bytes>),
            block_headers: Vec<Bytes>,
            transactions: Vec<Bytes>,
            context: Arc<Context>,
        ) -> (
            ConsensusResult<RegularSyncOutput>,
            Arc<Inner<FakeNetworkClient>>,
        ) {
            let network_client = Arc::new(FakeNetworkClient {
                commits: Some(commits),
                block_headers: Some(block_headers),
                transactions: Some(transactions),
                ..Default::default()
            });
            let inner = make_syncer(context, network_client).inner;
            let result = RegularCommitSyncer::fetch_once(
                inner.clone(),
                AuthorityIndex::new_for_test(1),
                (1..=2).into(),
                Duration::from_millis(100),
            )
            .await;
            (result, inner)
        }

        /// Asserts the peers' unprovable fault counts and that no provable
        /// fault was recorded.
        fn assert_unprovable_faults(inner: &Inner<FakeNetworkClient>, expected: Vec<u64>) {
            assert_eq!(
                inner.misbehavior_store.in_memory_faulty_blocks_unprovable(),
                expected
            );
            assert_eq!(
                inner.misbehavior_store.in_memory_faulty_blocks_provable(),
                vec![0; 4]
            );
        }

        /// Missing transactions are tolerated (the transaction synchronizer
        /// fetches them later) and record no misbehavior. The result holds
        /// every header in commit order and only the returned transaction.
        #[tokio::test]
        async fn tolerates_missing_transactions_without_misbehavior() {
            let context = Arc::new(Context::new_for_test(4).0);
            let (commits, block_headers, mut transactions) = commit_response(&context, 2, 1);
            transactions.truncate(1);
            let expected_block_headers = block_headers.clone();
            let returned_transaction_ref =
                bcs::from_bytes::<SerializedTransactionsV2>(&transactions[0])
                    .unwrap()
                    .transaction_ref;

            let (result, inner) =
                run_fetch_once(commits, block_headers, transactions, context).await;

            let output = result.unwrap();
            assert_eq!(output.commits.len(), 2);
            assert_eq!(
                output
                    .block_headers
                    .iter()
                    .map(|header| header.serialized().clone())
                    .collect::<Vec<_>>(),
                expected_block_headers
            );
            assert_eq!(
                output
                    .transactions
                    .iter()
                    .map(|transaction| transaction.transaction_ref())
                    .collect::<Vec<_>>(),
                vec![returned_transaction_ref]
            );
            assert_unprovable_faults(&inner, vec![0; 4]);
        }

        /// An entry referencing a transaction that was not requested is
        /// charged to the serving peer.
        #[tokio::test]
        async fn records_misbehavior_for_unrequested_transaction() {
            let context = Arc::new(Context::new_for_test(4).0);
            let (commits, block_headers, _) = commit_response(&context, 2, 1);
            // Serve a transaction for a round no commit in the range commits to.
            let serialized = Transaction::serialize(&[Transaction::new(vec![9u8; 16])]).unwrap();
            let mut encoder = create_encoder(&context);
            let commitment = TransactionsCommitment::compute_transactions_commitment(
                &serialized,
                &context,
                &mut encoder,
            )
            .unwrap();
            let transactions = vec![
                bcs::to_bytes(&SerializedTransactionsV2 {
                    transaction_ref: TransactionRef {
                        round: 3,
                        author: AuthorityIndex::new_for_test(0),
                        transactions_commitment: commitment,
                    },
                    serialized_transactions: serialized,
                })
                .unwrap()
                .into(),
            ];

            let (result, inner) =
                run_fetch_once(commits, block_headers, transactions, context).await;

            let err = result.unwrap_err();
            assert!(
                matches!(err, ConsensusError::UnexpectedTransactionForCommit { .. }),
                "unexpected error: {err:?}"
            );
            assert_unprovable_faults(&inner, vec![0, 1, 0, 0]);
        }

        /// A header outside the requested set is charged to the serving peer.
        #[tokio::test]
        async fn records_misbehavior_for_unrequested_header() {
            let context = Arc::new(Context::new_for_test(4).0);
            let (commits, mut block_headers, transactions) = commit_response(&context, 2, 1);
            block_headers[1] =
                VerifiedBlockHeader::new_for_test(TestBlockHeader::new(3, 2).build())
                    .serialized()
                    .clone();

            let (result, inner) =
                run_fetch_once(commits, block_headers, transactions, context).await;

            let err = result.unwrap_err();
            assert!(
                matches!(err, ConsensusError::UnexpectedBlockHeaderForCommit { .. }),
                "unexpected error: {err:?}"
            );
            assert_unprovable_faults(&inner, vec![0, 1, 0, 0]);
        }

        /// A response missing one of the two headers of the second commit keeps
        /// the first commit with both its headers and only its transaction, and
        /// records no misbehavior, since an honest peer leaves out the headers
        /// it does not store.
        #[tokio::test]
        async fn keeps_the_commits_before_a_missing_header() {
            let context = Arc::new(Context::new_for_test(4).0);
            let (commits, mut block_headers, transactions) = commit_response(&context, 2, 2);
            block_headers.truncate(3);
            let expected_block_headers = block_headers[..2].to_vec();
            let kept_transaction_ref =
                bcs::from_bytes::<SerializedTransactionsV2>(&transactions[0])
                    .unwrap()
                    .transaction_ref;

            let (result, inner) =
                run_fetch_once(commits, block_headers, transactions, context).await;

            let output = result.unwrap();
            assert_eq!(
                output
                    .commits
                    .iter()
                    .map(|commit| commit.index())
                    .collect::<Vec<_>>(),
                vec![1]
            );
            assert_eq!(
                output
                    .block_headers
                    .iter()
                    .map(|header| header.serialized().clone())
                    .collect::<Vec<_>>(),
                expected_block_headers
            );
            assert_eq!(
                output
                    .transactions
                    .iter()
                    .map(|transaction| transaction.transaction_ref())
                    .collect::<Vec<_>>(),
                vec![kept_transaction_ref]
            );
            assert_unprovable_faults(&inner, vec![0; 4]);
        }

        /// A response missing the header of the first commit keeps no commit,
        /// so the fetch fails, still without recording misbehavior.
        #[tokio::test]
        async fn fails_when_the_first_commit_misses_a_header() {
            let context = Arc::new(Context::new_for_test(4).0);
            let (commits, block_headers, transactions) = commit_response(&context, 2, 1);

            let (result, inner) =
                run_fetch_once(commits, block_headers[1..].to_vec(), transactions, context).await;

            let err = result.unwrap_err();
            assert!(
                matches!(
                    err,
                    ConsensusError::NotEnoughHeadersFetched {
                        requested: 2,
                        received: 1,
                        ..
                    }
                ),
                "unexpected error: {err:?}"
            );
            assert_unprovable_faults(&inner, vec![0; 4]);
        }

        /// After a short header answer that arrives once the kept commit has
        /// its transactions, the fetch sends no later header or transaction
        /// request, and the rest of the range is queued again.
        #[tokio::test(start_paused = true)]
        async fn stops_requests_after_a_missing_header() {
            let (mut context, _) = Context::new_for_test(4);
            context.parameters.max_headers_per_commit_sync_fetch = 1;
            context.parameters.max_transactions_per_commit_sync_fetch = 1;
            let context = Arc::new(context);
            // The peer does not store the header of the second commit.
            let (network_client, header_refs, transaction_refs) =
                client_missing_a_header(&context, 3, 1, 1);
            let mut syncer = make_syncer(context, network_client.clone());

            let output = RegularCommitSyncer::fetch_once(
                syncer.inner.clone(),
                AuthorityIndex::new_for_test(1),
                (1..=3).into(),
                Duration::from_millis(100),
            )
            .await
            .unwrap();

            assert_output(&output, &[1], &header_refs[..1], &transaction_refs[..1]);
            assert_eq!(network_client.requested_header_peers.lock().len(), 2);
            assert_eq!(
                *network_client.requested_transaction_refs.lock(),
                vec![transaction_refs[0]]
            );
            assert_unprovable_faults(&syncer.inner, vec![0; 4]);

            syncer.handle_fetch_result(3, output).await;
            assert_eq!(
                syncer.pending_fetches,
                BTreeSet::from([CommitRange::new(2..=3)])
            );
        }

        /// A network client serving `commit_response` for commit range
        /// 1..=`num_commits`, except the header at `missing_header`, and the
        /// header and transaction refs in commit order.
        fn client_missing_a_header(
            context: &Arc<Context>,
            num_commits: u32,
            headers_per_commit: u32,
            missing_header: usize,
        ) -> (Arc<FakeNetworkClient>, Vec<BlockRef>, Vec<TransactionRef>) {
            let (commits, block_headers, transactions) =
                commit_response(context, num_commits, headers_per_commit);
            let header_refs: Vec<_> = block_headers
                .iter()
                .map(|bytes| {
                    VerifiedBlockHeader::new_from_bytes(bytes.clone())
                        .unwrap()
                        .reference()
                })
                .collect();
            let transaction_refs: Vec<_> = transactions
                .iter()
                .map(|bytes| {
                    bcs::from_bytes::<SerializedTransactionsV2>(bytes)
                        .unwrap()
                        .transaction_ref
                })
                .collect();
            let mut stored_block_headers: BTreeMap<_, _> =
                header_refs.iter().copied().zip(block_headers).collect();
            stored_block_headers.remove(&header_refs[missing_header]);
            let network_client = Arc::new(FakeNetworkClient {
                commits: Some(commits),
                stored_block_headers,
                stored_transactions: transaction_refs.iter().copied().zip(transactions).collect(),
                ..Default::default()
            });
            (network_client, header_refs, transaction_refs)
        }

        /// Asserts the output holds exactly these commits, headers and
        /// transactions, in this order.
        fn assert_output(
            output: &RegularSyncOutput,
            commit_indices: &[CommitIndex],
            header_refs: &[BlockRef],
            transaction_refs: &[TransactionRef],
        ) {
            assert_eq!(
                output
                    .commits
                    .iter()
                    .map(|commit| commit.index())
                    .collect::<Vec<_>>(),
                commit_indices
            );
            assert_eq!(
                output
                    .block_headers
                    .iter()
                    .map(|header| header.reference())
                    .collect::<Vec<_>>(),
                header_refs
            );
            assert_eq!(
                output
                    .transactions
                    .iter()
                    .map(|transaction| transaction.transaction_ref())
                    .collect::<Vec<_>>(),
                transaction_refs
            );
        }

        /// After a short header answer that arrives before the kept commits
        /// have their transactions, the fetch waits for every transaction
        /// request that covers them, and sends no later one.
        #[tokio::test(start_paused = true)]
        async fn waits_for_the_transactions_of_the_kept_commits() {
            let (mut context, _) = Context::new_for_test(4);
            context.parameters.max_transactions_per_commit_sync_fetch = 1;
            let context = Arc::new(context);
            // The peer does not store the header of the third commit.
            let (network_client, header_refs, transaction_refs) =
                client_missing_a_header(&context, 4, 1, 2);
            let syncer = make_syncer(context, network_client.clone());

            let output = RegularCommitSyncer::fetch_once(
                syncer.inner.clone(),
                AuthorityIndex::new_for_test(1),
                (1..=4).into(),
                Duration::from_millis(100),
            )
            .await
            .unwrap();

            assert_output(&output, &[1, 2], &header_refs[..2], &transaction_refs[..2]);
            assert_eq!(
                *network_client.requested_transaction_refs.lock(),
                transaction_refs[..2]
            );
            assert_unprovable_faults(&syncer.inner, vec![0; 4]);
        }

        /// A header of a dropped commit that came in an earlier full answer is
        /// left out of the output.
        #[tokio::test(start_paused = true)]
        async fn drops_the_fetched_headers_of_commits_that_are_not_kept() {
            let (mut context, _) = Context::new_for_test(4);
            context.parameters.max_headers_per_commit_sync_fetch = 1;
            let context = Arc::new(context);
            // The peer does not store the second header of the second commit.
            let (network_client, header_refs, transaction_refs) =
                client_missing_a_header(&context, 3, 2, 3);
            let syncer = make_syncer(context, network_client);

            let output = RegularCommitSyncer::fetch_once(
                syncer.inner.clone(),
                AuthorityIndex::new_for_test(1),
                (1..=3).into(),
                Duration::from_millis(100),
            )
            .await
            .unwrap();

            assert_output(&output, &[1], &header_refs[..2], &transaction_refs[..1]);
            assert_unprovable_faults(&syncer.inner, vec![0; 4]);
        }
    }
}
