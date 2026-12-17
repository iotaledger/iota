// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Post-consensus validation and owned-object conflict resolution for
//! `UserTransactionV1` transactions.
//!
//! This module merges two formerly separate pipeline stages into a single pass:
//!
//! 1. **Semantic validation** — deduplication, already-executed check, structural validity,
//!    attestation checks, and deny checks (deny lists, gas, ownership, coin deny list, Move
//!    authenticator).
//! 2. **Owned-object conflict resolution** (white-flag) — three-tier lock check and lock
//!    acquisition.
//!
//! Processing both in one loop avoids iterating over every transaction twice.
//! A transaction that can't acquire its object locks is dropped before the
//! expensive validation. With more than one reader its inputs may have been
//! read ahead of the loop, and that result is then left unused.
//!
//! # Per-transaction order within the loop
//!
//! 1. Non-`UserTransactionV1` — pass through unchanged.
//! 2. Dedup by `ConsensusTransactionKey` — silent drop. A later copy of a user transaction with
//!    other signatures or another attestation is validated when every earlier copy was dropped for
//!    a reason that may come from its own signatures or attestation (see
//!    `drop_may_come_from_signatures`).
//! 3. Saved decisions, already-executed and deferred transactions:
//!    - Replayed commit: a commit replayed after a restart repeats the decisions saved on its first
//!      run. A saved drop is repeated without checks. Once the switch to executing synced
//!      checkpoints after commit `L` is saved, a commit at or below `L` repeats a saved keep
//!      without checks and takes no locks for it. Otherwise a saved keep is validated again unless
//!      the transaction has executed or was deferred at an earlier commit.
//!    - Already executed (typically by state sync): the transaction is **retained** as a
//!      committee-agreed winner, not dropped: dropping it would make this validator's checkpoints
//!      differ from those of the other validators. It registers the locks its own effects report
//!      and skips re-validation. This applies only if the first run of this commit saved a keep for
//!      it; otherwise it goes through the checks below like any other transaction, unless it was
//!      deferred.
//!    - Deferred at an earlier commit: the transaction is kept without checks and takes no new
//!      locks. It was validated at the commit that kept it and still holds the locks it took there.
//! 4. `validity_check()` — drop with error.
//! 5. Attestation checks (attested transactions only): the attestor is the block author, the
//!    attested units are within bounds, the attestor is not cut off as of the horizon, the gas
//!    price and budget are within bounds, and the recorded versions fit the shared objects the
//!    transaction names — drop with error. The attestation is the copy's own, so a later copy of
//!    the digest is validated.
//! 6. Three-tier lock conflict check (local HashMap → quarantine → DB) — drop with error, except a
//!    lock held by the same transaction, which is exempt. Cheap; performed before expensive checks.
//!    A `ClaimAccount` also looks up the lock on the address it claims (see `claim_lock_lookup`); a
//!    lock held by another claim drops it with `AccountAlreadyExplicit`, or with
//!    `AccountClaimPending` while that claim's outcome is not known at the horizon. An address with
//!    as many failed claims in the epoch as it can have drops it with `TooManyFailedAccountClaims`.
//!    Every address that signs with a plain signature is looked up the same way; a held lock drops
//!    the copy with `PlainSignatureForExplicitAccount`, or with `AccountClaimPending` while the
//!    claim's outcome is not known at the horizon. An address with that many failed claims is not
//!    claimed, so its plain signature is accepted.
//! 7. Transaction dependency (transactions with a dependency input only): decided from consensus
//!    state, see `dependency_verdict` — drop with error when the dependency failed or is not
//!    sequenced yet. A dependency whose outcome is not known yet keeps the transaction: it is
//!    deferred at sequencing until the dependency is a root, and the execution scheduler then runs
//!    it only after the dependency's effects are here.
//! 8. The commit's limit on input objects validated
//!    (`pcool_max_input_objects_validated_per_commit`) — a transaction whose declared inputs do not
//!    fit in what is left of it is dropped with a retriable error, and the loop goes on. The count
//!    depends only on the commit's transactions and the checks before it, so every validator drops
//!    the same ones. The count includes the inputs of the copy's Move authenticators, which another
//!    copy of the digest need not carry, so the drop of a copy with one is saved as
//!    `DroppedCopyOverInputLimit` and leaves the digest open for a later copy. `ReadAhead` counts
//!    the transactions it picks against the same limit, so a commit reads at most twice the limit.
//!    A replayed commit repeats these drops as saved and counts nothing.
//! 9. `handle_transaction_validation_checks_at_commit()` — drop with error. An attested transaction
//!    runs the input checks execution runs, gas included, and the checks on receiving objects; the
//!    publish verifier stays at execution. Only reached when all locks are free. Its result may
//!    have been computed ahead of the loop, see `ReadAhead`.
//! 10. All passed — acquire locks in the local tracking map, keep transaction.
//!
//! Non-`UserTransactionV1` transactions pass through unchanged.
//!
//! # Which references get locked
//!
//! Step 6 probes every `ImmOrOwnedMoveObject` reference, but only genuinely
//! owned references are locked — an immutable input never takes a new
//! version, so its lock would hold until the epoch ends. Step 10 filters via
//! the loaded objects, step 3 via the executed transaction's effects. A kept
//! `ClaimAccount` also locks the address it claims, in step 10 and in step 3
//! alike, whether its execution succeeded or not.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    num::NonZeroUsize,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use iota_common::fatal;
use iota_macros::fail_point;
use iota_metrics::monitored_scope;
use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{
    Address, DenyRuleSet, ObjectDigest, ObjectId, ObjectReference, SenderSignedTransaction,
    Transaction, TransactionDigest, TransactionKind, UserSignature, Version,
};
use iota_transaction_checks::VerifierLimitsSource;
use iota_types::{
    attestation::Attestation,
    deny_rule_governance::DenyRuleConfig,
    effects::TransactionEffectsAPI,
    error::{IotaError, IotaResult, UserInputError},
    gas::check_gas_bounds,
    move_authenticator::MoveAuthenticatorExt,
    transaction::{
        InputObjectKind, SenderSignedTransactionAPI, TransactionAPI, TransactionEnvelope,
        VerifiedTransaction,
    },
};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};
use typed_store::Map;

use crate::{
    attestation_checks::{check_attested_shared_object_versions, check_attested_units},
    authority::{
        AuthorityState,
        authority_per_epoch_store::{
            AuthorityPerEpochStore, LockDetails, PreviouslyDeferredTransactions,
            handler_object_state::CommitIndex,
        },
    },
    consensus_handler::{
        SequencedConsensusTransactionKey, SequencedConsensusTransactionKind,
        VerifiedSequencedConsensusTransaction,
    },
    consensus_types::AuthorityIndex,
    post_consensus_input_reader::{
        ValidationAtCommit,
        reader::{CommitIndexedReader, horizon},
    },
};

/// The post-consensus validation decision for one transaction at one
/// consensus commit.
///
/// Saved in the epoch tables, so its encoding must stay readable by other
/// binaries within the epoch: variants carry no data and new ones go at the
/// end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PostConsensusDecision {
    /// The transaction stayed in the commit.
    Kept,
    /// The transaction was dropped.
    Dropped,
    /// The transaction was dropped because an input is not visible at the
    /// commit's [horizon](crate::post_consensus_input_reader::reader::horizon)
    /// yet, or because the outcome of a claim that holds the lock on one of
    /// its addresses is not known there yet. The digest can be kept when
    /// sequenced again, so the drop is not its final status.
    DroppedInputNotVisibleYet,
    /// The copy of the transaction validated last was dropped for a reason
    /// that may come from its own signatures, which other copies of the
    /// digest do not share. Another copy can be kept when sequenced, so the
    /// drop is not the final status of the digest.
    DroppedCopy,
    /// Like [`Self::DroppedCopy`], for an input not visible at the horizon
    /// yet or a claim whose outcome is not known there yet: this copy can
    /// also be kept when sequenced again.
    DroppedCopyInputNotVisibleYet,
    /// The transaction was dropped because its declared inputs did not fit in
    /// what was left of the commit's limit on input objects validated. The
    /// digest can be kept when sequenced again, so the drop is not its final
    /// status.
    DroppedOverInputLimit,
    /// Like [`Self::DroppedOverInputLimit`], for a copy whose count includes
    /// the inputs of its own Move authenticators: another copy can be kept
    /// when sequenced, and so can this one when sequenced again.
    DroppedCopyOverInputLimit,
}

/// Retry-after hint of a transaction dropped at the limit on input objects
/// validated per commit. The next commit starts a new count.
const OVER_INPUT_LIMIT_RETRY_AFTER_SECS: u64 = 1;

/// Counts the input objects of the transactions that a commit validates
/// against [`ProtocolConfig::pcool_max_input_objects_validated_per_commit`].
struct InputLimit {
    limit: Option<u64>,
    counted: u64,
}

impl InputLimit {
    /// A count for one commit. A replayed commit repeats its saved decisions,
    /// the drops at the limit among them, so it has no limit of its own.
    fn new(protocol_config: &ProtocolConfig, replayed: bool) -> Self {
        Self {
            limit: if replayed {
                None
            } else {
                protocol_config.pcool_max_input_objects_validated_per_commit_as_option()
            },
            counted: 0,
        }
    }

    /// Counts `declared` input objects if they fit in what is left of the
    /// limit, and returns whether they did.
    fn try_count(&mut self, declared: u64) -> bool {
        let counted = self.counted.saturating_add(declared);
        if self.limit.is_some_and(|limit| counted > limit) {
            return false;
        }
        self.counted = counted;
        true
    }
}

