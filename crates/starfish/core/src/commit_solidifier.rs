// Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use parking_lot::RwLock;
use tracing::debug;

use crate::{
    CommitIndex, CommittedSubDag, commit::PendingSubDag, dag_state::DagState,
    transaction_ref::TransactionRef,
};

/// The `CommitSolidifier` is responsible for managing and handling
/// the commit process for newly committed pending sub-dags. It ensures that
/// sub-dags that are sent for execution are solid, i.e. all transactions
/// included in the pending sub_dags are locally available and sub-dags are
/// committed in order. The `CommitSolidifier` also tracks the highest committed
/// index and maintains a buffer for pending sub-dags for which either the
/// transactions are not yet available or the previous sub-dags are missing
/// transactions and have not been output yet.
///
/// # Fields
/// - `dag_state`: Shared state of the DAG.
/// - `pending_subdags`: Buffer for sub-dags waiting to be committed.
/// - `last_committed_index`: Tracks the highest committed sub-dag index.
///
/// # Usage
/// The `CommitSolidifier` is used to process newly committed sub-dags by
/// retrieving information about potentially missing transactions.
pub(crate) struct CommitSolidifier {
    dag_state: Arc<RwLock<DagState>>,
    // Buffer for pending subdags, keyed by commit_ref.index for order
    pending_subdags: BTreeMap<u32, PendingSubDag>,
    // The highest solid commit_ref.index
    last_solid_committed_index: CommitIndex,
}

impl CommitSolidifier {
    pub(crate) fn new(dag_state: Arc<RwLock<DagState>>) -> Self {
        // the last_solid_committed_index is set non-trivially during a recovery process
        // before the first usage of try_commit method.
        let last_solid_committed_index = 0;
        Self {
            dag_state,
            pending_subdags: BTreeMap::new(),
            last_solid_committed_index,
        }
    }

    pub(crate) fn set_last_solid_committed_index(&mut self, index: CommitIndex) {
        self.last_solid_committed_index = index;
    }

    /// Removes the buffered commits at or below `index`.
    pub(crate) fn remove_pending_subdags_up_to(&mut self, index: CommitIndex) {
        self.pending_subdags
            .retain(|&commit_index, _| commit_index > index);
    }

    /// Gets all missing transactions from pending subdags.
    ///
    /// # Returns
    /// A `BTreeSet` of `TransactionRef`s for which transactions are
    /// missing.
    pub(crate) fn get_missing_transaction_data(&self) -> BTreeSet<TransactionRef> {
        let mut missing = BTreeSet::new();
        let dag_state = self.dag_state.read();

        // Check all pending subdags for missing transactions
        for subdag in self.pending_subdags.values() {
            let exists = dag_state.contains_transactions(subdag.committed_transaction_refs.clone());
            for (i, exists) in exists.iter().enumerate() {
                if !exists {
                    missing.insert(subdag.committed_transaction_refs[i]);
                }
            }
        }
        missing
    }

