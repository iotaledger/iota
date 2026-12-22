// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque, hash_map};

use dashmap::DashMap;
use fastcrypto_threshold::{dkg_v1, nodes::PartyId};
use iota_common::{fatal, random_util::randomize_cache_capacity_in_tests};
use iota_sdk_types::{
    CheckpointContents, ObjectId, ObjectReference, RandomnessRound, TransactionDigest,
    UserSignature, Version,
};
use iota_types::{
    base_types::AuthorityName,
    error::IotaResult,
    messages_checkpoint::{CheckpointContentsExt, CheckpointSequenceNumber},
    messages_consensus::{TransactionDenyRuleProposal, VersionedDkgConfirmation},
    transaction::SenderSignedTransactionAPI,
};
use moka::{policy::EvictionPolicy, sync::SegmentedCache as MokaCache};
use parking_lot::Mutex;
use tracing::{debug, info};
use typed_store::{Map, rocks::DBBatch};

use super::*;
use crate::{
    authority::{
        authority_per_epoch_store::{
            LockDetails, LockDetailsWrapper, report_aggregator::DBReceivedReportsStatePerAuthority,
        },
        shared_object_congestion_tracker::{
            CongestionPerObjectDebt, CongestionWorkerDebt, WorkerDebtSlots,
        },
    },
    checkpoints::PendingCheckpoint,
    consensus_handler::SequencedConsensusTransactionKey,
    epoch::{
        randomness::{
            CommitTimestampMs, SINGLETON_KEY, VersionedProcessedMessage,
            VersionedUsedProcessedMessages,
        },
        reconfiguration::ReconfigState,
    },
    fallback_fetch::try_do_fallback_lookup,
};

#[derive(Default)]
pub(crate) struct ConsensusCommitOutput {
    // Consensus and reconfig state
    consensus_round: CommitRound,
    commit_index: CommitIndex,
    consensus_messages_processed: BTreeSet<SequencedConsensusTransactionKey>,
    end_of_publish: BTreeSet<AuthorityName>,
    reconfig_state: Option<ReconfigState>,
    consensus_commit_stats: Option<ExecutionIndicesWithStats>,

    // transaction scheduling state
    next_shared_object_versions: Option<HashMap<ObjectId, Version>>,

    // congestion control state
    // debts for shared objects with no randomness
    congestion_control_object_debts: Vec<(ObjectId, u64)>,
    // debts for shared objects with randomness
    congestion_control_randomness_object_debts: Vec<(ObjectId, u64)>,
    // execution-worker debt carried over to the next commit (slots relative
    // to the next commit's start); covers all transactions, which one tracker
    // schedules. `None` when execution-worker congestion control is inactive.
    congestion_control_worker_debt: Option<WorkerDebtSlots>,
    // execution time of the transactions scheduled at this commit that runs
    // past its budget, for their dependents at later commits
    congestion_control_transaction_debts: Vec<(TransactionDigest, u64)>,
    // TODO: If we delay committing consensus output until after all deferrals have been loaded,
    // we can move deferred_txns to the ConsensusOutputCache and save disk bandwidth.
    deferred_txns: Vec<(DeferralKey, Vec<DeferredTransaction>)>,
    // deferred txns that have been loaded and can be removed
    deleted_deferred_txns: BTreeSet<DeferralKey>,

    // checkpoint state
    pending_checkpoints: Vec<PendingCheckpoint>,

    // random beacon state
    next_randomness_round: Option<(RandomnessRound, CommitTimestampMs)>,

    dkg_confirmations: BTreeMap<PartyId, VersionedDkgConfirmation>,
    dkg_processed_messages: BTreeMap<PartyId, VersionedProcessedMessage>,
    dkg_used_message: Option<VersionedUsedProcessedMessages>,
    // DKG state, the inner Option value persisted to `dkg_output_v2`:
    // - `Some(Some(out))` -- DKG success
    // - `Some(None)` -- terminal DKG failure, only set when `allow_dkg_completion_after_timeout`
    //   is off
    // - `None` -- DKG pending (default value)
    dkg_output: Option<Option<dkg_v1::Output<PkG, EncG>>>,

    // misbehavior report state — per-authority post-merge snapshot captured
    // at `process_report` time. The on-disk row for commit N is exactly the
    // state produced by commit N's processing of that authority's reports;
    // last-writer-wins handles multiple reports from the same authority
    // within one commit.
    report_state_snapshots: BTreeMap<u8, DBReceivedReportsStatePerAuthority>,

    // Scores computed in this commit, which completes the EndOfPublish quorum.
    final_validator_scores: Option<Vec<u64>>,

    // P-COOL owned object locks acquired in this commit
    owned_object_locks: HashMap<ObjectReference, LockDetails>,

    // The roots of this commit with a digest, system transactions included:
    // the transactions that execute from it. Written to `root_commits`.
    root_transactions: Vec<TransactionDigest>,

    // Latest overload-shed percentage advertised by each authority via
    // OverloadNotificationV1 during this commit. Flushed to
    // `authority_overload_notifications` atomically with `last_consensus_stats`
    // so a partial pre-flush state can never be observed on disk.
    overload_notifications: BTreeMap<AuthorityName, u8>,

    // Newest deny rule proposal from each authority received during this
    // commit. Flushed to `deny_rule_proposals` atomically with
    // `last_consensus_stats`.
    deny_rule_proposals: BTreeMap<AuthorityName, TransactionDenyRuleProposal>,

    // The mirror state reached by this commit's injected updates, when it
    // injected any. Written to `deny_rule_mirror` atomically with
    // `last_consensus_stats`.
    deny_rule_mirror: Option<DenyRuleSet>,
}

impl ConsensusCommitOutput {
    pub fn new(consensus_round: CommitRound, commit_index: CommitIndex) -> Self {
        Self {
            consensus_round,
            commit_index,
            ..Default::default()
        }
    }