/// The number of input objects `transaction` declares: its inputs, the
/// objects it receives, and for each Move authenticator its account, its
/// other inputs, the objects it receives and, where the protocol config makes
/// them inputs, the packages its type arguments name. An object named more
/// than once counts each time.
fn declared_input_objects(
    transaction: &SenderSignedTransaction,
    protocol_config: &ProtocolConfig,
) -> u64 {
    let data = transaction.transaction();
    let type_arg_packages = protocol_config.move_authenticator_type_arg_packages_as_inputs();
    let of_authenticators: usize = transaction
        .move_authenticators()
        .into_iter()
        .map(|authenticator| {
            authenticator.input_objects(type_arg_packages).len()
                + authenticator.receiving_objects().len()
        })
        .sum();
    // Check #4 has listed the inputs, so this does not fail for a transaction
    // that is counted.
    let declared = data.input_objects().map_or(0, |inputs| inputs.len())
        + data.receiving_objects().len()
        + of_authenticators;
    u64::try_from(declared).unwrap_or(u64::MAX)
}

/// A post-consensus validation decision as saved, so a replay of the commit
/// after a restart reaches the same decision.
///
/// The error of a drop is kept as BCS bytes and decoded on its own, so a
/// binary that encodes `IotaError` differently still reads the decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedPostConsensusDecision {
    pub(crate) decision: PostConsensusDecision,
    /// The BCS bytes of the drop's error; empty for a keep.
    pub(crate) error: Vec<u8>,
}

impl SavedPostConsensusDecision {
    pub(crate) fn kept() -> Self {
        Self {
            decision: PostConsensusDecision::Kept,
            error: Vec::new(),
        }
    }

    pub(crate) fn dropped(decision: PostConsensusDecision, error: &IotaError) -> Self {
        Self {
            decision,
            error: bcs::to_bytes(error).expect("an IotaError should encode to BCS"),
        }
    }

    /// The error of a saved drop, or `IotaError::Unknown` if this binary
    /// cannot decode it.
    pub(crate) fn error(&self) -> IotaError {
        bcs::from_bytes(&self.error).unwrap_or_else(|e| {
            IotaError::Unknown(format!(
                "the saved error of a post-consensus drop cannot be decoded: {e}"
            ))
        })
    }
}

/// What tells one copy of a digest from another at a commit: its signatures
/// and, if attested, its attestation and block author, which the attestor
/// check reads.
type ValidatedCopy<'a> = (
    &'a [UserSignature],
    Option<(&'a Attestation, AuthorityIndex)>,
);