    /// Attempts to retrieve transactions included in the newly created commits.
    /// Adds the PendingSubDag to the buffer if any transactions are missing and
    /// outputs them once they are available.
    ///
    /// # Arguments
    /// - `subdags`: A slice of `PendingSubDag` to be committed.
    ///
    /// # Returns
    /// A tuple containing:
    /// - `Vec<CommittedSubDag>`: Successfully committed sub-dags.
    /// - `Vec<BlockRef>`: References to blocks with missing transactions preventing further
    ///   commits.
    pub(crate) fn try_get_solid_sub_dags(
        &mut self,
        subdags: &[PendingSubDag],
    ) -> (Vec<CommittedSubDag>, Vec<TransactionRef>) {
        // Add new subdags to the buffer
        for subdag in subdags {
            self.pending_subdags
                .entry(subdag.commit_ref.index)
                .or_insert_with(|| subdag.clone());
        }
        let mut committed_subdags = Vec::new();
        let mut last_solid_committed = self.last_solid_committed_index;
        let mut missing = BTreeSet::new();

        // Try to commit in order
        loop {
            let next_index = last_solid_committed + 1;
            // If the next expected subdag is not in the buffer, we cannot commit anything
            // further
            let Some(pending_subdag) = self.pending_subdags.get(&next_index) else {
                break;
            };
            match self.try_get_one_solid_sub_dag_internal(pending_subdag) {
                Ok(committed_subdag) => {
                    committed_subdags.push(committed_subdag);
                    self.pending_subdags.remove(&next_index);
                    last_solid_committed = next_index;
                }
                Err(missing_refs) => {
                    // If we have missing refs, we cannot commit this subdag
                    debug!(
                        "Cannot create CommittedSubDag at index {}. Missing refs: {:?}",
                        next_index, missing_refs
                    );

                    break; // Can't commit further until this one is ready
                }
            }
        }

        // Update with the latest solid_commit_refs which are used for commit syncer
        if !committed_subdags.is_empty() {
            let solid_commit_refs = committed_subdags
                .iter()
                .map(|subdag| subdag.commit_ref)
                .collect();
            self.dag_state
                .write()
                .update_pending_commit_votes(solid_commit_refs);
        }

        // Update last_committed_index
        self.last_solid_committed_index = last_solid_committed;

        // Only check for missing refs in the newly passed subdags that weren't
        // processed yet
        for subdag in subdags {
            if subdag.commit_ref.index > self.last_solid_committed_index {
                // Query dag_state directly for missing transactions
                let dag_state_guard = self.dag_state.read();
                let exists = dag_state_guard
                    .contains_transactions(subdag.committed_transaction_refs.clone());
                drop(dag_state_guard);
                for (i, exists) in exists.iter().enumerate() {
                    if !exists {
                        missing.insert(subdag.committed_transaction_refs[i]);
                    }
                }
            }
        }

        (committed_subdags, missing.into_iter().collect())
    }

