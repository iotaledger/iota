// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_types::ObjectId;
use iota_types::base_types::CommitRound;
use serde::{Deserialize, Serialize};

#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DeferralKey {
    // For transactions deferred until new randomness is available (whether delayd due to
    // DKG, or skipped commits).
    Randomness {
        deferred_from_round: CommitRound,
    },
    // ConsensusRound deferral key requires both the round to which the tx should be deferred (so
    // that we can efficiently load all txns that are now ready), and the round from which it
    // has been deferred (so that multiple rounds can efficiently defer to the same future
    // round).
    ConsensusRound {
        future_round: CommitRound,
        deferred_from_round: CommitRound,
    },
}

impl DeferralKey {
    pub fn new_for_randomness(deferred_from_round: CommitRound) -> Self {
        Self::Randomness {
            deferred_from_round,
        }
    }

    pub fn new_for_consensus_round(
        future_round: CommitRound,
        deferred_from_round: CommitRound,
    ) -> Self {
        Self::ConsensusRound {
            future_round,
            deferred_from_round,
        }
    }

    pub fn full_range_for_randomness() -> (Self, Self) {
        (
            Self::Randomness {
                deferred_from_round: 0,
            },
            Self::Randomness {
                deferred_from_round: u64::MAX,
            },
        )
    }

    // Returns a range of deferral keys that are deferred up to the given consensus
    // round.
    pub fn range_for_up_to_consensus_round(consensus_round: CommitRound) -> (Self, Self) {
        (
            Self::ConsensusRound {
                future_round: 0,
                deferred_from_round: 0,
            },
            Self::ConsensusRound {
                future_round: consensus_round.checked_add(1).unwrap(),
                deferred_from_round: 0,
            },
        )
    }

    pub fn deferred_from_round(&self) -> CommitRound {
        match self {
            Self::Randomness {
                deferred_from_round,
            } => *deferred_from_round,
            Self::ConsensusRound {
                deferred_from_round,
                ..
            } => *deferred_from_round,
        }
    }

    /// The same key with `deferred_from_round` replaced.
    pub fn with_deferred_from_round(self, deferred_from_round: CommitRound) -> Self {
        match self {
            Self::Randomness { .. } => Self::Randomness {
                deferred_from_round,
            },
            Self::ConsensusRound { future_round, .. } => Self::ConsensusRound {
                future_round,
                deferred_from_round,
            },
        }
    }
}

#[derive(Debug)]
pub enum DeferralReason {
    RandomnessNotReady,

    /// The transaction is deferred for congestion. It is cancelled once it
    /// has stayed deferred past the deferral limit.
    Congestion(CongestionReason),
}

/// Why a transaction is deferred for congestion.
#[derive(Debug)]
pub enum CongestionReason {
    /// Shared objects the transaction touches are congested.
    SharedObjectCongestion {
        /// The congested objects, never empty.
        congested_objects: Vec<ObjectId>,
    },

    /// The execution-worker pool is congested, and no single object is the
    /// cause.
    ExecutionWorkerCongestion,

    /// The transaction waits for the transaction named by its transaction
    /// dependency input. Such a deferral records no suggested gas price of
    /// its own.
    PendingTransactionDependency,
}

impl CongestionReason {
    /// The value of the `reason` label under which the consensus handler's
    /// metrics count this deferral, and a cancellation that follows from it.
    pub fn metric_label(&self) -> &'static str {
        match self {
            Self::SharedObjectCongestion { .. } => "shared_object_congestion",
            Self::ExecutionWorkerCongestion => "execution_worker_congestion",
            Self::PendingTransactionDependency => "transaction_dependency",
        }
    }
}

pub fn transaction_deferral_within_limit(
    deferral_key: &DeferralKey,
    max_deferral_rounds: u64,
) -> bool {
    if let DeferralKey::ConsensusRound {
        future_round,
        deferred_from_round,
    } = deferral_key
    {
        return (future_round - deferred_from_round) <= max_deferral_rounds;
    }

    // TODO: drop transactions at the end of the queue if the queue is too long.

    true
}

#[cfg(test)]
mod object_cost_tests {
    use typed_store::{
        DBMapUtils, Map,
        rocks::{DBMap, MetricConf},
    };

    use super::*;

    #[tokio::test]
    async fn test_deferral_key_sort_order() {
        use rand::prelude::*;

        #[derive(DBMapUtils)]
        struct TestDB {
            deferred_certs: DBMap<DeferralKey, ()>,
        }

        // get a tempdir
        let tmp_dir = iota_common::tempdir();

        let db = TestDB::open_tables_read_write(
            tmp_dir.path().to_owned(),
            MetricConf::new("test_db"),
            None,
            None,
        );

        for _ in 0..10000 {
            let future_round = rand::rng().random_range(0..u64::MAX);
            let current_round = rand::rng().random_range(0..u64::MAX);

            let key = DeferralKey::new_for_consensus_round(future_round, current_round);
            db.deferred_certs.insert(&key, &()).unwrap();
        }

        let mut previous_future_round = 0;
        for item in db.deferred_certs.safe_iter() {
            match item.unwrap().0 {
                DeferralKey::Randomness { .. } => (),
                DeferralKey::ConsensusRound { future_round, .. } => {
                    assert!(previous_future_round <= future_round);
                    previous_future_round = future_round;
                }
            }
        }
    }

    // Tests that fetching deferred transactions up to a given consensus rounds
    // works as expected.
    #[tokio::test]
    async fn test_fetching_deferred_txs() {
        use rand::prelude::*;

        #[derive(DBMapUtils)]
        struct TestDB {
            deferred_certs: DBMap<DeferralKey, ()>,
        }

        // get a tempdir
        let tmp_dir = iota_common::tempdir();

        let db = TestDB::open_tables_read_write(
            tmp_dir.path().to_owned(),
            MetricConf::new("test_db"),
            None,
            None,
        );

        // All future rounds are between 100 and 300.
        let min_future_round = 100;
        let max_future_round = 300;
        for _ in 0..10000 {
            let future_round = rand::rng().random_range(min_future_round..=max_future_round);
            let current_round = rand::rng().random_range(0..u64::MAX);

            db.deferred_certs
                .insert(
                    &DeferralKey::new_for_consensus_round(future_round, current_round),
                    &(),
                )
                .unwrap();
            // Add a randomness deferral txn to make sure that it won't show up when
            // fetching deferred consensus round txs.
            db.deferred_certs
                .insert(&DeferralKey::new_for_randomness(current_round), &())
                .unwrap();
        }

        // Fetch all deferred transactions up to consensus round 200.
        let (min, max) = DeferralKey::range_for_up_to_consensus_round(200);
        let mut previous_future_round = 0;
        let mut result_count = 0;
        for result in db
            .deferred_certs
            .safe_iter_with_bounds(Some(min), Some(max))
        {
            let (key, _) = result.unwrap();
            match key {
                DeferralKey::Randomness { .. } => {
                    panic!("Should not receive randomness deferral txn.")
                }
                DeferralKey::ConsensusRound { future_round, .. } => {
                    assert!(previous_future_round <= future_round);
                    previous_future_round = future_round;
                    assert!(future_round <= 200);
                    result_count += 1;
                }
            }
        }
        assert!(result_count > 0);
    }
}