/// Validates `UserTransactionV1` transactions and resolves owned-object
/// conflicts in a single pass.
///
/// For each `UserTransactionV1`, in the order of `transactions`:
/// - Runs deduplication, structural validity, lock conflict check, and deny checks (deny list, gas,
///   ownership, coin deny list, Move authenticator).
/// - If all checks pass, acquires owned-object locks in a local tracking map; immutable inputs are
///   not locked, as an immutable input never takes a new version and its lock would hold until the
///   epoch ends.
/// - Drops the transaction (with an error) on any failure.
/// - An already-executed transaction is **retained** (not dropped): it registers the locks its
///   effects report and skips re-validation. Dropping it would make this validator's checkpoints
///   differ from those of the other validators.
/// - A transaction in `previously_deferred` is kept without checks and takes no new locks: the
///   locks it took at the commit that kept it stay in place.
///
/// `transactions` must list every transaction after the transaction it depends on when both are
/// in it, as `PostConsensusTxReorder::order_dependents_after_dependencies` leaves them, so a
/// dependency is decided before its dependent is validated.
///
/// Copies of one digest with other signatures can come from different authors in one commit. The
/// first copy is validated; a later one only while every earlier copy was dropped for a reason that
/// may come from its own signatures. The digest's decision is that of the last copy validated, and
/// only a kept copy stays in `transactions`.
///
/// Called only with the P-COOL flow on; the caller checks the flag.
///
/// The decision for every candidate is saved before returning, including keeps that the caller
/// then defers, and a commit replayed after a restart repeats the saved decisions; step 3 of the
/// module docs says which transactions are validated again. Panics if the saved decisions are
/// incomplete, the candidates differ from the saved ones, a saved keep is now dropped, or a
/// transaction dependency that is a root of the horizon or of an earlier commit has no effects.
/// Once the switch to executing synced checkpoints after commit `L` is saved, also panics for a
/// commit above `L`, or for a commit at or below `L` without saved decisions.
///
/// Non-`UserTransactionV1` transactions pass through unchanged.
///
/// # Arguments
///
/// * `authority_state` — Used for cache reads and deny checks.
/// * `epoch_store` — Current epoch store (protocol config, lock storage, governance deny rules).
/// * `commit_index` — The consensus commit being validated. Inputs are read as of this commit.
/// * `previously_deferred` — The transactions deferred at earlier commits and reloaded into
///   `transactions`, randomness-using ones included.
/// * `transactions` — All sequenced transactions for this consensus commit; modified in-place.
///
/// # Returns
///
/// `Ok((dropped, locks, all_user_tx_digests))` where:
/// - `dropped` — `(digest, error, decision)` for every semantically-invalid or lock-conflicting
///   transaction, where `decision` is never `Kept`. Silent drops (duplicates) are **not** included.
/// - `locks` — Owned-object locks acquired in this commit, to be stored in the consensus quarantine
///   so subsequent commits can see them.
/// - `all_user_tx_digests` — Every `UserTransactionV1` digest that passed dedup (both kept and
///   dropped), once each. Used by the caller to release pre-consensus soft locks.
pub async fn validate_and_resolve_conflicts(
    authority_state: &AuthorityState,
    epoch_store: &Arc<AuthorityPerEpochStore>,
    commit_index: CommitIndex,
    previously_deferred: &PreviouslyDeferredTransactions,
    transactions: &mut Vec<VerifiedSequencedConsensusTransaction>,
) -> IotaResult<(
    Vec<(TransactionDigest, IotaError, PostConsensusDecision)>,
    HashMap<ObjectReference, LockDetails>,
    Vec<TransactionDigest>,
)> {
    // Keys of the transactions other than user transactions seen so far.
    let mut seen_keys: HashSet<SequencedConsensusTransactionKey> = HashSet::new();
    // The copies of each digest validated at this commit, in consensus order.
    let mut validated_copies: HashMap<TransactionDigest, Vec<ValidatedCopy<'_>>> = HashMap::new();
    let mut decisions = CommitDecisions::default();
    // Every validated copy's digest, in consensus order: a digest appears once
    // per copy validated.
    let mut candidates = Vec::with_capacity(transactions.len());
    // Locks acquired within this commit. Populated for every transaction that
    // passes all checks; used by subsequent transactions' conflict checks.
    let mut current_commit_locks: HashMap<ObjectReference, LockDetails> = HashMap::new();
    // Index-parallel keep flags: true = keep, false = remove.
    let mut keep = vec![true; transactions.len()];
    // All UserTransactionV1 digests seen in this commit (both kept and dropped),
    // used by the caller to release pre-consensus soft locks.
    let mut all_user_tx_digests = Vec::with_capacity(transactions.len());

    // One deny-rule snapshot for the whole commit, so every transaction in it
    // is judged by the same set. This must be the consensus-derived set — local
    // config can differ between validators and would fork the post-consensus
    // decisions.
    let governance_deny_rules = epoch_store.get_active_transaction_deny_rules();
    let deny_config: &dyn DenyRuleConfig = governance_deny_rules.as_ref();

    // The decisions saved when this commit was first validated, present only
    // when it is replayed after a restart. A saved candidate list means every
    // candidate has a saved decision.
    let saved_candidates = epoch_store
        .tables()?
        .post_consensus_decision_candidates
        .get(&commit_index)?;
    // A node that switched to executing synced checkpoints after commit
    // `last` replays only the commits up to it after a restart. Synced
    // checkpoints have since written outputs without handler rows, which the
    // reader cannot place, so these commits repeat their saved decisions.
    let replaying_up_to_the_switch =
        match epoch_store.last_commit_before_synced_checkpoint_execution()? {
            Some(last) if commit_index > last => fatal!(
                "commit {commit_index} validated after the switch to synced checkpoints \
                 after commit {last}"
            ),
            Some(last) if saved_candidates.is_none() => fatal!(
                "commit {commit_index} has no saved decisions although the switch to synced \
                 checkpoints after commit {last} saved every decision up to it"
            ),
            Some(_) => true,
            None => false,
        };
    // How many copies of each digest the first run validated. The decision
    // of the last one is the digest's; the ones before it were dropped for
    // their own signatures.
    let mut saved_copies: HashMap<TransactionDigest, usize> = HashMap::new();
    for digest in saved_candidates.iter().flatten() {
        *saved_copies.entry(*digest).or_default() += 1;
    }
    let mut saved_decisions = HashMap::new();

    // One reader for the whole commit, so every transaction in it is read as
    // of the same commit index.
    let reader = Arc::new(CommitIndexedReader::new(
        authority_state.get_object_cache_reader().clone(),
        epoch_store.clone(),
        commit_index,
    ));
    // The attestors cut off as of this commit's horizon, read at the first
    // attested transaction.
    let mut attestors_cut_off: Option<BTreeSet<u8>> = None;
    // The input objects counted toward the limit of this commit. The count
    // depends only on the commit's transactions and the checks before it,
    // so every validator drops the same transactions at the limit.
    let protocol_config = epoch_store.protocol_config();
    let mut input_limit = InputLimit::new(protocol_config, saved_candidates.is_some());
    // The input objects declared by every copy that got as far as the limit.
    let mut declared_inputs: u64 = 0;

    // The results of Check #6 read ahead of the loop, by position in
    // `transactions`. A replayed commit reads nothing ahead: the inputs of
    // a transaction it repeats a saved decision for may have left the store.
    let readers = authority_state
        .config
        .post_consensus_validation_readers
        .map_or_else(default_validation_readers, NonZeroUsize::get);
    let mut read_ahead = if readers > 1 && saved_candidates.is_none() {
        let _scope = monitored_scope("PostConsensusValidation::ReadAhead");
        ReadAhead::new(
            epoch_store,
            commit_index,
            previously_deferred,
            transactions,
            &mut attestors_cut_off,
            InputLimit::new(protocol_config, false),
        )
        .run(
            authority_state,
            epoch_store,
            &reader,
            &governance_deny_rules,
            readers,
        )
        .await
    } else {
        HashMap::new()
    };
    let input_reads = &authority_state
        .metrics
        .consensus_handler_validation_input_reads;
    let _scope = monitored_scope("PostConsensusValidation::Decide");

    for (i, tx) in transactions.iter().enumerate() {
        // Only validate UserTransactionV1; pass everything else through
        // unchanged, once per key.
        let Some((transaction, attestation)) = (match &tx.0.transaction {
            SequencedConsensusTransactionKind::External(ext) => {
                ext.kind.as_user_transaction_with_attestation()
            }
            SequencedConsensusTransactionKind::System(_) => None,
        }) else {
            if !seen_keys.insert(tx.0.key()) {
                keep[i] = false;
            }
            continue;
        };

        let digest = *transaction.digest();
        let signatures = transaction.data().signatures();
        let claimed_address = claimed_address(transaction.data().transaction());

        // Check #0: Dedup by digest.
        // The same UserTransactionV1 may appear in DAG blocks from multiple
        // validators within the same consensus commit. Silent drop — not added
        // to `dropped`. A copy with other signatures or another attestation
        // is validated while no earlier copy has decided the digest. A copy
        // with the same signatures, attestation and, if attested, block
        // author as one already validated would get the same decision.
        let copy = (
            signatures,
            attestation.map(|attestation| (attestation, tx.0.certificate_author_index)),
        );
        let copies = validated_copies.entry(digest).or_default();
        if copies.is_empty() {
            all_user_tx_digests.push(digest);
        } else if decisions.is_decided(&digest) || copies.contains(&copy) {
            keep[i] = false;
            continue;
        }
        copies.push(copy);
        let copy_number = copies.len();
        candidates.push(digest);

        let saved = match &saved_candidates {
            Some(_) => {
                if copy_number < saved_copies.get(&digest).copied().unwrap_or_default() {
                    keep[i] = false;
                    continue;
                }
                match epoch_store.post_consensus_decision(commit_index, digest)? {
                    Some(saved) => Some(saved),
                    None => fatal!(
                        "commit {commit_index} has a saved candidate list but no saved \
                         validation decision for {digest:?}"
                    ),
                }
            }
            None => None,
        };
        let saved_decision = saved.as_ref().map(|saved| saved.decision);
        if let Some(decision) = saved_decision {
            saved_decisions.insert(digest, decision);
        }
        // A saved drop is replayed as is: the inputs it was decided on may
        // have changed since.
        if let Some(saved) = saved.filter(|saved| saved.decision != PostConsensusDecision::Kept) {
            decisions.decide(digest, saved.decision, Some(saved.error()));
            keep[i] = false;
            continue;
        }
        // Its locks are not registered: nothing in this epoch reads them, as
        // every transaction up to the switch repeats its saved decision and no
        // commit after it is validated.
        if replaying_up_to_the_switch && saved_decision == Some(PostConsensusDecision::Kept) {
            debug!(
                ?digest,
                "Repeating the saved keep up to the synced checkpoint switch"
            );
            decisions.decide(digest, PostConsensusDecision::Kept, None);
            continue;
        }
        // Validating it again could drop it, and the locks it took at the
        // commit that kept it would then stay until the epoch ends. Later
        // contenders find those locks in the quarantine or the lock table.
        if previously_deferred.contains_key(&digest) {
            debug!(
                ?digest,
                "Keeping a transaction deferred at an earlier commit without validating it again"
            );
            decisions.decide(digest, PostConsensusDecision::Kept, None);
            continue;
        }
        // Whether a drop of this copy may come from its own signatures, so a
        // later copy of the digest is validated.
        let from_signatures = |check: FailedCheck<'_>| {
            drop_may_come_from_signatures(transaction.data(), check, epoch_store.protocol_config())
        };

        // Check #1: Already executed (typically by state-sync before this node's
        // consensus handler reached the commit). It is a committee-agreed winner, so
        // keep it in the sequence to flow into checkpoint roots like on every other
        // validator (dropping it would make this validator's checkpoint differ from
        // those of the others). Register its owned-object locks so double-spend
        // siblings still lose, then skip re-validation (#2/#5);
        // the active scheduler's enqueue filter suppresses the re-execution.
        //
        // Effects alone do not show at which commit the transaction was kept,
        // so only a saved keep at this commit skips validation; its consumed
        // inputs may have left the live state by now. Without one, the
        // commit-indexed reader decides, as on every other validator.
        if saved_decision == Some(PostConsensusDecision::Kept)
            && authority_state
                .get_transaction_cache_reader()
                .try_is_tx_already_executed(&digest)?
        {
            // Byte-based, so safe even though the inputs are already consumed.
            let owned_inputs = filter_locked_inputs_by_effects(
                authority_state,
                &digest,
                extract_owned_input_objects(tx)?,
            )?;
            // A claim's lock is no input its effects consume, and it holds
            // whether the claim succeeded or not, so it comes from the
            // lookup the commit that kept the claim ran: a restarted
            // validator then holds the same lock as its peers.
            let claim_lock = match claimed_address {
                Some(address) => match claim_lock_lookup(
                    address,
                    &digest,
                    commit_index,
                    &current_commit_locks,
                    epoch_store,
                    authority_state,
                )? {
                    ClaimLockLookup::Free { reference } => Some(reference),
                    ClaimLockLookup::Pending { holder } | ClaimLockLookup::Held { holder } => {
                        fatal!(
                            "already-executed ClaimAccount {digest:?} of {address} has its \
                             address locked by a different claim {holder:?}"
                        )
                    }
                    ClaimLockLookup::TooManyFailedClaims { limit } => {
                        fatal!(
                            "already-executed ClaimAccount {digest:?} of {address} was kept \
                             after {limit} failed claims of its address, the most an address \
                             can have in an epoch"
                        )
                    }
                },
                None => None,
            };
            for obj_ref in owned_inputs.iter().chain(claim_lock.as_ref()) {
                // A winner cannot be out-locked: after the effects filter,
                // every reference here was consumed by this transaction, so a
                // lock held by a different tx is a consistency violation, not
                // a conflict. (Flag off, immutable references, which are not
                // consumed, stay in the set and weaken this invariant.)
                if let Some(other) =
                    find_existing_lock(obj_ref, &current_commit_locks, epoch_store)?
                {
                    if other != digest {
                        fatal!(
                            "already-executed transaction {:?} has owned input {:?} \
                             locked by a different transaction {:?}",
                            digest,
                            obj_ref,
                            other,
                        );
                    }
                }
                current_commit_locks.insert(*obj_ref, digest);
            }
            debug!(
                ?digest,
                num_owned_inputs = owned_inputs.len(),
                "Transaction already executed; retained as checkpoint root, skipping re-validation"
            );
            // keep[i] stays true so the transaction remains in the sequence.
            decisions.decide(digest, PostConsensusDecision::Kept, None);
            continue;
        }

        // Checks #2 to #4 read no store. `ReadAhead::new` picks the
        // transactions to read ahead with the same function.
        let owned_inputs = match checks_reading_no_store(
            epoch_store,
            commit_index,
            tx,
            transaction,
            attestation,
            &mut attestors_cut_off,
        ) {
            Ok(owned_inputs) => owned_inputs,
            Err((check, e)) => {
                if check == NoStoreCheck::AttestorCutOff {
                    // Every transaction in a cut-off attestor's blocks drops
                    // here: debug, not warn.
                    debug!(
                        ?digest,
                        commit_index,
                        error = ?e,
                        "attestor cut off for the rest of the epoch, dropping"
                    );
                    authority_state
                        .metrics
                        .consensus_handler_validation_attestor_cut_off_transactions
                        .inc();
                } else {
                    warn!(
                        ?digest,
                        commit_index,
                        attested = attestation.is_some(),
                        ?check,
                        error = ?e,
                        "user transaction failed a post-consensus check that reads no store, dropping"
                    );
                }
                let from_signatures = from_signatures(match check {
                    NoStoreCheck::Validity => FailedCheck::Validity(&e),
                    NoStoreCheck::Attestation | NoStoreCheck::AttestorCutOff => {
                        FailedCheck::Attestation
                    }
                    NoStoreCheck::GasBounds => FailedCheck::Data,
                    NoStoreCheck::OwnedInputs => FailedCheck::OwnedInputs,
                });
                decisions.drop_copy(digest, e, false, from_signatures);
                keep[i] = false;
                continue;
            }
        };

        // Check #5: Three-tier lock conflict check.
        // Cheap (HashMap + quarantine + DB lookups); performed before the
        // deny checks so a conflicting transaction is dropped without them.
        // Its inputs may have been read ahead all the same.
        //
        // Locks are keyed by full ObjectReference (id + version + digest), not just
        // ObjectID. Two transactions referencing the same object at different
        // versions will NOT conflict here — version freshness is checked in
        // Check #6, where the commit-indexed reader rejects an input whose
        // version is not live at the commit.
        //
        // Probing the raw set is safe though immutable inputs are never
        // locked: acquisition never inserts one, and the lock tables are
        // epoch-scoped while the protocol config is fixed per epoch, so no
        // tier can hold a stale immutable lock.
        //
        // Tier 1: Local HashMap (current commit).
        // Tier 2: Consensus quarantine (previous uncommitted commits).
        // Tier 3: Persistent DB (committed data).
        let mut conflict: Option<(ObjectReference, IotaError)> = None;
        for obj_ref in &owned_inputs {
            if let Some(locked_by) =
                find_existing_lock(obj_ref, &current_commit_locks, epoch_store)?
            {
                // A lock held by this same transaction is its own lock from an
                // earlier commit, not a conflict; Check #1 accepts one too.
                // Same-commit duplicates cannot slip through here, since Check #0
                // lets a later copy through only while no copy of the digest is
                // kept.
                if locked_by == digest {
                    continue;
                }

                debug!(
                    ?digest,
                    ?obj_ref,
                    ?locked_by,
                    "Transaction conflicts with existing owned-object lock, dropping"
                );
                conflict = Some((
                    *obj_ref,
                    IotaError::ObjectLockConflict {
                        obj_ref: *obj_ref,
                        pending_transaction: locked_by,
                    },
                ));
                break;
            }
        }
        if let Some((obj_ref, e)) = conflict {
            decisions.drop_copy(
                digest,
                e,
                false,
                from_signatures(FailedCheck::LockConflict(&obj_ref)),
            );
            keep[i] = false;
            continue;
        }
        // A claim of an address that another claim, kept earlier in this
        // epoch, holds the lock on, or that has as many failed claims in this
        // epoch as it can have. It follows from the transaction data alone,
        // so the drop holds for every copy. While the holder's outcome is not
        // known at the horizon, the drop is not final: the holder may still
        // fail and leave the address claimable.
        let mut claim_lock = None;
        if let Some(address) = claimed_address {
            // The error of a drop, and whether the drop is not final.
            let dropped = match claim_lock_lookup(
                address,
                &digest,
                commit_index,
                &current_commit_locks,
                epoch_store,
                authority_state,
            )? {
                ClaimLockLookup::Free { reference } => {
                    claim_lock = Some(reference);
                    None
                }
                ClaimLockLookup::Held { .. } => {
                    Some((UserInputError::AccountAlreadyExplicit { address }, false))
                }
                ClaimLockLookup::Pending { holder } => Some((
                    UserInputError::AccountClaimPending {
                        address,
                        pending_transaction: holder,
                    },
                    true,
                )),
                ClaimLockLookup::TooManyFailedClaims { limit } => Some((
                    UserInputError::TooManyFailedAccountClaims { address, limit },
                    false,
                )),
            };
            if let Some((error, not_final)) = dropped {
                debug!(
                    ?digest,
                    %address,
                    ?error,
                    "ClaimAccount of an address that cannot be claimed at this commit, dropping"
                );
                decisions.drop_copy(digest, error.into(), not_final, false);
                keep[i] = false;
                continue;
            }
        }
        // A plain signature for an address that a claim kept earlier in this
        // epoch made explicit. The drop comes from this copy's signatures: a
        // copy where the address signs with a Move authenticator can still be
        // kept.
        if epoch_store
            .protocol_config()
            .reject_plain_signatures_for_explicit_accounts()
        {
            // The error of a drop, and whether the drop is not final: a claim
            // whose outcome is not known at the horizon yet may still fail.
            let mut dropped = None;
            for address in plain_signed_addresses(transaction.data()) {
                match claim_lock_lookup(
                    address,
                    &digest,
                    commit_index,
                    &current_commit_locks,
                    epoch_store,
                    authority_state,
                )? {
                    // An address whose claims all failed is not claimed.
                    ClaimLockLookup::Free { .. } | ClaimLockLookup::TooManyFailedClaims { .. } => {}
                    ClaimLockLookup::Held { .. } => {
                        dropped = Some((
                            UserInputError::PlainSignatureForExplicitAccount { address },
                            false,
                        ));
                        break;
                    }
                    ClaimLockLookup::Pending { holder } => {
                        dropped = Some((
                            UserInputError::AccountClaimPending {
                                address,
                                pending_transaction: holder,
                            },
                            true,
                        ));
                        break;
                    }
                }
            }
            if let Some((error, not_final)) = dropped {
                debug!(
                    ?digest,
                    ?error,
                    "Plain signature for an address a kept claim holds the lock on, dropping"
                );
                decisions.drop_copy(
                    digest,
                    error.into(),
                    not_final,
                    from_signatures(FailedCheck::PlainSignature),
                );
                keep[i] = false;
                continue;
            }
        }

        // Check #5b: Transaction dependency. Decided from consensus state only
        // (see `dependency_verdict`), so every validator reaches the same
        // verdict. The dependency is part of the signed data, so every copy of
        // the digest shares the verdict.
        if let Some(dependency) = transaction.transaction().transaction_dependency() {
            match dependency_verdict(
                dependency,
                commit_index,
                &decisions,
                epoch_store,
                authority_state,
            )? {
                DependencyVerdict::Satisfied | DependencyVerdict::Pending => {}
                DependencyVerdict::Failed => {
                    warn!(
                        ?digest,
                        commit_index,
                        ?dependency,
                        "transaction dependency did not succeed, dropping"
                    );
                    decisions.drop_copy(
                        digest,
                        UserInputError::TransactionDependencyFailed { digest: dependency }.into(),
                        false,
                        from_signatures(FailedCheck::Data),
                    );
                    keep[i] = false;
                    continue;
                }
                DependencyVerdict::NotVisibleYet => {
                    warn!(
                        ?digest,
                        commit_index,
                        ?dependency,
                        "transaction dependency not sequenced at this commit yet, dropping"
                    );
                    decisions.drop_copy(
                        digest,
                        UserInputError::TransactionDependencyNotFound { digest: dependency }.into(),
                        true,
                        from_signatures(FailedCheck::Data),
                    );
                    keep[i] = false;
                    continue;
                }
            }
        }

        // The limit on the input objects validated per commit. Counted after
        // the lock and dependency checks, so a transaction they drop does not
        // use it up. A transaction that does not fit is dropped and the loop
        // goes on, so a smaller one after it can still be kept. A
        // resubmission can be kept at a later commit.
        let declared = declared_input_objects(transaction.data(), protocol_config);
        declared_inputs = declared_inputs.saturating_add(declared);
        if !input_limit.try_count(declared) {
            debug!(
                ?digest,
                commit_index,
                declared,
                counted = input_limit.counted,
                "Transaction does not fit in the commit's limit on input objects, dropping"
            );
            authority_state
                .metrics
                .consensus_handler_validation_over_input_limit_transactions
                .inc();
            decisions.drop_over_input_limit(
                digest,
                IotaError::ValidatorOverloadedRetryAfter {
                    retry_after_secs: OVER_INPUT_LIMIT_RETRY_AFTER_SECS,
                },
                from_signatures(FailedCheck::InputLimit),
            );
            keep[i] = false;
            continue;
        }

        // Check #6: Validation and deny checks. Only reached when all locks are
        // free. With one reader that skips the object loading for a
        // transaction the lock conflict check drops. With more, its inputs
        // were read ahead and the result is left unused.
        //
        // Safe to skip signature re-verification: the consensus block verifier
        // (`IotaTxValidator::validate_transactions`) already called
        // `verify_tx()` on every `UserTransactionV1` before accepting the
        // block. Re-verifying here would not add safety — if a quorum
        // committed a bad signature it indicates a protocol-level failure
        // (2f+1 Byzantine/buggy validators), not something we can recover from
        // by rejecting the transaction post-consensus. Doing so would also risk
        // diverging from other honest validators.
        //
        // The result depends only on this copy and the state as of the
        // horizon, never on the transactions before it in the commit, so one
        // read ahead of the loop is the one a read here would give.
        let checked = match read_ahead.remove(&i) {
            Some(checked) => {
                input_reads.with_label_values(&["ahead"]).inc();
                checked
            }
            None => {
                input_reads.with_label_values(&["inline"]).inc();
                authority_state.handle_transaction_validation_checks_at_commit(
                    &reader,
                    &VerifiedTransaction::new_from_verified((*transaction).clone()),
                    epoch_store,
                    deny_config,
                    VerifierLimitsSource::ProtocolConfig,
                    attestation.is_some(),
                )
            }
        };
        // The input the reader dropped or did not see, and whether it did
        // not see it.
        let mut input_verdict: Option<(InputObjectKind, bool)> = None;
        let mut denied_for_every_copy = false;
        // Inputs read as of the commit. A missing input is reported with
        // the error admission gives a missing input, which the transaction
        // and quorum drivers retry: it drops the transaction from this
        // commit only, the decision is saved as `Missing`, and a
        // resubmission can be kept at a later commit. A dropped input is
        // final for the digest, so it has its own error, which the drivers
        // do not retry (a drop that may come from the copy's signatures is
        // not sent to the waiters). The reason goes to the log. The Move
        // authenticator runs at execution instead. Here only whether each
        // account is one is checked, and its authenticator function field
        // is read for the deny check of its package, both as of the
        // horizon. The coin deny list is read as of the horizon too. An
        // attested transaction runs the input checks execution runs, gas
        // included, the checks on receiving objects and, with
        // `meter_packages_of_attested_transactions`, the publish verifier.
        let checked = checked.and_then(|verdict| {
            let verdicts = &authority_state
                .metrics
                .consensus_handler_validation_reader_verdicts;
            match verdict {
                ValidationAtCommit::Keep(owned) => {
                    verdicts.with_label_values(&["keep", "none"]).inc();
                    Ok(owned)
                }
                ValidationAtCommit::Drop(kind, reason) => {
                    verdicts
                        .with_label_values(&["drop", &format!("{:?}", reason.kind())])
                        .inc();
                    warn!(
                        ?digest,
                        commit_index,
                        ?kind,
                        ?reason,
                        "input dropped by the commit-indexed reader"
                    );
                    input_verdict = Some((kind, false));
                    Err(kind.not_available_at_commit_error().into())
                }
                ValidationAtCommit::Missing(kind, reason) => {
                    verdicts
                        .with_label_values(&["missing", &format!("{:?}", reason.kind())])
                        .inc();
                    warn!(
                        ?digest,
                        commit_index,
                        ?kind,
                        ?reason,
                        "input not visible at this commit"
                    );
                    input_verdict = Some((kind, true));
                    Err(kind.object_not_found_error().into())
                }
                ValidationAtCommit::AuthenticatorPackageDenied(error) => {
                    denied_for_every_copy = true;
                    Err(error)
                }
            }
        });
        let validated_owned_objects = match checked {
            Ok(owned) => owned,
            Err(e) => {
                if e.is_storage_or_epoch_error() {
                    return Err(e);
                }
                warn!(
                    ?digest,
                    commit_index,
                    error = ?e,
                    "UserTransactionV1 failed post-consensus deny checks, dropping"
                );
                let (missing, check) = match (&input_verdict, &e) {
                    (Some((kind, missing)), _) => (*missing, FailedCheck::Input(kind)),
                    (
                        None,
                        IotaError::UserInput {
                            error: UserInputError::AccountAlreadyExplicit { .. },
                        },
                    ) => (false, FailedCheck::Data),
                    (
                        None,
                        IotaError::UserInput {
                            error: UserInputError::PlainSignatureForExplicitAccount { .. },
                        },
                    ) => (false, FailedCheck::PlainSignature),
                    (None, _) if denied_for_every_copy => (false, FailedCheck::Data),
                    (None, _) => (false, FailedCheck::Other),
                };
                let from_signatures = from_signatures(check);
                decisions.drop_copy(digest, e, missing, from_signatures);
                keep[i] = false;
                continue;
            }
        };

        // All checks passed — acquire owned-object locks in local tracking.
        // The validated set comes from loaded objects, so unlike the
        // byte-derived `owned_inputs` it excludes immutable inputs, which must
        // never be locked (see the module docs). It is a subset of `owned_inputs`,
        // so every reference locked here was probed by Check #5 first. A
        // claim's lock was probed by the claim lock check that follows it.
        for obj_ref in validated_owned_objects.iter().chain(claim_lock.as_ref()) {
            current_commit_locks.insert(*obj_ref, digest);
        }
        // Log the acquired refs, not just their count, so the winner's locks
        // are attributable per (object_id, version).
        debug!(
            ?digest,
            num_owned_inputs = validated_owned_objects.len(),
            owned_inputs = ?validated_owned_objects,
            "Transaction passed post-consensus validation, acquired all object locks"
        );
        if attestation.is_some() {
            authority_state
                .metrics
                .consensus_handler_validation_attested_transactions
                .with_label_values(&["authority"])
                .inc();
        }
        decisions.decide(digest, PostConsensusDecision::Kept, None);
    }
    // A result the loop did not take belongs to a transaction it dropped
    // before Check #6. Its error, if any, is not this commit's.
    input_reads
        .with_label_values(&["unused"])
        .inc_by(read_ahead.len() as u64);
    // A replayed commit counts only the transactions it validates again.
    if saved_candidates.is_none() {
        authority_state
            .metrics
            .consensus_handler_validation_declared_inputs
            .observe(declared_inputs as f64);
    }

    let dropped: Vec<(TransactionDigest, IotaError, PostConsensusDecision)> = all_user_tx_digests
        .iter()
        .filter_map(|digest| match decisions.verdicts.get(digest) {
            Some((decision, Some(error))) => Some((*digest, error.clone(), *decision)),
            _ => None,
        })
        .collect();

    match &saved_candidates {
        Some(saved_candidates) => {
            if *saved_candidates != candidates {
                fatal!(
                    "validation candidates of commit {commit_index} differ from the saved \
                     ones: saved {saved_candidates:?}, now {candidates:?}"
                );
            }
            for digest in &all_user_tx_digests {
                let decision = decisions.verdicts.get(digest).map(|(decision, _)| decision);
                let saved = saved_decisions.get(digest);
                if saved != decision {
                    fatal!(
                        "validation decision for {digest:?} at commit {commit_index} \
                         differs from the saved one: saved {saved:?}, now {decision:?}"
                    );
                }
            }
        }
        None => {
            // Every copy's entry carries the digest's decision.
            let saved: Vec<_> = candidates
                .iter()
                .map(|digest| {
                    let saved = match decisions
                        .verdicts
                        .get(digest)
                        .expect("every validated copy decides its digest")
                    {
                        (decision, Some(error)) => {
                            SavedPostConsensusDecision::dropped(*decision, error)
                        }
                        (_, None) => SavedPostConsensusDecision::kept(),
                    };
                    (*digest, saved)
                })
                .collect();
            epoch_store.persist_post_consensus_decisions(commit_index, &saved)?;
            if !saved.is_empty() {
                fail_point!("crash-after-post-consensus-decisions");
            }
        }
    }

    if !dropped.is_empty() {
        warn!(
            num_dropped = dropped.len(),
            num_retained = transactions
                .iter()
                .enumerate()
                .filter(|(i, _)| keep[*i])
                .count(),
            "Post-consensus validation dropped transactions"
        );
    }

    // Remove invalid/duplicate/conflicting entries using the parallel keep
    // flags.
    let mut iter = keep.into_iter();
    transactions.retain(|_| iter.next().unwrap_or(true));

    Ok((dropped, current_commit_locks, all_user_tx_digests))
}

