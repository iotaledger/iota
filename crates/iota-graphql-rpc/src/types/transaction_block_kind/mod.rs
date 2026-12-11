// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use async_graphql::*;
use iota_sdk_types::{TransactionDenyRulesUpdateV2Kind, TransactionKind as NativeTransactionKind};

use self::{
    claim_account::ClaimAccountTransaction,
    consensus_commit_prologue::ConsensusCommitPrologueTransaction, genesis::GenesisTransaction,
    randomness_state_update::RandomnessStateUpdateTransaction,
    transaction_deny_rules_update::TransactionDenyRulesUpdateTransaction,
    transaction_deny_rules_update_v2::TransactionDenyRulesUpdateV2Transaction,
};
use crate::{
    error::Error,
    types::transaction_block_kind::{
        end_of_epoch::EndOfEpochTransaction, programmable::ProgrammableTransactionBlock,
    },
};

pub(crate) mod claim_account;
pub(crate) mod consensus_commit_prologue;
pub(crate) mod end_of_epoch;
pub(crate) mod genesis;
pub(crate) mod programmable;
pub(crate) mod randomness_state_update;
pub(crate) mod transaction_deny_rules_update;
pub(crate) mod transaction_deny_rules_update_v2;

/// The kind of transaction block: a programmable transaction, a claim of the
/// sender's address as an account object, or a system transaction.
#[derive(Union, PartialEq, Clone, Eq)]
pub(crate) enum TransactionBlockKind {
    ConsensusCommitPrologue(ConsensusCommitPrologueTransaction),
    Genesis(GenesisTransaction),
    Programmable(ProgrammableTransactionBlock),
    Randomness(RandomnessStateUpdateTransaction),
    TransactionDenyRulesUpdate(TransactionDenyRulesUpdateTransaction),
    EndOfEpoch(EndOfEpochTransaction),
    ClaimAccount(ClaimAccountTransaction),
    TransactionDenyRulesUpdateV2(TransactionDenyRulesUpdateV2Transaction),
}

impl TransactionBlockKind {
    pub(crate) fn try_from(
        kind: NativeTransactionKind,
        checkpoint_viewed_at: u64,
    ) -> Result<Self, Error> {
        use NativeTransactionKind as K;
        use TransactionBlockKind as T;

        match kind {
            K::Programmable(pt) => Ok(T::Programmable(ProgrammableTransactionBlock {
                native: pt,
                checkpoint_viewed_at,
            })),
            K::Genesis(g) => Ok(T::Genesis(GenesisTransaction {
                native: g,
                checkpoint_viewed_at,
            })),
            K::ConsensusCommitPrologueV1(ccp) => Ok(T::ConsensusCommitPrologue(
                ConsensusCommitPrologueTransaction {
                    native: ccp,
                    checkpoint_viewed_at,
                },
            )),
            #[allow(deprecated)]
            K::AuthenticatorStateUpdateV1Deprecated => {
                // Deprecated: Authenticator state (JWK) is deprecated and
                // was never enabled. These transaction kinds are retained
                // only for BCS enum variant compatibility.
                Err(Error::UnsupportedFeature(
                    "AuthenticatorStateUpdateV1 transactions are deprecated and were never created on IOTA".to_string(),
                ))
            }
            K::EndOfEpoch(eoe) => Ok(T::EndOfEpoch(EndOfEpochTransaction {
                native: eoe,
                checkpoint_viewed_at,
            })),
            K::RandomnessStateUpdate(rsu) => Ok(T::Randomness(RandomnessStateUpdateTransaction {
                native: rsu,
                checkpoint_viewed_at,
            })),
            K::TransactionDenyRulesUpdate(update) => Ok(T::TransactionDenyRulesUpdate(
                TransactionDenyRulesUpdateTransaction {
                    native: update,
                    checkpoint_viewed_at,
                },
            )),
            K::ClaimAccount(claim) => {
                Ok(T::ClaimAccount(ClaimAccountTransaction { native: claim }))
            }
            K::TransactionDenyRulesUpdateV2(TransactionDenyRulesUpdateV2Kind::V2(update)) => Ok(
                T::TransactionDenyRulesUpdateV2(TransactionDenyRulesUpdateV2Transaction {
                    native: *update,
                    checkpoint_viewed_at,
                }),
            ),
            _ => Err(Error::Internal(
                "unknown TransactionKind variant".to_string(),
            )),
        }
    }
}