    pub fn get_deleted_deferred_txn_keys(&self) -> impl Iterator<Item = DeferralKey> + use<'_> {
        self.deleted_deferred_txns.iter().cloned()
    }

    fn get_randomness_last_round_timestamp(&self) -> Option<CheckpointTimestamp> {
        self.next_randomness_round.as_ref().map(|(_, ts)| *ts)
    }

    fn get_highest_pending_checkpoint_height(&self) -> Option<CheckpointHeight> {
        self.pending_checkpoints.last().map(|cp| cp.height())
    }

    fn get_pending_checkpoints(
        &self,
        last: Option<CheckpointHeight>,
    ) -> impl Iterator<Item = &PendingCheckpoint> {
        self.pending_checkpoints.iter().filter(move |cp| {
            if let Some(last) = last {
                cp.height() > last
            } else {
                true
            }
        })
    }

    fn pending_checkpoint_exists(&self, index: &CheckpointHeight) -> bool {
        self.pending_checkpoints
            .iter()
            .any(|cp| cp.height() == *index)
    }

    pub fn insert_end_of_publish(&mut self, authority: AuthorityName) {
        self.end_of_publish.insert(authority);
    }

    pub(crate) fn record_consensus_commit_stats(&mut self, stats: ExecutionIndicesWithStats) {
        self.consensus_commit_stats = Some(stats);
    }

    // in testing code we often need to write to the db outside of a consensus
    // commit
    pub(crate) fn set_default_commit_stats_for_testing(&mut self) {
        self.record_consensus_commit_stats(Default::default());
    }

    pub fn store_reconfig_state(&mut self, state: ReconfigState) {
        self.reconfig_state = Some(state);
    }

    pub fn record_consensus_message_processed(&mut self, key: SequencedConsensusTransactionKey) {
        self.consensus_messages_processed.insert(key);
    }

    /// The keys recorded as processed by this commit.
    pub(crate) fn consensus_messages_processed(
        &self,
    ) -> impl Iterator<Item = &SequencedConsensusTransactionKey> {
        self.consensus_messages_processed.iter()
    }

    pub(crate) fn record_report_state_snapshot(
        &mut self,
        authority_index: crate::consensus_types::AuthorityIndex,
        snapshot: DBReceivedReportsStatePerAuthority,
    ) {
        // Truncate to `u8` at the storage boundary; committees are bounded at
        // 256 by Starfish.
        self.report_state_snapshots
            .insert(authority_index as u8, snapshot);
    }

    /// Returns `true` if at least one `process_report` ran during this commit.
    /// Used by the consensus handler to skip `Scoreboard::update_scores` on
    /// commits that can't change the score vector.
    pub(crate) fn has_report_state_changes(&self) -> bool {
        !self.report_state_snapshots.is_empty()
    }

    pub(crate) fn record_final_validator_scores(&mut self, scores: Vec<u64>) {
        self.final_validator_scores = Some(scores);
    }

    pub fn set_next_shared_object_versions(&mut self, next_versions: HashMap<ObjectId, Version>) {
        assert!(self.next_shared_object_versions.is_none());
        self.next_shared_object_versions = Some(next_versions);
    }

    pub fn defer_transactions(&mut self, key: DeferralKey, transactions: Vec<DeferredTransaction>) {
        self.deferred_txns.push((key, transactions));
    }

    pub fn delete_loaded_deferred_transactions(&mut self, deferral_keys: &[DeferralKey]) {
        self.deleted_deferred_txns
            .extend(deferral_keys.iter().cloned());
    }

    pub fn insert_pending_checkpoint(&mut self, checkpoint: PendingCheckpoint) {
        self.pending_checkpoints.push(checkpoint);
    }

    pub fn reserve_next_randomness_round(
        &mut self,
        next_randomness_round: RandomnessRound,
        commit_timestamp: CommitTimestampMs,
    ) {
        assert!(self.next_randomness_round.is_none());
        self.next_randomness_round = Some((next_randomness_round, commit_timestamp));
    }

    pub fn insert_dkg_confirmation(&mut self, conf: VersionedDkgConfirmation) {
        self.dkg_confirmations.insert(conf.sender(), conf);
    }

    pub fn insert_dkg_processed_message(&mut self, message: VersionedProcessedMessage) {
        self.dkg_processed_messages
            .insert(message.sender(), message);
    }

    pub fn insert_dkg_used_messages(&mut self, used_messages: VersionedUsedProcessedMessages) {
        self.dkg_used_message = Some(used_messages);
    }

    pub fn set_dkg_output(&mut self, output: Option<dkg_v1::Output<PkG, EncG>>) {
        self.dkg_output = Some(output);
    }

    pub fn set_congestion_control_object_debts(&mut self, object_debts: Vec<(ObjectId, u64)>) {
        self.congestion_control_object_debts = object_debts;
    }

    pub fn set_congestion_control_randomness_object_debts(
        &mut self,
        object_debts: Vec<(ObjectId, u64)>,
    ) {
        self.congestion_control_randomness_object_debts = object_debts;
    }

    pub fn set_congestion_control_worker_debt(&mut self, debt: WorkerDebtSlots) {
        self.congestion_control_worker_debt = Some(debt);
    }

    pub fn set_congestion_control_transaction_debts(
        &mut self,
        transaction_debts: Vec<(TransactionDigest, u64)>,
    ) {
        self.congestion_control_transaction_debts = transaction_debts;
    }

    pub fn set_owned_object_locks(&mut self, locks: HashMap<ObjectReference, LockDetails>) {
        self.owned_object_locks = locks;
    }

    pub fn set_root_transactions(&mut self, roots: Vec<TransactionDigest>) {
        self.root_transactions = roots;
    }

    pub fn record_overload_notification(&mut self, authority: AuthorityName, percentage: u8) {
        self.overload_notifications.insert(authority, percentage);
    }

    /// Records `proposal`, keeping the newest generation per authority.
    pub fn record_deny_rule_proposal(&mut self, proposal: TransactionDenyRuleProposal) {
        if self
            .deny_rule_proposals
            .get(&proposal.authority)
            .is_none_or(|existing| existing.generation < proposal.generation)
        {
            self.deny_rule_proposals
                .insert(proposal.authority, proposal);
        }
    }

    /// The deny rule proposals recorded during this commit so far.
    pub(super) fn deny_rule_proposals(
        &self,
    ) -> &BTreeMap<AuthorityName, TransactionDenyRuleProposal> {
        &self.deny_rule_proposals
    }

    /// Records the mirror state reached by this commit's injected updates.
    pub fn record_deny_rule_mirror(&mut self, rules: DenyRuleSet) {
        self.deny_rule_mirror = Some(rules);
    }

    pub fn write_to_batch(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        batch: &mut DBBatch,
    ) -> IotaResult {
        let tables = epoch_store.tables()?;
        // Once this batch is durable the handler resumes above this commit and
        // never replays it, so its saved validation decisions retire with it.
        if epoch_store.pcool_bookkeeping_enabled() {
            if let Some(candidates) = tables
                .post_consensus_decision_candidates
                .get(&self.commit_index)?
            {
                batch.delete_batch(
                    &tables.post_consensus_decisions,
                    candidates
                        .into_iter()
                        .map(|digest| (self.commit_index, digest)),
                )?;
                batch.delete_batch(
                    &tables.post_consensus_decision_candidates,
                    [self.commit_index],
                )?;
            }
        }
        batch.insert_batch(
            &tables.consensus_message_processed,
            self.consensus_messages_processed
                .iter()
                .map(|key| (key, true)),
        )?;

        batch.insert_batch(
            &tables.end_of_publish,
            self.end_of_publish.iter().map(|authority| (authority, ())),
        )?;

        if let Some(reconfig_state) = &self.reconfig_state {
            batch.insert_batch(
                &tables.reconfig_state,
                [(RECONFIG_STATE_INDEX, reconfig_state)],
            )?;
        }

        let consensus_commit_stats = self
            .consensus_commit_stats
            .as_ref()
            .expect("consensus_commit_stats must be set");

        batch.insert_batch(
            &tables.last_consensus_stats,
            [(LAST_CONSENSUS_STATS_ADDR, consensus_commit_stats)],
        )?;

        if let Some(next_versions) = &self.next_shared_object_versions {
            batch.insert_batch(&tables.next_shared_object_versions, next_versions)?;
        }

        if epoch_store
            .protocol_config
            .congestion_control_gas_price_feedback_mechanism()
        {
            batch.delete_batch(
                &tables.deferred_transactions_v2,
                &self.deleted_deferred_txns,
            )?;
            batch.insert_batch(
                &tables.deferred_transactions_v2,
                self.deferred_txns.iter().map(|(key, txns)| (key, txns)),
            )?;
        } else {
            batch.delete_batch(&tables.deferred_transactions, &self.deleted_deferred_txns)?;
            batch.insert_batch(
                &tables.deferred_transactions,
                self.deferred_txns
                    .iter()
                    .map(|entry| {
                        (
                            &entry.0,
                            entry
                                .1
                                .iter()
                                .map(|tx| tx.transaction.clone())
                                .collect::<Vec<_>>(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )?;
        }

        if let Some((round, commit_timestamp)) = self.next_randomness_round {
            batch.insert_batch(&tables.randomness_next_round, [(SINGLETON_KEY, round)])?;
            batch.insert_batch(
                &tables.randomness_last_round_timestamp,
                [(SINGLETON_KEY, commit_timestamp)],
            )?;
        }

        batch.insert_batch(&tables.dkg_confirmations, &self.dkg_confirmations)?;
        batch.insert_batch(&tables.dkg_processed_messages, &self.dkg_processed_messages)?;
        batch.insert_batch(
            &tables.dkg_used_messages,
            // using Option as iter
            self.dkg_used_message
                .iter()
                .map(|used_msgs| (SINGLETON_KEY, used_msgs)),
        )?;
        if let Some(output) = &self.dkg_output {
            batch.insert_batch(&tables.dkg_output_v2, [(SINGLETON_KEY, output)])?;
        }

        batch.insert_batch(
            &tables.congestion_control_object_debts,
            self.congestion_control_object_debts
                .iter()
                .map(|(object_id, debt)| {
                    (
                        *object_id,
                        CongestionPerObjectDebt::new(self.consensus_round, *debt),
                    )
                }),
        )?;
        batch.insert_batch(
            &tables.congestion_control_randomness_object_debts,
            self.congestion_control_randomness_object_debts
                .iter()
                .map(|(object_id, debt)| {
                    (
                        *object_id,
                        CongestionPerObjectDebt::new(self.consensus_round, *debt),
                    )
                }),
        )?;

        if let Some(debt) = &self.congestion_control_worker_debt {
            batch.insert_batch(
                &tables.congestion_control_worker_debt,
                [(
                    SINGLETON_KEY,
                    CongestionWorkerDebt::new(self.consensus_round, debt.clone()),
                )],
            )?;
        }
        batch.insert_batch(
            &tables.congestion_control_transaction_debts,
            self.congestion_control_transaction_debts
                .iter()
                .map(|(digest, debt)| {
                    (
                        *digest,
                        CongestionTransactionDebt::new(self.consensus_round, *debt),
                    )
                }),
        )?;

        if !self.report_state_snapshots.is_empty() {
            batch.insert_batch(
                &tables.received_reports_state,
                self.report_state_snapshots.iter(),
            )?;
        }

        if let Some(scores) = &self.final_validator_scores {
            batch.insert_batch(&tables.final_validator_scores, [(SINGLETON_KEY, scores)])?;
        }

        if !self.owned_object_locks.is_empty() {
            batch.insert_batch(
                &tables.owned_object_locked_transactions,
                self.owned_object_locks
                    .iter()
                    .map(|(obj_ref, lock)| (obj_ref, LockDetailsWrapper::from(*lock))),
            )?;
        }
        if !self.root_transactions.is_empty() {
            batch.insert_batch(
                &tables.root_commits,
                self.root_transactions
                    .iter()
                    .map(|digest| (*digest, self.commit_index)),
            )?;
        }
        batch.insert_batch(
            &tables.authority_overload_notifications,
            &self.overload_notifications,
        )?;

        batch.insert_batch(&tables.deny_rule_proposals, &self.deny_rule_proposals)?;
        if let Some(mirror) = &self.deny_rule_mirror {
            batch.insert_batch(&tables.deny_rule_mirror, [((), mirror)])?;
        }

        Ok(())
    }
}

/// `ConsensusOutputCache` holds outputs of consensus processing that do not
/// need to be committed to disk. Data quarantining guarantees that all of this
/// data will be used (e.g. for building checkpoints) before the consensus
/// commit from which it originated is marked as processed. Therefore we can
/// rely on replay of consensus commits to recover this data.
pub(crate) struct ConsensusOutputCache {
    // deferred transactions is only used by consensus handler so there should never be lock
    // contention
    // - hence no need for a DashMap.
    pub(super) deferred_transactions:
        Mutex<BTreeMap<DeferralKey, Vec<VerifiedSequencedConsensusTransaction>>>,

    // deferred transactions is only used by consensus handler so there should never be lock
    // contention
    // - hence no need for a DashMap.
    pub(super) deferred_transactions_v2: Mutex<BTreeMap<DeferralKey, Vec<DeferredTransaction>>>,

    // The digests of the deferred transactions, rebuilt from the maps above at
    // the end of each commit. Read by the consensus handler and by admission.
    deferred_transaction_digests: Mutex<HashSet<TransactionDigest>>,

    // user_signatures_for_checkpoints is written to by consensus handler and read from by
    // checkpoint builder The critical sections are small in both cases so a DashMap is
    // probably not helpful.
    pub(super) user_signatures_for_checkpoints:
        Mutex<HashMap<TransactionDigest, Arc<[UserSignature]>>>,

    executed_in_epoch: RwLock<DashMap<TransactionDigest, ()>>,
    executed_in_epoch_cache: MokaCache<TransactionDigest, ()>,
}

impl ConsensusOutputCache {
    pub(crate) fn new(tables: &AuthorityEpochTables, protocol_config: &ProtocolConfig) -> Self {
        let deferred_transactions = tables
            .get_all_deferred_transactions()
            .expect("load deferred transactions cannot fail");

        let deferred_transactions_v2 = tables
            .get_all_deferred_transactions_v2()
            .expect("load deferred transactions v2 cannot fail");

        let executed_in_epoch_cache_capacity = 50_000;

        let cache = Self {
            deferred_transactions: Mutex::new(deferred_transactions),
            deferred_transactions_v2: Mutex::new(deferred_transactions_v2),
            deferred_transaction_digests: Default::default(),
            user_signatures_for_checkpoints: Default::default(),
            executed_in_epoch: RwLock::new(DashMap::with_shard_amount(2048)),
            executed_in_epoch_cache: MokaCache::builder(8)
                // most queries should be for recent transactions
                .max_capacity(randomize_cache_capacity_in_tests(
                    executed_in_epoch_cache_capacity,
                ))
                .eviction_policy(EvictionPolicy::lru())
                .build(),
        };
        cache.rebuild_deferred_transaction_digests(protocol_config);
        cache
    }

    /// Rebuilds the digest index of the deferred transactions from the map
    /// in use: `deferred_transactions_v2` with the gas price feedback
    /// mechanism, `deferred_transactions` otherwise. Called once a commit's
    /// deferrals are stored and its reloaded keys are removed. The index stays
    /// empty while the epoch does not enable transaction dependencies.
    pub(crate) fn rebuild_deferred_transaction_digests(&self, protocol_config: &ProtocolConfig) {
        if !protocol_config.enable_transaction_dependencies() {
            return;
        }
        let digests: HashSet<_> =
            if protocol_config.congestion_control_gas_price_feedback_mechanism() {
                self.deferred_transactions_v2
                    .lock()
                    .values()
                    .flatten()
                    .filter_map(|tx| tx.transaction.0.transaction.executable_transaction_digest())
                    .collect()
            } else {
                self.deferred_transactions
                    .lock()
                    .values()
                    .flatten()
                    .filter_map(|tx| tx.0.transaction.executable_transaction_digest())
                    .collect()
            };
        *self.deferred_transaction_digests.lock() = digests;
    }

    pub(crate) fn is_deferred_transaction(&self, digest: &TransactionDigest) -> bool {
        self.deferred_transaction_digests.lock().contains(digest)
    }

    pub fn executed_in_current_epoch(&self, digest: &TransactionDigest) -> bool {
        self.executed_in_epoch
            .read()
            .contains_key(digest) ||
            // we use get instead of contains key to mark the entry as read
            self.executed_in_epoch_cache.get(digest).is_some()
    }

    // Called by execution
    pub fn insert_executed_in_epoch(&self, tx_digest: TransactionDigest) {
        assert!(
            self.executed_in_epoch
                .read()
                .insert(tx_digest, ())
                .is_none(),
            "transaction already executed"
        );
        self.executed_in_epoch_cache.insert(tx_digest, ());
    }

    // CheckpointExecutor calls this (indirectly) in order to prune the in-memory
    // cache of executed transactions. By the time this is called, the
    // transaction digests will have been committed to
    // the `executed_transactions_to_checkpoint` table.
    pub fn remove_executed_in_epoch(&self, tx_digests: &[TransactionDigest]) {
        let executed_in_epoch = self.executed_in_epoch.read();
        for tx_digest in tx_digests {
            executed_in_epoch.remove(tx_digest);
        }
    }

    pub fn remove_reverted_transaction(&self, tx_digest: &TransactionDigest) {
        // reverted transactions are not guaranteed to have been executed
        self.executed_in_epoch.read().remove(tx_digest);
    }

    /// At reconfig time, all checkpointed transactions must have been removed
    /// from self.executed_in_epoch
    pub fn get_uncheckpointed_transactions(&self) -> Vec<TransactionDigest> {
        self.executed_in_epoch
            .write() // exclusive lock to ensure consistent view
            .iter()
            .map(|e| *e.key())
            .collect()
    }
}

/// `ConsensusOutputQuarantine` holds outputs of consensus processing in memory
/// until the checkpoints for the commit have been certified.
pub(crate) struct ConsensusOutputQuarantine {
    // Output from consensus handler
    output_queue: VecDeque<ConsensusCommitOutput>,

    // Highest known certified checkpoint sequence number
    highest_executed_checkpoint: CheckpointSequenceNumber,

    // Checkpoint Builder output
    builder_checkpoint_summary:
        BTreeMap<CheckpointSequenceNumber, (BuilderCheckpointSummary, CheckpointContents)>,

    builder_digest_to_checkpoint: HashMap<TransactionDigest, CheckpointSequenceNumber>,

    // Any un-committed next versions are stored here.
    shared_object_next_versions: RefCountedHashMap<ObjectId, Version>,

    // The most recent congestion control debts for objects. Uses a ref-count to track
    // which objects still exist in some element of output_queue.
    // These debts will be moved to the epoch store when the corresponding consensus commit
    // is included in a checkpoint.
    congestion_control_object_debts: RefCountedHashMap<ObjectId, CongestionPerObjectDebt>,
    congestion_control_randomness_object_debts:
        RefCountedHashMap<ObjectId, CongestionPerObjectDebt>,
    congestion_control_transaction_debts:
        RefCountedHashMap<TransactionDigest, CongestionTransactionDebt>,

    processed_consensus_messages: RefCountedHashMap<SequencedConsensusTransactionKey, ()>,

    // P-COOL owned object locks (aggregate across all quarantined commits)
    owned_object_locks: HashMap<ObjectReference, LockDetails>,

    // The commit each root of a quarantined commit belongs to; the epoch table
    // `root_commits` holds the flushed commits' roots.
    root_commits: HashMap<TransactionDigest, CommitIndex>,

    // In-memory cache of the `authority_overload_notifications` table: the most
    // recent load-shedding percentage each authority has broadcast, for the
    // commits that have already been flushed to disk. Loaded once from the
    // table when the epoch store is constructed and updated as commits are
    // flushed, so the per-commit read path never has to iterate RocksDB. The
    // disk table only exists for persistence across restarts. Notifications
    // from commits still in `output_queue` are layered on top by
    // `current_overload_notifications`.
    cached_overload_notifications: HashMap<AuthorityName, u8>,

    // In-memory cache of the `deny_rule_proposals` table, maintained exactly
    // like `cached_overload_notifications`: seeded at construction, advanced
    // as commits are flushed, overlaid with queued commits by
    // `current_deny_rule_proposals`.
    cached_deny_rule_proposals: BTreeMap<AuthorityName, TransactionDenyRuleProposal>,

    metrics: Arc<EpochMetrics>,
}

/// What a flush staged into its batch and still holds in the quarantine.
/// [`ConsensusOutputQuarantine::remove_flushed`] removes it once the batch is
/// written.
#[derive(Default)]
pub(super) struct StagedFlush {
    /// The staged builder summaries, lowest sequence number first.
    builder_summaries: Vec<CheckpointSequenceNumber>,
    /// The staged commit outputs, in the order of the queue.
    commits: Vec<CommitIndex>,
    /// The handler rows of the staged commits.
    rows: Vec<FlushedCommitRows>,
}

impl ConsensusOutputQuarantine {
    pub(super) fn new(
        highest_executed_checkpoint: CheckpointSequenceNumber,
        cached_overload_notifications: HashMap<AuthorityName, u8>,
        cached_deny_rule_proposals: BTreeMap<AuthorityName, TransactionDenyRuleProposal>,
        authority_metrics: Arc<EpochMetrics>,
    ) -> Self {
        Self {
            highest_executed_checkpoint,

            output_queue: VecDeque::new(),
            builder_checkpoint_summary: BTreeMap::new(),
            builder_digest_to_checkpoint: HashMap::new(),
            shared_object_next_versions: RefCountedHashMap::new(),
            congestion_control_object_debts: RefCountedHashMap::new(),
            congestion_control_randomness_object_debts: RefCountedHashMap::new(),
            congestion_control_transaction_debts: RefCountedHashMap::new(),
            processed_consensus_messages: RefCountedHashMap::new(),
            owned_object_locks: HashMap::new(),
            root_commits: HashMap::new(),
            cached_overload_notifications,
            cached_deny_rule_proposals,
            metrics: authority_metrics,
        }
    }

    // Write methods - all methods in this block insert new data into the
    // quarantine. There are only two sources! ConsensusHandler and
    // CheckpointBuilder.

    // Push all data gathered from a consensus commit into the quarantine.
    pub(super) fn push_consensus_output(
        &mut self,
        output: ConsensusCommitOutput,
        epoch_store: &AuthorityPerEpochStore,
    ) -> IotaResult {
        self.insert_shared_object_next_versions(&output);
        self.insert_congestion_control_debts(&output);
        self.insert_processed_consensus_messages(&output);
        self.insert_owned_object_locks(&output);
        self.insert_root_commits(&output);
        let has_deny_rule_proposals = !output.deny_rule_proposals.is_empty();
        self.output_queue.push_back(output);

        // Recompute the active deny rules whenever a commit recorded
        // proposals, so the set applies from the next commit on. Computed
        // inline: `epoch_store` methods that take the quarantine lock would
        // self-deadlock here.
        if has_deny_rule_proposals {
            epoch_store.store_active_transaction_deny_rules(&self.current_deny_rule_proposals());
        }

        self.metrics
            .consensus_quarantine_queue_size
            .set(self.output_queue.len() as i64);

        // we may already have observed the certified checkpoint for this round, if
        // state sync is running ahead of consensus, so there may be data to
        // commit right away.
        self.commit(epoch_store)
    }

    // Record a newly built checkpoint.
    pub(super) fn insert_builder_summary(
        &mut self,
        sequence_number: CheckpointSequenceNumber,
        summary: BuilderCheckpointSummary,
        contents: CheckpointContents,
    ) {
        debug!(?sequence_number, "inserting builder summary {:?}", summary);
        for tx in contents.iter() {
            self.builder_digest_to_checkpoint
                .insert(tx.transaction, sequence_number);
        }
        self.builder_checkpoint_summary
            .insert(sequence_number, (summary, contents));
    }

    // Commit methods.
    /// Updates the highest executed checkpoint and stages into `batch` the
    /// data that is now below the watermark, as [`Self::stage_flush`] does.
    pub(super) fn update_highest_executed_checkpoint(
        &mut self,
        checkpoint: CheckpointSequenceNumber,
        epoch_store: &AuthorityPerEpochStore,
        batch: &mut DBBatch,
    ) -> IotaResult<StagedFlush> {
        self.highest_executed_checkpoint = checkpoint;
        self.stage_flush(epoch_store, batch)
    }

    pub(super) fn commit(&mut self, epoch_store: &AuthorityPerEpochStore) -> IotaResult {
        // A flush that has staged its batch removes the front of the queue
        // once the batch is written. Nothing else may flush until then. The
        // next flush writes what is due now.
        let Some(_flush) = epoch_store.quarantine_flush_lock.try_lock() else {
            return Ok(());
        };
        let mut batch = epoch_store.db_batch()?;
        let staged = self.stage_flush(epoch_store, &mut batch)?;
        // No fsync: the write-then-evict order holds across a process crash
        // only; see the `handler_object_state` module docs.
        batch.write()?;
        let flushed = self.remove_flushed(staged);
        epoch_store.evict_flushed_commit_rows(&flushed);
        Ok(())
    }

    /// Stages into `batch` all data below the watermark and leaves it in the
    /// quarantine, so a read finds it there until the batch is written.
    ///
    /// The caller writes `batch` and then passes the result to
    /// [`Self::remove_flushed`]. It holds
    /// `AuthorityPerEpochStore::quarantine_flush_lock` from this call to that
    /// one, so no other flush stages the same data.
    fn stage_flush(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        batch: &mut DBBatch,
    ) -> IotaResult<StagedFlush> {
        // The commit algorithm is simple:
        // 1. First commit all checkpoint builder state which is below the watermark.
        // 2. Determine the consensus commit height that corresponds to the highest committed
        //    checkpoint.
        // 3. Commit all consensus output at that height or below.

        let tables = epoch_store.tables()?;
        let mut staged = StagedFlush::default();

        let mut highest_committed_height = None;

        // The builder inserts every checkpoint of one build together, all
        // tagged with the build's `checkpoint_height`. The builder resumes
        // after the highest persisted height and the loop below releases every
        // commit at or below it, so a height must only be persisted once all
        // of its checkpoints are executed.
        let flush_up_to = self.last_sequence_of_executed_height_groups();

        for (seq, (builder_summary, contents)) in &self.builder_checkpoint_summary {
            if Some(*seq) > flush_up_to {
                break;
            }

            batch.insert_batch(
                &tables.builder_digest_to_checkpoint,
                contents.iter().map(|tx| (tx.transaction, *seq)),
            )?;

            batch.insert_batch(
                &tables.builder_checkpoint_summary,
                [(*seq, builder_summary)],
            )?;

            let checkpoint_height = builder_summary
                .checkpoint_height
                .expect("non-genesis checkpoint must have height");
            if let Some(highest) = highest_committed_height {
                // Checkpoints of one build share a height.
                assert!(
                    checkpoint_height >= highest,
                    "checkpoint height {checkpoint_height} must not fall below the previously flushed height {highest}"
                );
            }

            highest_committed_height = Some(checkpoint_height);
            staged.builder_summaries.push(*seq);
        }

        let Some(highest_committed_height) = highest_committed_height else {
            return Ok(staged);
        };

        for output in &self.output_queue {
            // A consensus commit can have more than one pending checkpoint (a regular one
            // and a randomnes one). We can only write the consensus commit if
            // the highest pending checkpoint associated with it has
            // been processed by the builder.
            let Some(highest_in_commit) = output.get_highest_pending_checkpoint_height() else {
                // if highest is none, we have already written the pending checkpoint for the
                // final epoch, so there is no more data that needs to be
                // committed.
                break;
            };
            if highest_in_commit > highest_committed_height {
                break;
            }

            info!(
                "committing output with highest pending checkpoint height {:?}",
                highest_in_commit
            );
            staged.rows.extend(epoch_store.stage_flushed_commit_rows(
                output.commit_index,
                &output.pending_checkpoints,
                batch,
            )?);
            output.write_to_batch(epoch_store, batch)?;
            staged.commits.push(output.commit_index);
        }

        Ok(staged)
    }

    /// Removes from the quarantine what `staged` wrote, and returns the rows
    /// the caller must then evict from the handler object state. Call it only
    /// after the batch of [`Self::stage_flush`] is written, so a read that
    /// asks the quarantine first and the tables second always finds the data.
    pub(super) fn remove_flushed(&mut self, staged: StagedFlush) -> Vec<FlushedCommitRows> {
        for staged_seq in staged.builder_summaries {
            let (seq, (_, contents)) = self
                .builder_checkpoint_summary
                .pop_first()
                .expect("a staged builder summary should still be in the quarantine");
            assert_eq!(
                seq, staged_seq,
                "the lowest builder summary should be the staged one"
            );
            for tx in contents.iter() {
                let digest = &tx.transaction;
                assert_eq!(
                    self.builder_digest_to_checkpoint.remove(digest),
                    Some(seq),
                    "transaction {digest} should map to the checkpoint that holds it"
                );
            }
        }
        for staged_commit in staged.commits {
            let output = self
                .output_queue
                .pop_front()
                .expect("a staged commit output should still be in the quarantine");
            assert_eq!(
                output.commit_index, staged_commit,
                "the front of the queue should be the staged commit"
            );
            self.remove_shared_object_next_versions(&output);
            self.remove_processed_consensus_messages(&output);
            self.remove_congestion_control_debts(&output);
            self.remove_owned_object_locks(&output);
            self.remove_root_commits(&output);
            // Advance the in-memory caches as the commit leaves the queue, so
            // they stay equal to the tables the batch wrote.
            self.cached_overload_notifications
                .extend(&output.overload_notifications);
            self.cached_deny_rule_proposals
                .extend(output.deny_rule_proposals);
        }
        self.metrics
            .consensus_quarantine_queue_size
            .set(self.output_queue.len() as i64);
        staged.rows
    }

    /// The last executed builder checkpoint whose `checkpoint_height` is fully
    /// executed, i.e. excluding the trailing checkpoints that share a height
    /// with the first unexecuted one.
    fn last_sequence_of_executed_height_groups(&self) -> Option<CheckpointSequenceNumber> {
        let first_unexecuted_height = self
            .builder_checkpoint_summary
            .range(self.highest_executed_checkpoint + 1..)
            .next()
            .map(|(_, (summary, _))| summary.checkpoint_height);
        self.builder_checkpoint_summary
            .range(..=self.highest_executed_checkpoint)
            .rev()
            .find(|(_, (summary, _))| Some(summary.checkpoint_height) != first_unexecuted_height)
            .map(|(seq, _)| *seq)
    }

    fn insert_shared_object_next_versions(&mut self, output: &ConsensusCommitOutput) {
        if let Some(next_versions) = output.next_shared_object_versions.as_ref() {
            for (object_id, next_version) in next_versions.iter() {
                self.shared_object_next_versions
                    .insert(*object_id, *next_version);
            }
        }
    }

    // Insert congestion control debts into the in-memory quarantine. This should be
    // called when a new consensus commit output is created following sequencing, so
    // this includes the debts accrued during sequencing of this round.
    fn insert_congestion_control_debts(&mut self, output: &ConsensusCommitOutput) {
        let current_round = output.consensus_round;

        for (object_id, debt) in output.congestion_control_object_debts.iter() {
            self.congestion_control_object_debts.insert(
                *object_id,
                CongestionPerObjectDebt::new(current_round, *debt),
            );
        }

        for (object_id, debt) in output.congestion_control_randomness_object_debts.iter() {
            self.congestion_control_randomness_object_debts.insert(
                *object_id,
                CongestionPerObjectDebt::new(current_round, *debt),
            );
        }

        for (digest, debt) in output.congestion_control_transaction_debts.iter() {
            self.congestion_control_transaction_debts.insert(
                *digest,
                CongestionTransactionDebt::new(current_round, *debt),
            );
        }
    }

    // Remove congestion control debts from the in-memory quarantine. This should be
    // called when the corresponding consensus commit output is included in a
    // checkpoint and moved to the epoch store.
    fn remove_congestion_control_debts(&mut self, output: &ConsensusCommitOutput) {
        for (object_id, _) in output.congestion_control_object_debts.iter() {
            self.congestion_control_object_debts.remove(object_id);
        }
        for (object_id, _) in output.congestion_control_randomness_object_debts.iter() {
            self.congestion_control_randomness_object_debts
                .remove(object_id);
        }
        for (digest, _) in output.congestion_control_transaction_debts.iter() {
            self.congestion_control_transaction_debts.remove(digest);
        }
    }

    fn insert_processed_consensus_messages(&mut self, output: &ConsensusCommitOutput) {
        for tx_key in output.consensus_messages_processed.iter() {
            self.processed_consensus_messages.insert(tx_key.clone(), ());
        }
    }

    fn remove_processed_consensus_messages(&mut self, output: &ConsensusCommitOutput) {
        for tx_key in output.consensus_messages_processed.iter() {
            self.processed_consensus_messages.remove(tx_key);
        }
    }

    fn remove_shared_object_next_versions(&mut self, output: &ConsensusCommitOutput) {
        if let Some(next_versions) = output.next_shared_object_versions.as_ref() {
            for object_id in next_versions.keys() {
                if !self.shared_object_next_versions.remove(object_id) {
                    fatal!(
                        "Shared object next version not found in quarantine: {:?}",
                        object_id
                    );
                }
            }
        }
    }

    fn insert_owned_object_locks(&mut self, output: &ConsensusCommitOutput) {
        for (obj_ref, lock_details) in &output.owned_object_locks {
            self.owned_object_locks.insert(*obj_ref, *lock_details);
        }
    }

    fn remove_owned_object_locks(&mut self, output: &ConsensusCommitOutput) {
        for obj_ref in output.owned_object_locks.keys() {
            self.owned_object_locks.remove(obj_ref);
        }
    }

    pub(super) fn get_owned_object_lock(&self, obj_ref: &ObjectReference) -> Option<LockDetails> {
        self.owned_object_locks.get(obj_ref).copied()
    }

    fn insert_root_commits(&mut self, output: &ConsensusCommitOutput) {
        for digest in &output.root_transactions {
            self.root_commits.insert(*digest, output.commit_index);
        }
    }

    fn remove_root_commits(&mut self, output: &ConsensusCommitOutput) {
        for digest in &output.root_transactions {
            self.root_commits.remove(digest);
        }
    }

    pub(super) fn get_root_commit(&self, digest: &TransactionDigest) -> Option<CommitIndex> {
        self.root_commits.get(digest).copied()
    }

    // Read methods - all methods in this block return data from the quarantine
    // which would otherwise be found in the database.

    pub(super) fn highest_executed_checkpoint(&self) -> CheckpointSequenceNumber {
        self.highest_executed_checkpoint
    }

    pub(super) fn last_built_summary(&self) -> Option<&BuilderCheckpointSummary> {
        self.builder_checkpoint_summary
            .values()
            .last()
            .map(|(summary, _)| summary)
    }

    pub(super) fn get_built_summary(
        &self,
        sequence: CheckpointSequenceNumber,
    ) -> Option<&BuilderCheckpointSummary> {
        self.builder_checkpoint_summary
            .get(&sequence)
            .map(|(summary, _)| summary)
    }

    pub(super) fn included_transaction_in_checkpoint(&self, digest: &TransactionDigest) -> bool {
        self.builder_digest_to_checkpoint.contains_key(digest)
    }

    pub(super) fn is_consensus_message_processed(
        &self,
        key: &SequencedConsensusTransactionKey,
    ) -> bool {
        self.processed_consensus_messages.contains_key(key)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.output_queue.is_empty()
    }

    pub(super) fn get_next_shared_object_versions(
        &self,
        tables: &AuthorityEpochTables,
        objects_to_init: &[(ObjectId, Version)],
    ) -> IotaResult<Vec<Option<Version>>> {
        Ok(do_fallback_lookup(
            objects_to_init,
            |(object_id, _)| {
                if let Some(next_version) = self.shared_object_next_versions.get(object_id) {
                    CacheResult::Hit(Some(*next_version))
                } else {
                    CacheResult::Miss
                }
            },
            |object_keys| {
                tables
                    .next_shared_object_versions
                    .multi_get(object_keys.iter().map(|(object_id, _)| object_id))
                    .expect("db error")
            },
        ))
    }

    pub(super) fn get_highest_pending_checkpoint_height(&self) -> Option<CheckpointHeight> {
        self.output_queue
            .back()
            .and_then(|output| output.get_highest_pending_checkpoint_height())
    }

    pub(super) fn get_pending_checkpoints(
        &self,
        last: Option<CheckpointHeight>,
    ) -> Vec<(CheckpointHeight, PendingCheckpoint)> {
        let mut checkpoints = Vec::new();
        for output in &self.output_queue {
            checkpoints.extend(
                output
                    .get_pending_checkpoints(last)
                    .map(|cp| (cp.height(), cp.clone())),
            );
        }
        if cfg!(debug_assertions) {
            let mut prev = None;
            for (height, _) in &checkpoints {
                if let Some(prev) = prev {
                    assert!(prev < *height);
                }
                prev = Some(*height);
            }
        }
        checkpoints
    }

    pub(super) fn pending_checkpoint_exists(&self, index: &CheckpointHeight) -> bool {
        self.output_queue
            .iter()
            .any(|output| output.pending_checkpoint_exists(index))
    }

    /// Returns the current overload notifications keyed by authority: the
    /// in-memory cache of the persisted table with every queued
    /// (processed-but-not-yet-flushed) commit's notifications layered on top,
    /// in commit (queue) order. Later commits overwrite earlier ones. This
    /// reflects the logical state across the disk/queue split without
    /// iterating the persisted state.
    pub(super) fn current_overload_notifications(&self) -> HashMap<AuthorityName, u8> {
        let mut notifications = self.cached_overload_notifications.clone();
        for output in &self.output_queue {
            for (authority, percentage) in &output.overload_notifications {
                notifications.insert(*authority, *percentage);
            }
        }
        notifications
    }

    /// The final validator scores of each queued commit, oldest first.
    #[cfg(test)]
    pub(super) fn queued_final_validator_scores_for_test(&self) -> Vec<Option<Vec<u64>>> {
        self.output_queue
            .iter()
            .map(|output| output.final_validator_scores.clone())
            .collect()
    }

    #[cfg(test)]
    pub(super) fn apply_cached_overload_notification_for_test(
        &mut self,
        authority: AuthorityName,
        percentage: u8,
    ) {
        self.cached_overload_notifications
            .insert(authority, percentage);
    }

    /// Returns the current deny rule proposals keyed by authority: the
    /// in-memory cache of the persisted table with every queued
    /// (processed-but-not-yet-flushed) commit's proposals layered on top.
    pub(super) fn current_deny_rule_proposals(
        &self,
    ) -> BTreeMap<AuthorityName, TransactionDenyRuleProposal> {
        let mut proposals = self.cached_deny_rule_proposals.clone();
        for output in &self.output_queue {
            for (authority, proposal) in &output.deny_rule_proposals {
                proposals.insert(*authority, proposal.clone());
            }
        }
        proposals
    }

    /// Returns the generation of `authority`'s newest recorded proposal, if
    /// any. The record path keeps generations monotonic, so the newest queued
    /// entry (or, failing that, the flushed one) is the maximum.
    pub(super) fn deny_rule_proposal_generation(&self, authority: &AuthorityName) -> Option<u64> {
        self.output_queue
            .iter()
            .rev()
            .find_map(|output| output.deny_rule_proposals.get(authority))
            .or_else(|| self.cached_deny_rule_proposals.get(authority))
            .map(|proposal| proposal.generation)
    }

    #[cfg(test)]
    pub(super) fn apply_cached_deny_rule_proposal_for_test(
        &mut self,
        proposal: TransactionDenyRuleProposal,
    ) {
        self.cached_deny_rule_proposals
            .insert(proposal.authority, proposal);
    }

    pub(super) fn get_randomness_last_round_timestamp(&self) -> Option<CheckpointTimestamp> {
        self.output_queue
            .iter()
            .rev()
            .filter_map(|output| output.get_randomness_last_round_timestamp())
            .next()
    }

    pub(crate) fn load_initial_object_debts(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        current_round: CommitRound,
        for_randomness: bool,
        transactions: &[VerifiedSequencedConsensusTransaction],
    ) -> IotaResult<impl IntoIterator<Item = (ObjectId, u64)>> {
        let protocol_config = epoch_store.protocol_config();
        let tables = epoch_store.tables()?;
        let default_per_commit_limit = protocol_config
            .max_accumulated_txn_cost_per_object_in_mysticeti_commit_as_option()
            .unwrap_or_default();
        let (hash_table, db_table, per_commit_limit) = if for_randomness {
            (
                &self.congestion_control_randomness_object_debts,
                &tables.congestion_control_randomness_object_debts,
                default_per_commit_limit,
            )
        } else {
            (
                &self.congestion_control_object_debts,
                &tables.congestion_control_object_debts,
                default_per_commit_limit,
            )
        };
        let mut shared_input_object_ids: Vec<_> = transactions
            .iter()
            // Only user transactions carry shared inputs to preload; which kinds
            // those are lives in `as_sender_signed_transaction`. System transactions contribute
            // none.
            .filter_map(|tx| match &tx.0.transaction {
                SequencedConsensusTransactionKind::External(ext) => {
                    ext.kind.as_sender_signed_transaction()
                }
                SequencedConsensusTransactionKind::System(_) => None,
            })
            .flat_map(|data| {
                data.shared_input_objects()
                    .into_iter()
                    .map(|obj| obj.object_id)
            })
            .collect();
        shared_input_object_ids.sort();
        shared_input_object_ids.dedup();

        // First, try to load any debts from the in-memory quarantine.
        // For any misses, fall back to the database stored in the epoch store. We
        // expect misses if the object debt was last modified in a consensus commit that
        // has now been included in a checkpoint.
        let results = do_fallback_lookup(
            &shared_input_object_ids,
            |object_id| {
                if let Some(debt) = hash_table.get(object_id) {
                    CacheResult::Hit(Some(debt.into_v1()))
                } else {
                    CacheResult::Miss
                }
            },
            |object_ids| {
                db_table
                    .multi_get(object_ids)
                    .expect("db error")
                    .into_iter()
                    .map(|debt| debt.map(|debt| debt.into_v1()))
                    .collect()
            },
        );

        Ok(results
            .into_iter()
            .zip(shared_input_object_ids)
            .filter_map(|(debt, object_id)| debt.map(|debt| (debt, object_id)))
            .map(move |((round, debt), object_id)| {
                // Stored debts already account for the budget of the round in which
                // they were accumulated. Application of budget from future rounds to
                // the debt is handled here.
                assert!(current_round > round);
                let num_rounds = current_round - round - 1;
                let debt = debt.saturating_sub(per_commit_limit * num_rounds);
                (object_id, debt)
            }))
    }

    /// Loads the execution time still ahead, at `current_round`, of the
    /// transactions in `dependencies`, as carried over from the commits that
    /// scheduled them and aged by the commits elapsed since, like the
    /// per-object debts. Seeds the tracker so a dependent starts after its
    /// dependency ends. Transactions without a debt left are not returned.
    ///
    /// # Panics
    ///
    /// Panics if a debt was stored at `current_round` or a later round.
    pub(crate) fn load_initial_transaction_debts(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        current_round: CommitRound,
        dependencies: &HashSet<TransactionDigest>,
    ) -> IotaResult<Vec<(TransactionDigest, u64)>> {
        let tables = epoch_store.tables()?;
        let per_commit_limit = epoch_store
            .protocol_config()
            .max_accumulated_txn_cost_per_object_in_mysticeti_commit_as_option()
            .unwrap_or_default();
        let dependencies: Vec<_> = dependencies.iter().copied().collect();
        if dependencies.is_empty() {
            return Ok(Vec::new());
        }

        let results = try_do_fallback_lookup(
            &dependencies,
            |digest| {
                Ok(self
                    .congestion_control_transaction_debts
                    .get(digest)
                    .map_or(CacheResult::Miss, |debt| {
                        CacheResult::Hit(Some(debt.into_v1()))
                    }))
            },
            |digests| {
                Ok(tables
                    .congestion_control_transaction_debts
                    .multi_get(digests)?
                    .into_iter()
                    .map(|debt| debt.map(|debt| debt.into_v1()))
                    .collect())
            },
        )?;

        Ok(results
            .into_iter()
            .zip(dependencies)
            .filter_map(|(debt, digest)| debt.map(|debt| (debt, digest)))
            .filter_map(|((round, debt), digest)| {
                // Stored debts already account for the budget of the round in which
                // they were accumulated, as for the per-object debts. Commits are
                // processed in round order, so a debt comes from an earlier one.
                assert!(
                    current_round > round,
                    "transaction debt of {digest} stored at round {round}, not before round \
                     {current_round}"
                );
                let num_rounds = current_round - round - 1;
                let debt = debt.saturating_sub(per_commit_limit * num_rounds);
                (debt > 0).then_some((digest, debt))
            })
            .collect())
    }

    /// Loads the execution-worker debt carried over into `current_round`
    /// (aged for the elapsed commits), to seed the worker concurrency profile.
    /// Reads the most recent debt from the in-memory quarantine, falling
    /// back to the last checkpointed value in the epoch store. Returns an
    /// empty debt when none is recorded.
    pub(crate) fn load_initial_worker_debt(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        current_round: CommitRound,
    ) -> IotaResult<WorkerDebtSlots> {
        let tables = epoch_store.tables()?;
        let per_commit_limit = epoch_store
            .protocol_config()
            .max_accumulated_txn_cost_per_object_in_mysticeti_commit_as_option()
            .unwrap_or_default();

        // Most recent debt from a not-yet-checkpointed commit, else the
        // last checkpointed value persisted in the epoch store.
        let debt = self
            .output_queue
            .iter()
            .rev()
            .find_map(|output| {
                output
                    .congestion_control_worker_debt
                    .clone()
                    .map(|slots| CongestionWorkerDebt::new(output.consensus_round, slots))
            })
            .or_else(|| {
                tables
                    .congestion_control_worker_debt
                    .get(&SINGLETON_KEY)
                    .expect("db error")
            });

        Ok(debt
            .map(|debt| debt.decayed(current_round, per_commit_limit))
            .unwrap_or_default())
    }

    /// Used in testing to load transaction debts, as `(round, debt)`. Only
    /// looks in the in-memory quarantine.
    #[cfg(test)]
    pub(super) fn load_stored_transaction_debts_for_testing(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<(CommitRound, u64)>> {
        digests
            .iter()
            .map(|digest| {
                self.congestion_control_transaction_debts
                    .get(digest)
                    .map(|debt| debt.into_v1())
            })
            .collect()
    }

    /// Used in testing to load debts. Only looks in the in-memory quarantine.
    #[cfg(test)]
    pub(super) fn load_stored_object_debts_for_testing(
        &self,
        for_randomness: bool,
        object_ids: &[ObjectId],
    ) -> IotaResult<Vec<Option<CongestionPerObjectDebt>>> {
        let hash_table = if for_randomness {
            &self.congestion_control_randomness_object_debts
        } else {
            &self.congestion_control_object_debts
        };
        Ok(object_ids
            .iter()
            .map(|object_id| hash_table.get(object_id).copied())
            .collect())
    }
}

/// A wrapper around `HashMap` that uses ref counts to keep entries alive until
/// they are no longer needed.
///
/// If there are `N` inserts for the same key, the key will not be removed until
/// there are `N` removes.
///
/// It is intended to track the *latest* value for a given key, so duplicate
/// inserts are intended to overwrite any prior value.
#[derive(Debug, Default)]
struct RefCountedHashMap<K, V> {
    map: HashMap<K, (usize, V)>,
}

impl<K, V> RefCountedHashMap<K, V>
where
    K: Clone + Eq + std::hash::Hash,
{
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
        }
    }

    pub fn insert(&mut self, key: K, value: V) {
        let entry = self.map.entry(key);
        match entry {
            hash_map::Entry::Occupied(mut entry) => {
                let (ref_count, v) = entry.get_mut();
                *ref_count += 1;
                *v = value;
            }
            hash_map::Entry::Vacant(entry) => {
                entry.insert((1, value));
            }
        }
    }

    // Returns true if the key was present, false otherwise.
    // Note that the key may not be removed if present, as it may have a refcount >
    // 1.
    pub fn remove(&mut self, key: &K) -> bool {
        let entry = self.map.entry(key.clone());
        match entry {
            hash_map::Entry::Occupied(mut entry) => {
                let (ref_count, _) = entry.get_mut();
                *ref_count -= 1;
                if *ref_count == 0 {
                    entry.remove();
                }
                true
            }
            hash_map::Entry::Vacant(_) => false,
        }
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key).map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use iota_sdk_types::{CheckpointSummary, GasCostSummary};
    use iota_types::{
        base_types::{ExecutionDigests, dbg_addr},
        crypto::{AccountPrivateKey, get_key_pair},
        messages_checkpoint::CheckpointSummaryExt,
        transaction::{TEST_ONLY_GAS_UNIT_FOR_TRANSFER, TransactionKey},
    };

    use super::*;
    use crate::{
        authority::{
            authority_test_utils::{
                init_state_with_ids, init_transfer_transaction, send_and_confirm_transaction,
            },
            test_authority_builder::TestAuthorityBuilder,
        },
        checkpoints::{
            BuilderCheckpointSummary, CheckpointHeight, PendingCheckpointContentsV1,
            PendingCheckpointInfo,
        },
    };

    fn pending_checkpoint(
        roots: Vec<TransactionKey>,
        checkpoint_height: CheckpointHeight,
    ) -> PendingCheckpoint {
        PendingCheckpoint::V1(PendingCheckpointContentsV1 {
            roots,
            details: PendingCheckpointInfo {
                timestamp_ms: 0,
                last_of_epoch: false,
                checkpoint_height,
            },
        })
    }

    fn output_with_pending_checkpoints(
        round: CommitRound,
        checkpoint_heights: impl IntoIterator<Item = CheckpointHeight>,
    ) -> ConsensusCommitOutput {
        let mut output = ConsensusCommitOutput::new(round, round);
        output.set_default_commit_stats_for_testing();
        for checkpoint_height in checkpoint_heights {
            output.insert_pending_checkpoint(pending_checkpoint(vec![], checkpoint_height));
        }
        output
    }

    fn builder_summary(
        epoch_store: &AuthorityPerEpochStore,
        sequence_number: CheckpointSequenceNumber,
        checkpoint_height: CheckpointHeight,
        position_in_commit: usize,
    ) -> (BuilderCheckpointSummary, CheckpointContents) {
        let contents =
            CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::random()]);
        let summary = CheckpointSummary::new_with_protocol_config(
            epoch_store.protocol_config(),
            epoch_store.epoch(),
            sequence_number,
            0,
            &contents,
            None,
            GasCostSummary::default(),
            None,
            0,
            vec![],
            vec![],
            iota_types::attestation::AttestationTotals::default(),
        );
        let builder_summary = BuilderCheckpointSummary {
            summary,
            checkpoint_height: Some(checkpoint_height),
            position_in_commit,
        };
        (builder_summary, contents)
    }

    fn execute_up_to(
        quarantine: &mut ConsensusOutputQuarantine,
        epoch_store: &AuthorityPerEpochStore,
        sequence_number: CheckpointSequenceNumber,
    ) {
        let mut batch = epoch_store.db_batch_for_test();
        let staged = quarantine
            .update_highest_executed_checkpoint(sequence_number, epoch_store, &mut batch)
            .unwrap();
        batch.write().unwrap();
        quarantine.remove_flushed(staged);
    }

    fn persisted_builder_summary_heights(
        epoch_store: &AuthorityPerEpochStore,
    ) -> Vec<(CheckpointSequenceNumber, Option<CheckpointHeight>)> {
        epoch_store
            .tables()
            .unwrap()
            .builder_checkpoint_summary
            .safe_iter()
            .map(|entry| {
                let (seq, summary) = entry.unwrap();
                (seq, summary.checkpoint_height)
            })
            .collect()
    }

    /// A build that splits into several checkpoints inserts all of them with
    /// one `checkpoint_height`. Flushing them together once they are all
    /// executed must not trip the height-monotonicity check.
    #[tokio::test]
    async fn flushes_chunks_sharing_a_height_together() {
        let state = TestAuthorityBuilder::new().build().await;
        let epoch_store = state.epoch_store_for_testing();
        let mut quarantine = ConsensusOutputQuarantine::new(
            9,
            HashMap::new(),
            BTreeMap::new(),
            epoch_store.metrics.clone(),
        );

        quarantine
            .push_consensus_output(output_with_pending_checkpoints(1, [40]), &epoch_store)
            .unwrap();
        for (seq, position) in [(10, 0), (11, 1)] {
            let (summary, contents) = builder_summary(&epoch_store, seq, 40, position);
            quarantine.insert_builder_summary(seq, summary, contents);
        }

        execute_up_to(&mut quarantine, &epoch_store, 11);

        assert!(quarantine.output_queue.is_empty());
        assert_eq!(
            persisted_builder_summary_heights(&epoch_store),
            vec![(10, Some(40)), (11, Some(40))]
        );
    }

    /// A consensus commit whose checkpoints were split stays quarantined,
    /// and none of its builder summaries are persisted, until the last chunk
    /// is executed. Persisting only the first chunk would make the builder
    /// resume past the unbuilt remainder after a restart.
    #[tokio::test]
    async fn keeps_commit_quarantined_until_last_chunk_is_executed() {
        let state = TestAuthorityBuilder::new().build().await;
        let epoch_store = state.epoch_store_for_testing();
        let mut quarantine = ConsensusOutputQuarantine::new(
            9,
            HashMap::new(),
            BTreeMap::new(),
            epoch_store.metrics.clone(),
        );

        quarantine
            .push_consensus_output(output_with_pending_checkpoints(1, [40]), &epoch_store)
            .unwrap();
        for (seq, position) in [(10, 0), (11, 1)] {
            let (summary, contents) = builder_summary(&epoch_store, seq, 40, position);
            quarantine.insert_builder_summary(seq, summary, contents);
        }

        execute_up_to(&mut quarantine, &epoch_store, 10);

        assert_eq!(quarantine.output_queue.len(), 1);
        assert_eq!(quarantine.builder_checkpoint_summary.len(), 2);
        assert!(persisted_builder_summary_heights(&epoch_store).is_empty());

        execute_up_to(&mut quarantine, &epoch_store, 11);

        assert!(quarantine.output_queue.is_empty());
        assert!(quarantine.builder_checkpoint_summary.is_empty());
        assert_eq!(
            persisted_builder_summary_heights(&epoch_store),
            vec![(10, Some(40)), (11, Some(40))]
        );
    }

    /// When the builder coalesces several pending checkpoints into one build,
    /// every chunk carries the group's last height. No commit in the group may
    /// be released before the group's last chunk is executed.
    #[tokio::test]
    async fn releases_grouped_commits_only_when_the_group_is_complete() {
        let state = TestAuthorityBuilder::new().build().await;
        let epoch_store = state.epoch_store_for_testing();
        let mut quarantine = ConsensusOutputQuarantine::new(
            9,
            HashMap::new(),
            BTreeMap::new(),
            epoch_store.metrics.clone(),
        );

        for (round, height) in [(1, 40), (2, 41), (3, 42)] {
            quarantine
                .push_consensus_output(
                    output_with_pending_checkpoints(round, [height]),
                    &epoch_store,
                )
                .unwrap();
        }
        for (seq, position) in [(10, 0), (11, 1)] {
            let (summary, contents) = builder_summary(&epoch_store, seq, 42, position);
            quarantine.insert_builder_summary(seq, summary, contents);
        }

        execute_up_to(&mut quarantine, &epoch_store, 10);

        assert_eq!(quarantine.output_queue.len(), 3);

        execute_up_to(&mut quarantine, &epoch_store, 11);

        assert!(quarantine.output_queue.is_empty());
    }

    /// Executing a split build one checkpoint at a time persists nothing and
    /// releases nothing until the last chunk, whichever chunk a crash would
    /// follow.
    #[tokio::test]
    async fn flushes_three_chunks_only_after_the_last_one_is_executed() {
        let state = TestAuthorityBuilder::new().build().await;
        let epoch_store = state.epoch_store_for_testing();
        let mut quarantine = ConsensusOutputQuarantine::new(
            9,
            HashMap::new(),
            BTreeMap::new(),
            epoch_store.metrics.clone(),
        );

        quarantine
            .push_consensus_output(output_with_pending_checkpoints(1, [40]), &epoch_store)
            .unwrap();
        for (seq, position) in [(10, 0), (11, 1), (12, 2)] {
            let (summary, contents) = builder_summary(&epoch_store, seq, 40, position);
            quarantine.insert_builder_summary(seq, summary, contents);
        }

        for executed in [10, 11] {
            execute_up_to(&mut quarantine, &epoch_store, executed);
            assert_eq!(quarantine.output_queue.len(), 1);
            assert_eq!(quarantine.builder_checkpoint_summary.len(), 3);
            assert!(persisted_builder_summary_heights(&epoch_store).is_empty());
        }

        execute_up_to(&mut quarantine, &epoch_store, 12);

        assert!(quarantine.output_queue.is_empty());
        assert_eq!(
            persisted_builder_summary_heights(&epoch_store),
            vec![(10, Some(40)), (11, Some(40)), (12, Some(40))]
        );
    }

    /// The epoch store records a commit that generated randomness as two
    /// pending checkpoints in one `ConsensusCommitOutput`: the regular one at
    /// the commit's height and the randomness one at height + 1. The commit is
    /// released only when the randomness checkpoint is executed, so a complete
    /// split build of the regular checkpoint is not enough on its own.
    #[tokio::test]
    async fn waits_for_the_randomness_checkpoint_of_a_split_commit() {
        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
        let object_id = ObjectId::random();
        let gas_id = ObjectId::random();
        let state = init_state_with_ids(vec![(sender, object_id), (sender, gas_id)]).await;
        let epoch_store = state.epoch_store_for_testing();

        // The flush of a commit reads the effects of its roots when the P-COOL
        // flow is on, so the randomness root stands for an executed
        // transaction.
        let rgp = state.reference_gas_price_for_testing().unwrap();
        let transfer = init_transfer_transaction(
            &state,
            sender,
            &sender_key,
            dbg_addr(2),
            state.get_object(&object_id).unwrap().object_ref(),
            state.get_object(&gas_id).unwrap().object_ref(),
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
            rgp,
        );
        let (certificate, _) = send_and_confirm_transaction(&state, transfer.into_inner())
            .await
            .unwrap();
        let randomness_root =
            TransactionKey::RandomnessRound(epoch_store.epoch(), RandomnessRound::new(1));
        epoch_store
            .insert_tx_key(randomness_root, *certificate.digest())
            .unwrap();
        let mut quarantine = ConsensusOutputQuarantine::new(
            9,
            HashMap::new(),
            BTreeMap::new(),
            epoch_store.metrics.clone(),
        );

        let regular_height = 40;
        let randomness_height = regular_height + 1;
        let mut output = ConsensusCommitOutput::new(1, 1);
        output.set_default_commit_stats_for_testing();
        output.insert_pending_checkpoint(pending_checkpoint(vec![], regular_height));
        output.insert_pending_checkpoint(pending_checkpoint(
            vec![randomness_root],
            randomness_height,
        ));
        quarantine
            .push_consensus_output(output, &epoch_store)
            .unwrap();

        // The regular checkpoint was split in two, the randomness checkpoint
        // is a separate build.
        for (seq, height, position) in [
            (10, regular_height, 0),
            (11, regular_height, 1),
            (12, randomness_height, 0),
        ] {
            let (summary, contents) = builder_summary(&epoch_store, seq, height, position);
            quarantine.insert_builder_summary(seq, summary, contents);
        }

        execute_up_to(&mut quarantine, &epoch_store, 11);

        assert_eq!(quarantine.output_queue.len(), 1);
        assert_eq!(
            persisted_builder_summary_heights(&epoch_store),
            vec![(10, Some(regular_height)), (11, Some(regular_height))]
        );

        execute_up_to(&mut quarantine, &epoch_store, 12);

        assert!(quarantine.output_queue.is_empty());
        assert_eq!(
            persisted_builder_summary_heights(&epoch_store),
            vec![
                (10, Some(regular_height)),
                (11, Some(regular_height)),
                (12, Some(randomness_height)),
            ]
        );
    }

    /// A transaction debt is read from the quarantine while its commit is
    /// there, and from the epoch table once the commit is flushed, aged by the
    /// budget of every commit after the one that stored it.
    #[tokio::test]
    async fn loads_transaction_debts_from_the_quarantine_and_the_epoch_table() {
        let state = TestAuthorityBuilder::new().build().await;
        let epoch_store = state.epoch_store_for_testing();
        let budget = epoch_store
            .protocol_config()
            .max_accumulated_txn_cost_per_object_in_mysticeti_commit_as_option()
            .expect("the test protocol config sets a per-commit budget");
        let mut quarantine = ConsensusOutputQuarantine::new(
            9,
            HashMap::new(),
            BTreeMap::new(),
            epoch_store.metrics.clone(),
        );
        let flushed = TransactionDigest::random();
        let run_out = TransactionDigest::random();
        let quarantined = TransactionDigest::random();
        let without_debt = TransactionDigest::random();

        let mut output = output_with_pending_checkpoints(1, [40]);
        output.set_congestion_control_transaction_debts(vec![
            (flushed, 3 * budget),
            (run_out, 2 * budget),
        ]);
        quarantine
            .push_consensus_output(output, &epoch_store)
            .unwrap();
        let (summary, contents) = builder_summary(&epoch_store, 10, 40, 0);
        quarantine.insert_builder_summary(10, summary, contents);
        execute_up_to(&mut quarantine, &epoch_store, 10);
        assert!(quarantine.output_queue.is_empty());
        assert!(
            quarantine
                .congestion_control_transaction_debts
                .get(&flushed)
                .is_none()
        );

        let mut output = output_with_pending_checkpoints(2, [41]);
        output.set_congestion_control_transaction_debts(vec![(quarantined, 3 * budget)]);
        quarantine
            .push_consensus_output(output, &epoch_store)
            .unwrap();

        let mut debts = quarantine
            .load_initial_transaction_debts(
                &epoch_store,
                4,
                &HashSet::from([flushed, run_out, quarantined, without_debt]),
            )
            .unwrap();
        debts.sort();
        let mut expected = vec![(flushed, budget), (quarantined, 2 * budget)];
        expected.sort();
        assert_eq!(debts, expected);
    }
}