/// How many readers validate a commit when the node config sets no number.
fn default_validation_readers() -> usize {
    static READERS: OnceLock<usize> = OnceLock::new();
    *READERS.get_or_init(|| {
        // Not from the host's cores, so a seed replays the same on every
        // machine.
        if cfg!(msim) {
            4
        } else {
            validation_readers_for(
                std::thread::available_parallelism().map_or(1, NonZeroUsize::get),
            )
        }
    })
}

/// A third of `cores`, at least one and at most sixteen.
fn validation_readers_for(cores: usize) -> usize {
    (cores / 3).clamp(1, 16)
}

/// The transactions of a commit whose Check #6 runs ahead of the validation
/// loop. The readers take them one at a time.
struct ReadAhead {
    /// The position in the commit, the copy to check and whether it is
    /// attested.
    transactions: Vec<(usize, VerifiedTransaction, bool)>,
    /// The next of `transactions` no reader has taken.
    next: AtomicUsize,
}

impl ReadAhead {
    /// Picks the transactions the loop is expected to take to Check #6: the
    /// first copy of a digest that passes Checks #2 to #4, not deferred at an
    /// earlier commit. The loop still runs every check itself, so a
    /// transaction picked here that it drops earlier, as the loser of an
    /// owned input is, costs only the reads. `attestors_cut_off` is the
    /// loop's, filled here when an attested copy gets that far. `input_limit`
    /// counts the picked transactions, so no more input objects are read
    /// ahead than the commit may validate.
    fn new(
        epoch_store: &AuthorityPerEpochStore,
        commit_index: CommitIndex,
        previously_deferred: &PreviouslyDeferredTransactions,
        transactions: &[VerifiedSequencedConsensusTransaction],
        attestors_cut_off: &mut Option<BTreeSet<u8>>,
        mut input_limit: InputLimit,
    ) -> Self {
        let mut digests = HashSet::new();
        let mut picked = Vec::new();
        for (i, tx) in transactions.iter().enumerate() {
            let Some((transaction, attestation)) = (match &tx.0.transaction {
                SequencedConsensusTransactionKind::External(ext) => {
                    ext.kind.as_user_transaction_with_attestation()
                }
                SequencedConsensusTransactionKind::System(_) => None,
            }) else {
                continue;
            };
            let digest = *transaction.digest();
            if digests.contains(&digest) || previously_deferred.contains_key(&digest) {
                continue;
            }
            if checks_reading_no_store(
                epoch_store,
                commit_index,
                tx,
                transaction,
                attestation,
                attestors_cut_off,
            )
            .is_err()
            {
                continue;
            }
            // Only now, so a later copy is picked when this one failed.
            digests.insert(digest);
            if !input_limit.try_count(declared_input_objects(
                transaction.data(),
                epoch_store.protocol_config(),
            )) {
                continue;
            }
            picked.push((
                i,
                VerifiedTransaction::new_from_verified((*transaction).clone()),
                attestation.is_some(),
            ));
        }
        Self {
            transactions: picked,
            next: AtomicUsize::new(0),
        }
    }

