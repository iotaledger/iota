// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeMap, fmt::Display, time::Instant};

use iota_sdk_types::ConsensusCommitDigest;
use iota_types::messages_consensus::ConsensusTransaction;
use itertools::Itertools as _;

use crate::consensus_types::AuthorityIndex;
/// A list of tuples of:
/// (block origin authority index, all transactions contained in the block).
/// For each transaction, returns deserialized transaction and its serialized
/// size.
pub(crate) type ConsensusOutputTransactions =
    Vec<(AuthorityIndex, Vec<(ConsensusTransaction, usize)>)>;

/// Per-authority misbehavior counts observed by consensus in a single commit.
/// A bridge type between Starfish's internal observation state and IOTA's
/// wire format: the trait impl on `starfish_core::CommittedSubDag` is
/// responsible for extracting the counts; `observations_from_consensus_output`
/// projects this struct onto whichever `MisbehaviorObservationsVN` is active
/// for the current protocol version.
///
/// Per-field empty `Vec`s mean "not wired yet" and are zero-filled by the
/// mapper. Today this struct is structurally identical to
/// `MisbehaviorObservationsV2`; the separation exists so consensus's
/// observation set and the wire schema can evolve independently.
#[derive(Debug, Default)]
pub struct ConsensusOutputMisbehaviorCounts {
    pub faulty_blocks_provable: Vec<u64>,
    pub faulty_blocks_unprovable: Vec<u64>,
    pub missing_proposals: Vec<u64>,
    pub equivocations: Vec<u64>,
    pub invalid_bundle_parts: Vec<u64>,
}

pub(crate) trait ConsensusOutputAPI: Display {
    fn reputation_score_sorted_desc(&self) -> Option<Vec<(AuthorityIndex, u64)>>;
    fn leader_round(&self) -> u64;
    fn leader_author_index(&self) -> AuthorityIndex;

    /// Returns epoch UNIX timestamp in milliseconds
    fn commit_timestamp_ms(&self) -> u64;

    /// Returns a unique global index for each committed sub-dag.
    fn commit_sub_dag_index(&self) -> u64;

    /// Returns all transactions in the commit.
    fn transactions(&self) -> ConsensusOutputTransactions;

    /// Returns the digest of consensus output.
    fn consensus_digest(&self) -> ConsensusCommitDigest;

    fn number_of_headers_in_commit_by_authority(&self) -> Vec<(AuthorityIndex, u64)>;

    /// The distinct (author, round) pairs of the headers committed in this
    /// commit, ordered by author and then by round.
    fn committed_header_rounds(&self) -> Vec<(AuthorityIndex, u64)>;

    /// When this node committed the sub-dag; `None` if it was rebuilt from
    /// storage or received through fast sync.
    fn committed_at(&self) -> Option<Instant>;

    /// Per-authority misbehavior counts observed in this commit. The default
    /// impl returns the all-empty struct so unwired implementations get
    /// correct behavior for free; the mapper zero-fills empty fields.
    fn misbehavior_counts(&self) -> ConsensusOutputMisbehaviorCounts {
        ConsensusOutputMisbehaviorCounts::default()
    }
}
impl ConsensusOutputAPI for starfish_core::CommittedSubDag {
    fn committed_at(&self) -> Option<Instant> {
        self.committed_at
    }

    fn reputation_score_sorted_desc(&self) -> Option<Vec<(AuthorityIndex, u64)>> {
        if !self.reputation_scores_desc.is_empty() {
            Some(
                self.reputation_scores_desc
                    .iter()
                    .map(|(id, score)| (id.value() as AuthorityIndex, *score))
                    .collect(),
            )
        } else {
            None
        }
    }

    fn leader_round(&self) -> u64 {
        self.leader.round as u64
    }

    fn leader_author_index(&self) -> AuthorityIndex {
        self.leader.author.value() as AuthorityIndex
    }

    fn commit_timestamp_ms(&self) -> u64 {
        self.timestamp_ms
    }

    fn commit_sub_dag_index(&self) -> u64 {
        self.commit_ref.index.into()
    }

    fn transactions(&self) -> ConsensusOutputTransactions {
        self.transactions
            .iter()
            .map(|vt| {
                let round = vt.round() as u64;
                let author = vt.author().value() as AuthorityIndex;

                let transactions: Vec<_> = vt
                    .transactions()
                    .iter()
                    .flat_map(|tx| {
                        let transaction = bcs::from_bytes::<ConsensusTransaction>(tx.data());
                        match transaction {
                            Ok(transaction) => Some((transaction, tx.data().len())),
                            Err(err) => {
                                tracing::error!(
                                    "Failed to deserialize sequenced consensus transaction \
                                     (this should not happen) {err} from {author} at {round}"
                                );
                                None
                            }
                        }
                    })
                    .collect();

                (author, transactions)
            })
            .collect()
    }

    fn consensus_digest(&self) -> ConsensusCommitDigest {
        // Ensure wire layout matches.
        static_assertions::assert_eq_size!(ConsensusCommitDigest, starfish_core::CommitDigest);
        ConsensusCommitDigest::new(self.commit_ref.digest.into_inner())
    }