    /// Internal method to retrieve all transactions committed to PendingSubDag
    /// and form CommittedSubDAG if all of them are locally available
    ///
    /// # Arguments
    /// - `subdag`: A reference to the `PendingSubDag` to be committed.
    ///
    /// # Returns
    /// - `Ok(CommittedSubDag)`: If all required transactions are in DagState
    /// - `Err(Vec<BlockRef>)`: If some transactions are missing.
    fn try_get_one_solid_sub_dag_internal(
        &self,
        subdag: &PendingSubDag,
    ) -> Result<CommittedSubDag, Vec<TransactionRef>> {
        let dag_state = self.dag_state.read();
        // Get transactions and check if any are missing
        let transaction_results =
            dag_state.get_verified_transactions(&subdag.committed_transaction_refs);
        let mut missing = Vec::new();
        for (i, tx_opt) in transaction_results.iter().enumerate() {
            if tx_opt.is_none() {
                missing.push(subdag.committed_transaction_refs[i]);
            }
        }

        if missing.is_empty() {
            // All transactions exist, so we can create a CommittedSubDag
            let transactions = transaction_results
                .into_iter()
                .map(|tx| tx.expect("Transaction must exist since we checked"))
                .collect();

            // Delayed subdags see current store state, not state at leader-round
            // commit time. Safe: counts are absolute and consumers merge-max.
            let misbehavior_counts = dag_state.misbehavior_store().snapshot_totals();
            Ok(CommittedSubDag::new(
                subdag.leader,
                subdag.base.headers.clone(),
                subdag.base.committed_header_refs.clone(),
                transactions,
                subdag.timestamp_ms,
                subdag.commit_ref,
                subdag.reputation_scores_desc.clone(),
                misbehavior_counts,
            ))
        } else {
            Err(missing)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use parking_lot::RwLock;

    use super::*;
    use crate::{
        block_header::{BlockRef, Round, TestBlockHeader, VerifiedBlockHeader},
        commit::{CommitDigest, CommitRef, PendingSubDag},
        context::Context,
        dag_state::{DagState, DataSource},
        encoder::create_encoder,
        storage::mem_store::MemStore,
        test_dag_builder::DagBuilder,
    };

    /// The blocks of a test DAG, and a DAG state holding them.
    struct TestSetup {
        dag_state: Arc<RwLock<DagState>>,
        dag_builder: DagBuilder,
        context: Arc<Context>,
    }

    impl TestSetup {
        /// Builds `num_rounds` rounds of blocks. The DAG state holds all their
        /// headers, and the transactions of every block except the
        /// `(round, block index)` pairs in `without_transactions`.
        fn new(num_rounds: Round, without_transactions: &[(Round, usize)]) -> Self {
            let (context, _) = Context::new_for_test(2);
            let context = Arc::new(context);
            let dag_state = Arc::new(RwLock::new(DagState::new(
                context.clone(),
                Arc::new(MemStore::new()),
            )));
            let mut dag_builder = DagBuilder::new(context.clone());
            dag_builder.layers(1..=num_rounds).build();

            let mut state = dag_state.write();
            state.accept_block_headers(dag_builder.block_headers(1..=num_rounds), DataSource::Test);
            for round in 1..=num_rounds {
                for (i, block) in dag_builder.blocks(round..=round).into_iter().enumerate() {
                    if !without_transactions.contains(&(round, i)) {
                        state.add_transactions(block.verified_transactions, DataSource::Test);
                    }
                }
            }
            drop(state);

            Self {
                dag_state,
                dag_builder,
                context,
            }
        }

        /// Adds the transactions of the `(round, block index)` pairs to the DAG
        /// state.
        fn add_transactions(&self, blocks: &[(Round, usize)]) {
            let mut state = self.dag_state.write();
            for &(round, index) in blocks {
                let transactions = self.dag_builder.blocks(round..=round)[index]
                    .verified_transactions
                    .clone();
                state.add_transactions(transactions, DataSource::Test);
            }
        }

        /// The transaction ref of the block at `index` in `round`.
        fn transaction_ref(&self, round: Round, index: usize) -> TransactionRef {
            self.dag_builder.block_headers(round..=round)[index].transaction_ref()
        }

        /// The transaction refs of every block in `round`.
        fn transaction_refs_of_round(&self, round: Round) -> Vec<TransactionRef> {
            self.dag_builder
                .block_headers(round..=round)
                .iter()
                .map(|header| header.transaction_ref())
                .collect()
        }
    }

    /// A commit at `index` of the transactions in `committed_transaction_refs`.
    /// It has no leader or headers, which the solidifier only passes on.
    fn pending_subdag(
        index: CommitIndex,
        committed_transaction_refs: Vec<TransactionRef>,
    ) -> PendingSubDag {
        PendingSubDag::new(
            BlockRef::MIN,
            vec![],
            vec![],
            committed_transaction_refs,
            0,
            CommitRef::new(index, CommitDigest::MIN),
            vec![],
        )
    }

    /// Tests the happy path where a single sub-dag is successfully committed.
    #[tokio::test]
    async fn test_happy_path_commit() {
        let setup = TestSetup::new(3, &[]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let subdag = pending_subdag(1, setup.transaction_refs_of_round(1));

        let (committed, missing) = commit_solidifier.try_get_solid_sub_dags(&[subdag]);
        assert_eq!(committed.len(), 1);
        assert!(missing.is_empty());
        assert_eq!(commit_solidifier.last_solid_committed_index, 1);
        assert!(commit_solidifier.pending_subdags.is_empty());
    }

    /// A committed ref whose commitment is over an empty transaction list
    /// counts as present without a stored payload, so it neither blocks
    /// solidification nor enters the missing set.
    #[tokio::test]
    async fn test_empty_transactions_solidify_without_payload() {
        let setup = TestSetup::new(3, &[]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let mut encoder = create_encoder(&setup.context);
        let empty_header = VerifiedBlockHeader::new_for_test(
            TestBlockHeader::new_with_commitment(1, 1, &setup.context, &mut encoder).build(),
        );

        let subdag = pending_subdag(1, vec![empty_header.transaction_ref()]);

        let (committed, missing) = commit_solidifier.try_get_solid_sub_dags(&[subdag]);
        assert_eq!(committed.len(), 1);
        assert!(missing.is_empty());
        assert_eq!(committed[0].transactions.len(), 1);
        assert!(!committed[0].transactions[0].has_transactions());
        assert!(commit_solidifier.pending_subdags.is_empty());
    }

    #[tokio::test]
    async fn test_commit_after_missing_blocks_arrive() {
        // Without the transactions of the first block of round 1.
        let setup = TestSetup::new(3, &[(1, 0)]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let committed_ref = setup.transaction_ref(1, 0);
        let subdag = pending_subdag(1, vec![committed_ref]);

        // The first attempt should fail due to a missing block
        let (committed, missing) =
            commit_solidifier.try_get_solid_sub_dags(std::slice::from_ref(&subdag));
        assert!(committed.is_empty());
        assert_eq!(missing, vec![committed_ref]);
        assert_eq!(commit_solidifier.pending_subdags.len(), 1);
        assert_eq!(commit_solidifier.last_solid_committed_index, 0);

        // Add the missing block
        setup.add_transactions(&[(1, 0)]);

        // The second attempt should succeed
        let (committed, missing) = commit_solidifier.try_get_solid_sub_dags(&[]);
        assert_eq!(committed.len(), 1);
        assert!(missing.is_empty());
        assert!(commit_solidifier.pending_subdags.is_empty());
        assert_eq!(commit_solidifier.last_solid_committed_index, 1);
    }

    #[tokio::test]
    async fn test_multiple_subdags_in_order() {
        let setup = TestSetup::new(4, &[]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let subdag1 = pending_subdag(1, setup.transaction_refs_of_round(1));
        let subdag2 = pending_subdag(2, setup.transaction_refs_of_round(2));

        let (committed, missing) = commit_solidifier.try_get_solid_sub_dags(&[subdag1, subdag2]);
        assert_eq!(committed.len(), 2);
        assert!(missing.is_empty());
        assert!(commit_solidifier.pending_subdags.is_empty());
        assert_eq!(commit_solidifier.last_solid_committed_index, 2);
    }

    #[tokio::test]
    async fn test_out_of_order_subdags() {
        let setup = TestSetup::new(4, &[]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let subdag1 = pending_subdag(1, setup.transaction_refs_of_round(1));
        let subdag2 = pending_subdag(2, setup.transaction_refs_of_round(2));

        // Submit out of order
        let (committed, missing) = commit_solidifier.try_get_solid_sub_dags(&[subdag2, subdag1]);
        assert_eq!(committed.len(), 2);
        assert!(missing.is_empty());
        assert!(commit_solidifier.pending_subdags.is_empty());
        assert_eq!(commit_solidifier.last_solid_committed_index, 2);

        // The second call should be no-op
        let (committed, missing) = commit_solidifier.try_get_solid_sub_dags(&[]);
        assert!(committed.is_empty());
        assert!(missing.is_empty());
        assert!(commit_solidifier.pending_subdags.is_empty());
        assert_eq!(commit_solidifier.last_solid_committed_index, 2);
    }

    #[tokio::test]
    async fn test_empty_subdag_commit() {
        let setup = TestSetup::new(2, &[]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state);

        let (committed, missing) = commit_solidifier.try_get_solid_sub_dags(&[]);
        assert!(committed.is_empty());
        assert!(missing.is_empty());
        assert!(commit_solidifier.pending_subdags.is_empty());
        assert_eq!(commit_solidifier.last_solid_committed_index, 0);
    }

    #[tokio::test]
    async fn test_duplicate_subdag_commit() {
        let setup = TestSetup::new(3, &[]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let subdag1 = pending_subdag(1, setup.transaction_refs_of_round(1));

        let (committed, missing) =
            commit_solidifier.try_get_solid_sub_dags(&[subdag1.clone(), subdag1]);
        assert_eq!(committed.len(), 1);
        assert!(missing.is_empty());
        assert!(commit_solidifier.pending_subdags.is_empty());
        assert_eq!(commit_solidifier.last_solid_committed_index, 1);
    }

    #[tokio::test]
    async fn test_out_of_order_commit_calls() {
        let setup = TestSetup::new(4, &[]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let subdag1 = pending_subdag(1, setup.transaction_refs_of_round(1));
        let subdag2 = pending_subdag(2, setup.transaction_refs_of_round(2));

        // First submit subdag2 (index 2)
        let (committed, missing) =
            commit_solidifier.try_get_solid_sub_dags(std::slice::from_ref(&subdag2));
        assert!(committed.is_empty());
        assert!(missing.is_empty());
        assert!(commit_solidifier.pending_subdags.contains_key(&2));
        assert_eq!(commit_solidifier.last_solid_committed_index, 0);

        // Then submit subdag1 (index 1) - should commit both
        let (committed, missing) =
            commit_solidifier.try_get_solid_sub_dags(std::slice::from_ref(&subdag1));
        assert_eq!(committed.len(), 2);
        assert!(missing.is_empty());
        assert!(commit_solidifier.pending_subdags.is_empty());
        assert_eq!(commit_solidifier.last_solid_committed_index, 2);
    }

    #[tokio::test]
    async fn test_all_missing_refs_are_collected() {
        telemetry_subscribers::init_for_testing();

        // Without the transactions of the first blocks of rounds 1 and 2.
        let setup = TestSetup::new(4, &[(1, 0), (2, 0)]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let subdag1 = pending_subdag(1, vec![]);
        let subdag2 = pending_subdag(2, vec![setup.transaction_ref(1, 0)]);
        let subdag3 = pending_subdag(3, vec![setup.transaction_ref(2, 0)]);

        // Initial commit attempts
        let (committed, missing) =
            commit_solidifier.try_get_solid_sub_dags(std::slice::from_ref(&subdag3));
        assert!(committed.is_empty());
        assert_eq!(missing.len(), 1);
        assert_eq!(commit_solidifier.pending_subdags.len(), 1);

        let (committed, missing) =
            commit_solidifier.try_get_solid_sub_dags(std::slice::from_ref(&subdag2));
        assert!(committed.is_empty());
        assert_eq!(missing.len(), 1);
        assert_eq!(commit_solidifier.pending_subdags.len(), 2);

        let (committed, missing) =
            commit_solidifier.try_get_solid_sub_dags(std::slice::from_ref(&subdag1));
        assert!(missing.is_empty());
        assert_eq!(committed.len(), 1); // subdag1 can commit
        assert_eq!(committed[0].commit_ref, subdag1.commit_ref);
        assert_eq!(commit_solidifier.pending_subdags.len(), 2);

        // Add missing block from round 1
        setup.add_transactions(&[(1, 0)]);
        let (committed, _missing) = commit_solidifier.try_get_solid_sub_dags(&[]);
        assert_eq!(committed.len(), 1); // subdag2 commits
        assert_eq!(committed[0].commit_ref, subdag2.commit_ref);
        assert_eq!(commit_solidifier.last_solid_committed_index, 2);

        // Add missing block from round 2
        setup.add_transactions(&[(2, 0)]);
        let (committed, _missing) = commit_solidifier.try_get_solid_sub_dags(&[]);
        assert_eq!(committed.len(), 1); // subdag3 commits
        assert_eq!(committed[0].commit_ref, subdag3.commit_ref);
        assert_eq!(commit_solidifier.last_solid_committed_index, 3);
        assert!(commit_solidifier.pending_subdags.is_empty());
    }

    #[tokio::test]
    async fn test_duplicate_missing_refs_reported_once() {
        // Without the transactions of the first block of round 1.
        let setup = TestSetup::new(4, &[(1, 0)]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let missing_ref = setup.transaction_ref(1, 0);
        let present_ref = setup.transaction_ref(2, 0);

        // The missing ref is listed twice in one commit and again in the next.
        let subdag1 = pending_subdag(1, vec![]);
        let subdag2 = pending_subdag(2, vec![missing_ref, missing_ref]);
        let subdag3 = pending_subdag(3, vec![missing_ref, present_ref]);

        let (committed, missing) =
            commit_solidifier.try_get_solid_sub_dags(&[subdag1, subdag2, subdag3]);
        assert_eq!(committed.len(), 1);
        assert_eq!(missing, vec![missing_ref]);

        setup.add_transactions(&[(1, 0)]);

        let (committed, missing) = commit_solidifier.try_get_solid_sub_dags(&[]);
        assert_eq!(committed.len(), 2);
        assert!(missing.is_empty());
        assert_eq!(commit_solidifier.last_solid_committed_index, 3);
    }

    #[tokio::test]
    async fn test_gaps_in_subdags_sequence() {
        // Without the transactions of the first blocks of rounds 1 and 3.
        let setup = TestSetup::new(5, &[(1, 0), (3, 0)]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let subdag1 = pending_subdag(1, vec![]);
        let subdag2 = pending_subdag(2, vec![]);
        let subdag3 = pending_subdag(3, vec![setup.transaction_ref(1, 0)]);
        // Gap: missing index 4
        let subdag5 = pending_subdag(5, vec![setup.transaction_ref(3, 0)]);

        // Initial commit - should commit first two, buffer the rest
        let (committed, missing) =
            commit_solidifier.try_get_solid_sub_dags(&[subdag1, subdag2, subdag3, subdag5]);
        assert_eq!(committed.len(), 2);
        assert_eq!(missing.len(), 2);
        assert_eq!(commit_solidifier.pending_subdags.len(), 2);
        assert_eq!(commit_solidifier.last_solid_committed_index, 2);

        // Add missing transaction for subdag3
        setup.add_transactions(&[(1, 0)]);
        let (committed, _missing) = commit_solidifier.try_get_solid_sub_dags(&[]);
        assert_eq!(committed.len(), 1); // subdag3 commits
        assert_eq!(commit_solidifier.last_solid_committed_index, 3);

        // Add missing transaction for subdag5
        setup.add_transactions(&[(3, 0)]);
        let (committed, _missing) = commit_solidifier.try_get_solid_sub_dags(&[]);
        assert!(committed.is_empty()); // subdag5 can't commit due to a gap (missing index 4)
        assert_eq!(commit_solidifier.pending_subdags.len(), 1); // subdag5 still pending
        assert_eq!(commit_solidifier.last_solid_committed_index, 3); // Unchanged
    }

    #[tokio::test]
    async fn test_get_missing_transaction_data() {
        // Without the transactions of round 1 block 0 and round 2 block 1.
        let setup = TestSetup::new(4, &[(1, 0), (2, 1)]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        // Create subdags that reference the missing transactions
        let subdag1_committed_ref = setup.transaction_ref(1, 0);
        let subdag1 = pending_subdag(1, vec![subdag1_committed_ref]);
        let subdag2_committed_ref = setup.transaction_ref(2, 1);
        let subdag2 = pending_subdag(2, vec![subdag2_committed_ref]);

        // Add subdags to commit_solidifier
        commit_solidifier.try_get_solid_sub_dags(&[subdag1, subdag2]);

        // Get missing transactions
        let missing = commit_solidifier.get_missing_transaction_data();
        assert_eq!(missing.len(), 2);
        assert!(missing.contains(&subdag1_committed_ref));
        assert!(missing.contains(&subdag2_committed_ref));

        // Add one missing transaction
        setup.add_transactions(&[(1, 0)]);

        // Check missing transactions again
        let missing = commit_solidifier.get_missing_transaction_data();
        assert_eq!(missing.len(), 1);
        assert!(missing.contains(&subdag2_committed_ref));

        // Add the remaining missing transaction
        setup.add_transactions(&[(2, 1)]);

        // Should now have no missing transactions
        let missing = commit_solidifier.get_missing_transaction_data();
        assert!(missing.is_empty());
    }

    /// Removed commits are no longer requested; the ones above the index are
    /// output once their transactions arrive.
    #[tokio::test]
    async fn test_remove_pending_subdags_up_to() {
        let setup = TestSetup::new(4, &[(1, 0), (2, 0)]);
        let mut commit_solidifier = CommitSolidifier::new(setup.dag_state.clone());

        let dropped_ref = setup.transaction_ref(1, 0);
        let kept_ref = setup.transaction_ref(2, 0);

        let subdag1 = pending_subdag(1, vec![dropped_ref]);
        let subdag2 = pending_subdag(2, vec![]);
        let subdag3 = pending_subdag(3, vec![kept_ref]);

        let (committed, _missing) =
            commit_solidifier.try_get_solid_sub_dags(&[subdag1, subdag2, subdag3.clone()]);
        assert!(committed.is_empty());
        assert_eq!(commit_solidifier.pending_subdags.len(), 3);

        commit_solidifier.set_last_solid_committed_index(2);
        commit_solidifier.remove_pending_subdags_up_to(2);
        assert_eq!(
            commit_solidifier
                .pending_subdags
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![3]
        );
        assert_eq!(
            commit_solidifier.get_missing_transaction_data(),
            BTreeSet::from([kept_ref])
        );

        setup.add_transactions(&[(2, 0)]);
        let (committed, missing) = commit_solidifier.try_get_solid_sub_dags(&[]);
        assert!(missing.is_empty());
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].commit_ref, subdag3.commit_ref);
        assert_eq!(commit_solidifier.last_solid_committed_index, 3);
        assert!(commit_solidifier.pending_subdags.is_empty());
    }
}