    /// Runs Check #6 for the picked transactions on up to `readers` threads,
    /// this one included, and returns each result by the transaction's
    /// position in the commit. A transaction without a result is read by the
    /// loop.
    async fn run(
        self,
        authority_state: &AuthorityState,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        reader: &Arc<CommitIndexedReader>,
        deny_rules: &Arc<DenyRuleSet>,
        readers: usize,
    ) -> HashMap<usize, IotaResult<ValidationAtCommit>> {
        let this = Arc::new(self);
        let others: Vec<_> = (1..readers.min(this.transactions.len()))
            .map(|_| {
                let this = this.clone();
                let authority_state = authority_state.shared();
                let epoch_store = epoch_store.clone();
                let reader = reader.clone();
                let deny_rules = deny_rules.clone();
                let started = Arc::new(AtomicBool::new(false));
                let handle = tokio::task::spawn_blocking({
                    let started = started.clone();
                    move || {
                        // Set before the first transaction is taken.
                        started.store(true, Ordering::SeqCst);
                        this.read(&authority_state, &epoch_store, &reader, deny_rules.as_ref())
                    }
                });
                (started, handle)
            })
            .collect();
        let mut results: HashMap<_, _> = this
            .read(authority_state, epoch_store, reader, deny_rules.as_ref())
            .into_iter()
            .collect();
        // Every transaction is taken by now, so a reader that has not started
        // took none and would find none. Its handle completes only once a
        // thread of the blocking pool is free, so the commit does not await
        // it.
        for (started, other) in others {
            if !started.load(Ordering::SeqCst) {
                other.abort();
                continue;
            }
            match other.await {
                Ok(read) => results.extend(read),
                Err(error) => {
                    if let Ok(panic) = error.try_into_panic() {
                        std::panic::resume_unwind(panic);
                    }
                }
            }
        }
        results
    }