    fn number_of_headers_in_commit_by_authority(&self) -> Vec<(AuthorityIndex, u64)> {
        let mut num_of_committed_headers = BTreeMap::new();
        self.base
            .committed_header_refs
            .iter()
            .for_each(|block_ref| {
                let author_index = block_ref.author.value() as AuthorityIndex;
                *num_of_committed_headers.entry(author_index).or_insert(0) += 1;
            });
        num_of_committed_headers.into_iter().collect()
    }

    fn committed_header_rounds(&self) -> Vec<(AuthorityIndex, u64)> {
        let mut rounds: Vec<_> = self
            .base
            .committed_header_refs
            .iter()
            .map(|block_ref| {
                (
                    block_ref.author.value() as AuthorityIndex,
                    block_ref.round as u64,
                )
            })
            .collect();
        rounds.sort_unstable();
        rounds.dedup();
        rounds
    }

    fn misbehavior_counts(&self) -> ConsensusOutputMisbehaviorCounts {
        let (
            faulty_blocks_provable,
            faulty_blocks_unprovable,
            missing_proposals,
            equivocations,
            invalid_bundle_parts,
        ) = self
            .misbehavior_counts
            .iter()
            .map(|counts| match counts {
                starfish_core::MisbehaviorCounts::V1(v1) => (
                    v1.faulty_blocks_provable,
                    v1.faulty_blocks_unprovable,
                    v1.missing_proposals,
                    v1.equivocations,
                    0,
                ),
                starfish_core::MisbehaviorCounts::V2(v2) => (
                    v2.faulty_blocks_provable,
                    v2.faulty_blocks_unprovable,
                    v2.missing_proposals,
                    v2.equivocations,
                    v2.invalid_bundle_parts,
                ),
            })
            .multiunzip();
        ConsensusOutputMisbehaviorCounts {
            faulty_blocks_provable,
            faulty_blocks_unprovable,
            missing_proposals,
            equivocations,
            invalid_bundle_parts,
        }
    }
}

#[cfg(test)]
mod tests {
    use starfish_core::{
        BlockRef, CommitDigest, CommitRef, CommittedSubDag, MisbehaviorCounts, MisbehaviorCountsV1,
        MisbehaviorCountsV2, TestBlockHeader, VerifiedBlockHeader,
    };

    use super::*;

    #[test]
    fn test_misbehavior_counts_transposes_per_authority_to_per_field_vecs() {
        let counts = vec![
            // A V1 entry maps with the bundle-part counter zero-filled.
            MisbehaviorCounts::V1(MisbehaviorCountsV1 {
                faulty_blocks_provable: 1,
                faulty_blocks_unprovable: 2,
                missing_proposals: 3,
                equivocations: 4,
            }),
            MisbehaviorCounts::V2(MisbehaviorCountsV2 {
                faulty_blocks_provable: 10,
                faulty_blocks_unprovable: 20,
                missing_proposals: 30,
                equivocations: 40,
                invalid_bundle_parts: 50,
            }),
            MisbehaviorCounts::default(),
        ];

        let subdag = CommittedSubDag::new(
            BlockRef::MIN,
            Vec::<VerifiedBlockHeader>::new(),
            vec![],
            vec![],
            0,
            CommitRef::new(1, CommitDigest::MIN),
            vec![],
            counts,
        );

        let out = subdag.misbehavior_counts();
        assert_eq!(out.faulty_blocks_provable, vec![1, 10, 0]);
        assert_eq!(out.faulty_blocks_unprovable, vec![2, 20, 0]);
        assert_eq!(out.missing_proposals, vec![3, 30, 0]);
        assert_eq!(out.equivocations, vec![4, 40, 0]);
        assert_eq!(out.invalid_bundle_parts, vec![0, 50, 0]);
    }

    #[test]
    fn test_misbehavior_counts_empty_snapshot_produces_empty_vecs() {
        let subdag = CommittedSubDag::new(
            BlockRef::MIN,
            Vec::<VerifiedBlockHeader>::new(),
            vec![],
            vec![],
            0,
            CommitRef::new(1, CommitDigest::MIN),
            vec![],
            vec![],
        );
        let out = subdag.misbehavior_counts();
        assert!(out.faulty_blocks_provable.is_empty());
        assert!(out.faulty_blocks_unprovable.is_empty());
        assert!(out.missing_proposals.is_empty());
        assert!(out.equivocations.is_empty());
        assert!(out.invalid_bundle_parts.is_empty());
    }

    /// The rounds come from the header references, not the header bodies,
    /// which recovery and fast sync leave empty.
    #[test]
    fn committed_header_rounds_are_sorted_and_deduplicated() {
        // (round, author, timestamp): headers that differ only in their
        // timestamp are two headers of one author at one round.
        let header_refs = [(7, 2, 1), (3, 2, 0), (5, 0, 0), (7, 2, 2)]
            .into_iter()
            .map(|(round, author, timestamp_ms)| {
                VerifiedBlockHeader::new_for_test(
                    TestBlockHeader::new(round, author)
                        .set_timestamp_ms(timestamp_ms)
                        .build(),
                )
                .reference()
            })
            .collect();
        let subdag = CommittedSubDag::new(
            BlockRef::MIN,
            Vec::<VerifiedBlockHeader>::new(),
            header_refs,
            vec![],
            0,
            CommitRef::new(1, CommitDigest::MIN),
            vec![],
            vec![],
        );
        assert_eq!(
            subdag.committed_header_rounds(),
            vec![(0, 5), (2, 3), (2, 7)]
        );
    }
}