    /// Takes transactions until none is left and runs Check #6 for each.
    fn read(
        &self,
        authority_state: &AuthorityState,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        reader: &CommitIndexedReader,
        deny_config: &dyn DenyRuleConfig,
    ) -> Vec<(usize, IotaResult<ValidationAtCommit>)> {
        let mut results = Vec::new();
        while let Some((i, transaction, attested)) = self
            .transactions
            .get(self.next.fetch_add(1, Ordering::SeqCst))
        {
            results.push((
                *i,
                authority_state.handle_transaction_validation_checks_at_commit(
                    reader,
                    transaction,
                    epoch_store,
                    deny_config,
                    VerifierLimitsSource::ProtocolConfig,
                    *attested,
                ),
            ));
        }
        results
    }
}

/// One of Checks #2 to #4, which read no store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoStoreCheck {
    /// Check #2, `validity_check`.
    Validity,
    /// Check #3, the attestor, the units and the recorded versions of the
    /// attestation.
    Attestation,
    /// Check #3, the attestor is cut off for the rest of the epoch.
    AttestorCutOff,
    /// Check #3, the gas bounds of an attested transaction.
    GasBounds,
    /// Check #4, listing the owned inputs.
    OwnedInputs,
}

/// Runs Checks #2 to #4 for one copy of a user transaction, in order. Returns
/// the owned inputs Check #4 lists, or the first check that failed with its
/// error. `attestors_cut_off` is filled when an attested copy gets that far.
fn checks_reading_no_store(
    epoch_store: &AuthorityPerEpochStore,
    commit_index: CommitIndex,
    tx: &VerifiedSequencedConsensusTransaction,
    transaction: &TransactionEnvelope,
    attestation: Option<&Attestation>,
    attestors_cut_off: &mut Option<BTreeSet<u8>>,
) -> Result<Vec<ObjectReference>, (NoStoreCheck, IotaError)> {
    let protocol_config = epoch_store.protocol_config();

    // Check #2: Structural validity.
    transaction
        .validity_check(&epoch_store.tx_validity_check_context())
        .map_err(|e| (NoStoreCheck::Validity, e))?;

    // Check #3: Attestation checks (attested transactions only).
    // The block signature transitively authenticates the attestation;
    // verify the claimed attestor matches the actual block author, that
    // the payload is not malformed and that the attestor is not cut off.
    if let Some(attestation) = attestation {
        let block_author = u8::try_from(tx.0.certificate_author_index)
            .expect("consensus committee indices should fit in a u8");
        let Attestation::Authority {
            authority_index, ..
        } = attestation;
        if *authority_index != block_author {
            return Err((
                NoStoreCheck::Attestation,
                IotaError::AttestationAuthorMismatch {
                    expected: *authority_index,
                    actual: block_author,
                },
            ));
        }
        check_attested_units(protocol_config, transaction, attestation)
            .map_err(|e| (NoStoreCheck::Attestation, e))?;
        if attestors_cut_off
            .get_or_insert_with(|| {
                epoch_store.attestors_cut_off_as_of(horizon(protocol_config, commit_index))
            })
            .contains(authority_index)
        {
            return Err((
                NoStoreCheck::AttestorCutOff,
                IotaError::AttestorCutOff {
                    attestor: *authority_index,
                },
            ));
        }

        // Payload-only gas bounds: a pure function of the transaction and
        // epoch constants, so this drop needs no store read. The full gas
        // check (owner, coin type, balance) runs with the loaded coins in
        // Check #6.
        let data = transaction.data().transaction();
        check_gas_bounds(
            protocol_config,
            epoch_store.reference_gas_price(),
            data.gas_price(),
            data.gas_budget(),
        )
        .map_err(|e| (NoStoreCheck::GasBounds, e.into()))?;

        // Checked last, so a copy that also fails an earlier check, such as
        // one from a cut-off attestor, drops for that check.
        check_attested_shared_object_versions(transaction, attestation)
            .map_err(|e| (NoStoreCheck::Attestation, e))?;
    }

    // Check #4: Extract owned input objects for lock conflict detection.
    extract_owned_input_objects(tx).map_err(|e| (NoStoreCheck::OwnedInputs, e))
}

/// The outcome of the transaction dependency check at a commit.
///
/// The horizon of a commit is an earlier commit: its index is the commit's
/// index minus the protocol config's horizon distance (see [`horizon`]).
/// Before a validator validates a commit, it waits until every root of the
/// horizon and of every earlier commit has executed, so the effects of those
/// roots exist on every validator. A commit later than the horizon, one with
/// a higher index, may not have executed on every validator yet.
enum DependencyVerdict {
    /// The dependency executed successfully, as a root of the horizon or of
    /// an earlier commit.
    Satisfied,
    /// The dependency is sequenced, but not every validator may know its
    /// outcome yet: it was kept earlier in this commit, it is deferred, or it
    /// is a root of a commit later than the horizon. At sequencing the
    /// dependent is deferred until the dependency is a root, or cancelled past
    /// the deferral limit. Once scheduled, it waits in the execution scheduler
    /// for the dependency's effects and fails at execution if they report a
    /// failure.
    Pending,
    /// The dependency's effects report a failure, a cancellation at
    /// sequencing included, or the dependency was dropped for good earlier in
    /// this commit.
    Failed,
    /// The dependency is not a root of an earlier commit of this epoch, is
    /// not deferred, and has not been kept in this commit so far. This
    /// includes a dependency of an earlier epoch, which only admission rejects
    /// for good.
    NotVisibleYet,
}

/// Decides a transaction dependency at `commit_index` from consensus state
/// only: this commit's decisions so far, the deferred set, and the commit
/// each root of the epoch belongs to (`root_commits`). It reads the
/// dependency's effects only for a root of the horizon or of an earlier
/// commit, which every validator has executed. The perpetual store is never
/// consulted for a digest that is not a root of this epoch: whether a
/// transaction of an earlier epoch is still there depends on each node's
/// pruning, so a dependency has to be a root of the current epoch.
///
/// # Panics
///
/// Panics if the dependency is a root of the horizon or of an earlier commit
/// but has no effects.
fn dependency_verdict(
    dependency: TransactionDigest,
    commit_index: CommitIndex,
    decisions: &CommitDecisions,
    epoch_store: &Arc<AuthorityPerEpochStore>,
    authority_state: &AuthorityState,
) -> IotaResult<DependencyVerdict> {
    if let Some((decision, _)) = decisions.verdicts.get(&dependency) {
        return Ok(match decision {
            PostConsensusDecision::Kept => DependencyVerdict::Pending,
            PostConsensusDecision::Dropped => DependencyVerdict::Failed,
            PostConsensusDecision::DroppedInputNotVisibleYet
            | PostConsensusDecision::DroppedCopy
            | PostConsensusDecision::DroppedCopyInputNotVisibleYet
            | PostConsensusDecision::DroppedOverInputLimit
            | PostConsensusDecision::DroppedCopyOverInputLimit => DependencyVerdict::NotVisibleYet,
        });
    }
    // One reloaded from deferral at this commit is decided above, as it is
    // validated before its dependent.
    if epoch_store.is_deferred_transaction(&dependency) {
        return Ok(DependencyVerdict::Pending);
    }
    Ok(
        match root_outcome(&dependency, commit_index, epoch_store, authority_state)? {
            RootOutcome::NotARoot => DependencyVerdict::NotVisibleYet,
            RootOutcome::AboveHorizon => DependencyVerdict::Pending,
            RootOutcome::Succeeded => DependencyVerdict::Satisfied,
            RootOutcome::Failed => DependencyVerdict::Failed,
        },
    )
}

/// What every validator knows at a commit about the execution of a
/// transaction of this epoch; see [`root_outcome`].
enum RootOutcome {
    /// Not a root of a commit of this epoch so far.
    NotARoot,
    /// A root of a commit later than the horizon: not every validator may
    /// have executed it yet.
    AboveHorizon,
    /// A root of the horizon or of an earlier commit that executed
    /// successfully.
    Succeeded,
    /// A root of the horizon or of an earlier commit whose effects report a
    /// failure, a cancellation at sequencing included.
    Failed,
}

/// Reads the outcome of `digest` at `commit_index` from the commit each root
/// of the epoch belongs to (`root_commits`), and from its effects only for a
/// root of the horizon or of an earlier commit, which every validator has
/// executed.
///
/// # Panics
///
/// Panics if `digest` is a root of the horizon or of an earlier commit but
/// has no effects.
fn root_outcome(
    digest: &TransactionDigest,
    commit_index: CommitIndex,
    epoch_store: &Arc<AuthorityPerEpochStore>,
    authority_state: &AuthorityState,
) -> IotaResult<RootOutcome> {
    let Some(root_commit) = epoch_store.root_commit_of(digest)? else {
        return Ok(RootOutcome::NotARoot);
    };
    let horizon = horizon(epoch_store.protocol_config(), commit_index);
    if root_commit > horizon {
        return Ok(RootOutcome::AboveHorizon);
    }
    let effects = authority_state
        .get_transaction_cache_reader()
        .try_get_executed_effects(digest)?
        .unwrap_or_else(|| {
            fatal!(
                "transaction {digest:?} is a root of commit {root_commit}, no later than \
                 commit {horizon}, the horizon of commit {commit_index}, but has no effects"
            )
        });
    Ok(if effects.status().is_success() {
        RootOutcome::Succeeded
    } else {
        RootOutcome::Failed
    })
}

/// The decision so far for each user transaction digest of a commit.
#[derive(Default)]
struct CommitDecisions {
    /// The decision of the last copy of each digest validated, with the error
    /// of a drop.
    verdicts: HashMap<TransactionDigest, (PostConsensusDecision, Option<IotaError>)>,
    /// The digests no later copy can change the decision of: a copy was
    /// kept, or dropped for a reason every copy shares.
    decided: HashSet<TransactionDigest>,
}

impl CommitDecisions {
    fn is_decided(&self, digest: &TransactionDigest) -> bool {
        self.decided.contains(digest)
    }

    /// Records the decision of `digest`, with the error of a drop.
    fn decide(
        &mut self,
        digest: TransactionDigest,
        decision: PostConsensusDecision,
        error: Option<IotaError>,
    ) {
        self.verdicts.insert(digest, (decision, error));
        self.decided.insert(digest);
    }

    /// Records the drop of one copy of `digest` with `error`. `not_final` is
    /// whether the digest can be kept when sequenced again: an input was not
    /// visible at the horizon, or the outcome of a claim that holds the lock
    /// on one of its addresses was not known there. A drop that may come from
    /// the copy's own signatures leaves the digest open for a later copy.
    fn drop_copy(
        &mut self,
        digest: TransactionDigest,
        error: IotaError,
        not_final: bool,
        from_signatures: bool,
    ) {
        if from_signatures && not_final {
            self.verdicts.insert(
                digest,
                (
                    PostConsensusDecision::DroppedCopyInputNotVisibleYet,
                    Some(error),
                ),
            );
        } else if from_signatures {
            self.verdicts
                .insert(digest, (PostConsensusDecision::DroppedCopy, Some(error)));
        } else if not_final {
            self.decide(
                digest,
                PostConsensusDecision::DroppedInputNotVisibleYet,
                Some(error),
            );
        } else {
            self.decide(digest, PostConsensusDecision::Dropped, Some(error));
        }
    }

    /// Records the drop of one copy of `digest` at the commit's limit on input
    /// objects with `error`. A count that includes inputs of the copy's own
    /// signatures leaves the digest open for a later copy.
    fn drop_over_input_limit(
        &mut self,
        digest: TransactionDigest,
        error: IotaError,
        from_signatures: bool,
    ) {
        if from_signatures {
            self.verdicts.insert(
                digest,
                (
                    PostConsensusDecision::DroppedCopyOverInputLimit,
                    Some(error),
                ),
            );
        } else {
            self.decide(
                digest,
                PostConsensusDecision::DroppedOverInputLimit,
                Some(error),
            );
        }
    }
}

/// The check a copy of a transaction failed, for
/// [`drop_may_come_from_signatures`].
enum FailedCheck<'a> {
    /// `validity_check`, with its error.
    Validity(&'a IotaError),
    /// The attestation of this copy: its attestor, its units or its recorded
    /// versions.
    Attestation,
    /// Listing the owned inputs.
    OwnedInputs,
    /// Another transaction holds a lock on this input.
    LockConflict(&'a ObjectReference),
    /// The commit-indexed reader dropped this input or did not see it.
    Input(&'a InputObjectKind),
    /// A check whose outcome is the same for every copy.
    Data,
    /// An address signs with a plain signature although a claim made it
    /// explicit.
    PlainSignature,
    /// The commit's limit on input objects, whose count includes the inputs
    /// of this copy's Move authenticators.
    InputLimit,
    /// Any other check of the inputs, deny rules and gas.
    Other,
}

/// Whether a drop of this copy of a transaction may come from its signatures
/// rather than from the transaction data, which every copy of the digest
/// shares.
///
/// Block verification checks every signature against the data, except a Move
/// authenticator, which it checks only for the address it claims. So a copy
/// without one fails like every other copy, while a faulty validator can put
/// in its block a copy with a made-up authenticator that fails here. For a
/// copy with a Move authenticator, a drop counts as the data's only when the
/// data alone explains it: the data fails its own validity check or has
/// expired, its inputs cannot be listed, or the conflicting lock or the
/// dropped or unseen input is one the data names, or the package holding a
/// signer account's authenticate function is denied. Any other drop of such
/// a copy, including the other checks of the inputs, deny rules and gas, may
/// come from the authenticator. So may a drop at the commit's limit on input
/// objects, whose count includes the authenticator's inputs. A failed
/// attestation is the copy's own whatever its signatures: a later copy may
/// carry a valid one.
///
/// A plain-signature drop is the copy's own: another copy of the same
/// transaction can sign for that address with a Move authenticator and be
/// kept. A claim is the exception: it cannot carry a Move authenticator, so
/// no other copy can be kept and its drop counts as the data's.
fn drop_may_come_from_signatures(
    transaction: &SenderSignedTransaction,
    check: FailedCheck<'_>,
    config: &ProtocolConfig,
) -> bool {
    if matches!(check, FailedCheck::Attestation) {
        return true;
    }
    // Another copy can sign for the same address with a Move authenticator,
    // whether or not this copy carries one.
    if matches!(check, FailedCheck::PlainSignature) {
        return !matches!(
            transaction.transaction().kind(),
            TransactionKind::ClaimAccount(_)
        );
    }
    if transaction.move_authenticators().is_empty() {
        return false;
    }
    let data = transaction.transaction();
    let data_names = |kind: &InputObjectKind| {
        data.input_objects()
            .is_ok_and(|inputs| inputs.contains(kind))
    };
    match check {
        // Returned before the match, like `PlainSignature`.
        FailedCheck::Attestation => true,
        FailedCheck::Validity(error) => {
            !matches!(error, IotaError::TransactionExpired)
                && !data.is_system_tx()
                && data.validity_check(config).is_ok()
        }
        FailedCheck::OwnedInputs => data.input_objects().is_ok(),
        FailedCheck::LockConflict(obj_ref) => {
            !data_names(&InputObjectKind::ImmOrOwnedMoveObject(*obj_ref))
        }
        FailedCheck::Input(kind) => {
            !data_names(kind)
                && !matches!(
                    kind,
                    InputObjectKind::ImmOrOwnedMoveObject(obj_ref)
                        if data.receiving_objects().contains(obj_ref)
                )
        }
        FailedCheck::Data => false,
        // Returned before the match, like `Attestation`.
        FailedCheck::PlainSignature => true,
        FailedCheck::InputLimit => true,
        FailedCheck::Other => true,
    }
}

/// Narrows the byte-derived owned inputs of an already-executed transaction to
/// the references it consumed — the same set the main path locks — by
/// intersecting them with the pre-execution references in its own effects;
/// immutable inputs never appear there. A missing effects body
/// is a storage error, never a "not executed" verdict, which would drop a
/// committee-agreed winner other validators keep.
fn filter_locked_inputs_by_effects(
    authority_state: &AuthorityState,
    digest: &TransactionDigest,
    owned_inputs: Vec<ObjectReference>,
) -> IotaResult<Vec<ObjectReference>> {
    let effects = authority_state
        .get_transaction_cache_reader()
        .try_get_executed_effects(digest)?
        .ok_or_else(|| IotaError::GenericAuthority {
            error: format!(
                "effects of already-executed transaction {digest:?} are unavailable in \
                 post-consensus validation"
            ),
        })?;
    // Owned inputs always appear in effects and immutable ones never do
    // (`TemporaryStore::ensure_active_inputs_mutated` force-mutates every
    // non-immutable owned input); intersecting on the full `ObjectReference`
    // — the lock table's own key — keeps the sets identical by construction.
    let consumed: HashSet<ObjectReference> = effects
        .old_object_metadata()
        .into_iter()
        .map(|old| *old.reference())
        .collect();
    Ok(owned_inputs
        .into_iter()
        .filter(|obj_ref| consumed.contains(obj_ref))
        .collect())
}

/// The address a `ClaimAccount` claims; `None` for any other transaction.
fn claimed_address(transaction: &Transaction) -> Option<Address> {
    matches!(transaction.kind(), TransactionKind::ClaimAccount(_)).then(|| transaction.sender())
}

/// The lock the first `ClaimAccount` of an address in an epoch takes on the
/// address it claims; `None` for any other transaction. A validator also
/// soft-locks it for every claim it admits, so that it does not forward two
/// claims of one address at once.
///
/// It is the account object's id at version 0 with the zero digest. No object
/// has that reference: objects start at version 1, and the only object with
/// that id is the shared account the claim creates. So a transaction naming
/// it as an owned input never loads it and never takes the lock. Taken with
/// the owned-object locks at the commit that keeps the claim, it holds until
/// the epoch ends. Whether a later claim of the address is kept in that epoch
/// is decided by [`claim_lock_lookup`].
pub(crate) fn claimed_address_lock(transaction: &Transaction) -> Option<ObjectReference> {
    claimed_address(transaction).map(claim_lock_reference)
}

/// The reference the first kept claim of `address` in an epoch locks; see
/// [`claimed_address_lock`].
pub(crate) fn claim_lock_reference(address: Address) -> ObjectReference {
    ObjectReference::new(
        ObjectId::from(address),
        Version::from_u64(0),
        ObjectDigest::MIN,
    )
}

/// The reference a kept claim of `address` locks when the claim kept before
/// it in the epoch, `failed_claim`, failed. Like [`claim_lock_reference`], no
/// object has it. It differs for every failed claim, so each lock is written
/// once and never replaced.
pub(crate) fn claim_lock_reference_after(
    address: Address,
    failed_claim: &TransactionDigest,
) -> ObjectReference {
    ObjectReference::new(
        ObjectId::from(address),
        Version::from_u64(0),
        ObjectDigest::new(failed_claim.into_bytes()),
    )
}

/// Where [`claim_lock_lookup`] ends for an address at a commit.
enum ClaimLockLookup {
    /// No claim holds `reference`, and the claims of the address kept before
    /// in this epoch all failed: the address is not claimed, and a claim kept
    /// at this commit locks `reference`.
    Free { reference: ObjectReference },
    /// The claim `holder` holds the lock and its outcome is not known at the
    /// horizon yet: it was kept earlier in this commit, it is deferred, or it
    /// is a root of a commit later than the horizon.
    Pending { holder: TransactionDigest },
    /// The claim `holder` holds the lock until the epoch ends: it succeeded,
    /// or the address of a failed claim cannot be claimed again in the epoch
    /// (the protocol config's `allow_claim_account_after_failed_claim` does
    /// not hold).
    Held { holder: TransactionDigest },
    /// `limit` claims of the address failed in this epoch, the protocol
    /// config's `claim_account_max_failed_claims_per_address`: the address is
    /// not claimed, and no claim of it is kept until the epoch ends.
    TooManyFailedClaims { limit: u64 },
}

/// Finds the lock the kept claims of `address` in this epoch leave on it at
/// `commit_index`, from consensus state only, as `dependency_verdict` decides
/// a transaction dependency.
///
/// The lookup starts at [`claim_lock_reference`]. Where the protocol config's
/// `allow_claim_account_after_failed_claim` holds, it moves on from a
/// reference whose holder failed as a root of the horizon or of an earlier
/// commit, a cancellation at sequencing included, to
/// [`claim_lock_reference_after`] that holder, once for each failed claim of
/// the address in the epoch. Once the address has
/// `claim_account_max_failed_claims_per_address` failed claims, the lookup
/// ends without a lock, so it takes at most that many steps: the address is
/// not claimed, and no claim of it is kept until the epoch ends. Elsewhere
/// the first holder keeps the lock until the epoch ends, whatever its
/// outcome.
///
/// A lock held by `validated`, the transaction being validated, counts as
/// free: it is the lock that transaction took at the commit that kept it.
///
/// # Panics
///
/// Panics if a holder is a root of the horizon or of an earlier commit but
/// has no effects.
fn claim_lock_lookup(
    address: Address,
    validated: &TransactionDigest,
    commit_index: CommitIndex,
    current_commit_locks: &HashMap<ObjectReference, LockDetails>,
    epoch_store: &Arc<AuthorityPerEpochStore>,
    authority_state: &AuthorityState,
) -> IotaResult<ClaimLockLookup> {
    let protocol_config = epoch_store.protocol_config();
    let claimable_after_failed_claims = protocol_config.allow_claim_account_after_failed_claim();
    let max_failed_claims = protocol_config.claim_account_max_failed_claims_per_address_as_option();
    let mut reference = claim_lock_reference(address);
    let mut failed_claims = 0;
    loop {
        let holder = match find_existing_lock(&reference, current_commit_locks, epoch_store)? {
            Some(holder) if holder != *validated => holder,
            _ => return Ok(ClaimLockLookup::Free { reference }),
        };
        if !claimable_after_failed_claims {
            return Ok(ClaimLockLookup::Held { holder });
        }
        match root_outcome(&holder, commit_index, epoch_store, authority_state)? {
            RootOutcome::NotARoot | RootOutcome::AboveHorizon => {
                return Ok(ClaimLockLookup::Pending { holder });
            }
            RootOutcome::Succeeded => return Ok(ClaimLockLookup::Held { holder }),
            RootOutcome::Failed => {
                failed_claims += 1;
                if let Some(limit) = max_failed_claims.filter(|limit| failed_claims >= *limit) {
                    return Ok(ClaimLockLookup::TooManyFailedClaims { limit });
                }
                reference = claim_lock_reference_after(address, &holder);
            }
        }
    }
}

/// The signers of `transaction` that sign with a plain signature, rather than
/// a Move authenticator, other than the sender of a `ClaimAccount`, whose
/// claim is checked on its own. Once a claim has made such an address
/// explicit, the transaction is dropped.
///
/// A claim cannot carry a Move authenticator, so the sponsor of a claim is
/// always among these addresses: a claimed address cannot sponsor a claim.
/// An address that pays for claims, such as a gas station, has to stay
/// unclaimed, or send coins to the new address so that the new address pays
/// for its own claim.
pub(crate) fn plain_signed_addresses(transaction: &SenderSignedTransaction) -> Vec<Address> {
    let data = transaction.transaction();
    let move_authenticated: HashSet<Address> = transaction
        .move_authenticators()
        .into_iter()
        .map(|authenticator| authenticator.address())
        .collect();
    let claimed = matches!(data.kind(), TransactionKind::ClaimAccount(_)).then(|| data.sender());
    data.signers()
        .into_iter()
        .filter(|signer| !move_authenticated.contains(signer) && Some(*signer) != claimed)
        .collect()
}

/// Finds an existing owned-object lock on `obj_ref`, walking three tiers in
/// order:
/// 1. `current_commit_locks` — locks acquired earlier in the same commit.
/// 2. Consensus quarantine — locks from previous uncommitted commits.
/// 3. Persistent DB — committed locks.
///
/// Returns `Ok(Some(locker))` if any tier holds a lock, `Ok(None)` if the
/// input is free. The caller decides what to do with the result (drop with
/// `ObjectLockConflict` for a contender, or `fatal!` if a winner is
/// out-locked).
fn find_existing_lock(
    obj_ref: &ObjectReference,
    current_commit_locks: &HashMap<ObjectReference, LockDetails>,
    epoch_store: &Arc<AuthorityPerEpochStore>,
) -> IotaResult<Option<LockDetails>> {
    if let Some(&locker) = current_commit_locks.get(obj_ref) {
        return Ok(Some(locker));
    }
    if let Some(locker) = epoch_store.get_quarantined_owned_object_lock(obj_ref) {
        return Ok(Some(locker));
    }
    epoch_store.tables()?.get_locked_transaction(obj_ref)
}

/// Extracts the `ImmOrOwnedMoveObject` input references of a
/// `UserTransactionV1` consensus transaction (excludes shared objects and
/// packages).
///
/// This is the set probed for lock conflicts, not the set that gets locked.
/// It is derived from the transaction bytes alone, where owned and immutable
/// inputs share one kind, so it cannot tell them apart; the callers that
/// acquire locks narrow it down first. Probing immutable references is
/// harmless, since no tier ever holds a lock on one.
fn extract_owned_input_objects(
    tx: &VerifiedSequencedConsensusTransaction,
) -> IotaResult<Vec<ObjectReference>> {
    let Some(transaction_data) = (match &tx.0.transaction {
        SequencedConsensusTransactionKind::External(ext) => {
            ext.kind.as_user_transaction().map(|t| t.data())
        }
        SequencedConsensusTransactionKind::System(_) => None,
    }) else {
        return Err(IotaError::GenericAuthority {
            error: "Expected UserTransactionV1 in extract_owned_input_objects".to_string(),
        });
    };

    // Use SenderSignedTransaction::input_objects() rather than
    // Transaction::input_objects() to also include objects coming from
    // MoveAuthenticator signatures. Those can only be immutable or shared,
    // so they widen the probe set but never the locked set. Packages are left
    // out below anyway.
    let owned_objects = transaction_data
        .input_objects(false)?
        .into_iter()
        .filter_map(|input| match input {
            InputObjectKind::ImmOrOwnedMoveObject(obj_ref) => Some(obj_ref),
            InputObjectKind::SharedMoveObject { .. } => None,
            InputObjectKind::MovePackage(_) => None,
        })
        .collect();

    Ok(owned_objects)
}

#[cfg(test)]
#[path = "unit_tests/post_consensus_validation_tests.rs"]
mod post_consensus_validation_tests;

#[cfg(test)]
#[path = "unit_tests/post_consensus_dependency_tests.rs"]
mod post_consensus_dependency_tests;
