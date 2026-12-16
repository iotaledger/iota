// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The oracle for P-COOL post-consensus validation: the result a validator
//! with perfect knowledge gives at commit `C`, as a pure function of the
//! consensus history and the epoch-start state. It knows nothing about
//! execution progress, state sync, crashes, caches or pruning, which is what
//! makes it the specification the real code is checked against.
//!
//! Terms used here:
//! - `C` is the commit being validated, and `K` is how many commits behind `C` the object state is
//!   read: the protocol config's `pcool_deterministic_validation_horizon_distance`. Commit `C - K`
//!   is the horizon.
//! - For each commit `c`, `S_c` is the object state after every transaction that executes at `c`,
//!   `L_c` is the lock table and `P_c` the set of processed digests. Validation at `C` reads
//!   `S_{C-K}`.
//! - A result ([`Verdict`]) is kept, dropped with a reason, or duplicate.
//! - A deferral reload is a kept candidate that congestion control deferred, sequenced again at the
//!   next commit.
//!
//! A candidate at commit `C` is judged in the commit's order:
//!
//! 1. a same-commit duplicate of an earlier candidate is silently dropped;
//! 2. a deferral reload is kept without checks and takes no lock: the locks it took at the commit
//!    that kept it stay in the table. A shared input deleted since that commit, or a receiving
//!    object another transaction received since, fails its execution;
//! 3. any other digest already processed is a duplicate: it never reaches validation and has no
//!    saved decision;
//! 4. an owned input locked by another digest, counting locks taken earlier in this commit, drops
//!    the candidate (lock conflict);
//! 5. a claim of an address, and a candidate with a plain signer, are judged by the claim locks of
//!    the address. A claim lock is taken by a kept claim and never released or replaced. The first
//!    kept claim of an address locks the account's id at version 0 with the zero digest, and the
//!    lookup starts there:
//!    - no other digest holds the lock: the address is not claimed, and a claim kept at `C` takes
//!      this lock;
//!    - without `claim_after_failed_claim`, another holder keeps the address claimed until the
//!      epoch ends: a claim is dropped as already explicit, a plain signer drops its candidate for
//!      the plain signature;
//!    - with `claim_after_failed_claim`, a holder that has not executed at a commit at or below the
//!      horizon leaves the outcome open: a claim is dropped as pending, a plain signer drops its
//!      candidate for a pending claim. A holder that executed there and succeeded keeps the address
//!      claimed as above. A holder that executed there and failed, a cancelled claim included,
//!      moves the lookup on to the account's id at version 0 with that holder's digest. With
//!      `max_failed_claims`, the failed holder that brings the address to that many failed claims
//!      ends the lookup instead: a claim is dropped for too many failed claims, and the address is
//!      not claimed, so a plain signer drops nothing;
//! 6. a claim of an address whose authenticator function field is live in `S_{C-K}` is dropped as
//!    already explicit, and a candidate with a plain signer whose field is live there is dropped
//!    for the plain signature;
//! 7. every input is checked against `S_{C-K}`:
//!    - an owned input is visible only if the state has exactly the named version and digest live,
//!      stale if the state has a newer version or a tombstone at or above it, and missing if the
//!      version is not produced yet or the id is unknown;
//!    - a shared input is visible if the object is live with the declared initial shared version,
//!      stale if it is live otherwise or deleted, and missing if it is absent. A shared object
//!      deleted above the horizon is therefore visible, and its transaction executes against the
//!      deletion;
//!    - a package is visible if present and missing otherwise;
//!    - a receiving object is checked as an owned input is, after every input;
//! 8. a candidate with every input visible is kept: its owned inputs are locked, and for a claim
//!    the lock its lookup ended at, its digest is processed, and unless deferred it executes at
//!    `C`. Receiving references take no lock. A claim that executes without failing creates the
//!    account and its authenticator function field.
//!
//! Content checks (gas balance, ownership, deny rules) are not modeled: the
//! synthetic harness has no content, and the real-execution level exercises
//! them through the production checks.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use iota_sdk_types::{
    Address, ObjectDigest, ObjectId, ObjectReference, Owner, TransactionDigest, Version,
};
use iota_types::{
    account_abstraction::authenticator_function::derive_authenticator_function_ref_v1_dynamic_field_id,
    object::Object,
};
use move_binary_format::CompiledModule;

use crate::authority::authority_per_epoch_store::handler_object_state::CommitIndex;

/// The one address every synthetic object is owned by and every candidate
/// is sent from.
pub const SENDER: Address = Address::new([0x5E; 32]);

/// What the state holds for an object id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Slot {
    Live(Object),
    /// For a shared object, the version the next transaction naming it is
    /// assigned: the deletion's, or that of the last execution naming it
    /// mutably since.
    Deleted(Version),
    Wrapped(Version),
}

impl Slot {
    pub fn version(&self) -> Version {
        match self {
            Slot::Live(object) => object.version(),
            Slot::Deleted(version) | Slot::Wrapped(version) => *version,
        }
    }

    pub fn live(&self) -> Option<&Object> {
        match self {
            Slot::Live(object) => Some(object),
            Slot::Deleted(_) | Slot::Wrapped(_) => None,
        }
    }
}

/// The object state as of one commit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub slots: BTreeMap<ObjectId, Slot>,
}

impl State {
    pub fn live(&self, id: &ObjectId) -> Option<&Object> {
        self.slots.get(id).and_then(Slot::live)
    }
}

/// What a kept candidate does beyond mutating every consumed input, which is
/// the default. Writes naming an object the candidate does not consume, or
/// one the state cannot support (unwrapping an object that is not wrapped,
/// creating an id that exists), are ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Write {
    Delete(ObjectId),
    Wrap(ObjectId),
    DeleteShared(ObjectId),
    CreateOwned(ObjectId),
    CreateShared(ObjectId),
    Unwrap(ObjectId),
    Publish(ObjectId),
}

/// A candidate as consensus delivers it: what it names and what it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub digest: TransactionDigest,
    /// The gas coin first, then the other owned inputs.
    pub owned_inputs: Vec<ObjectReference>,
    /// `(id, declared initial shared version)`.
    pub shared_inputs: Vec<(ObjectId, Version)>,
    /// The shared inputs taken by immutable reference: never mutated or
    /// deleted, and no deletion marker when already deleted.
    pub read_only_shared: Vec<ObjectId>,
    pub packages: Vec<ObjectId>,
    /// Objects received at the named versions. Checked at the commit as
    /// owned inputs are, after every input, but they take no lock.
    pub receiving: Vec<ObjectReference>,
    pub writes: Vec<Write>,
    /// The execution fails: it only charges gas, mutating its mutable inputs
    /// and nothing else.
    pub fails: bool,
    /// Congestion control defers the kept candidate to the next commit
    /// instead of executing it at this one.
    pub defer: bool,
    /// This occurrence is the intentional reload of a deferred transaction.
    pub deferral_reload: bool,
    /// The address a `ClaimAccount` claims; `None` for any other candidate.
    pub claim: Option<Address>,
    /// The addresses that sign with a plain signature, other than a claim's
    /// own sender.
    pub plain_signers: Vec<Address>,
}

/// One input of a candidate, as the oracle and the reader identify it. A
/// receiving object is read as an owned input is, with no lock and no check
/// that the sender owns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Owned(ObjectReference),
    Shared(ObjectId, Version),
    Package(ObjectId),
    Receiving(ObjectReference),
}

impl Candidate {
    /// Every input in the order the reader reads them: the inputs as named,
    /// then the receiving objects.
    pub fn inputs(&self) -> Vec<Input> {
        self.owned_inputs
            .iter()
            .map(|reference| Input::Owned(*reference))
            .chain(
                self.shared_inputs
                    .iter()
                    .map(|(id, initial)| Input::Shared(*id, *initial)),
            )
            .chain(self.packages.iter().map(|id| Input::Package(*id)))
            .chain(
                self.receiving
                    .iter()
                    .map(|reference| Input::Receiving(*reference)),
            )
            .collect()
    }
}

/// The class of one input checked against the state at the horizon (item 7
/// of the module doc).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputClass {
    Visible,
    Stale,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropClass {
    Lock,
    Stale,
    Missing,
    /// A claim of an address already claimed (items 5 and 6).
    AlreadyExplicit,
    /// A claim of an address whose earlier claim has no outcome at the
    /// horizon yet (item 5).
    ClaimPending,
    /// A plain signature for a claimed address (items 5 and 6).
    PlainSignature,
    /// A plain signature for an address whose claim has no outcome at the
    /// horizon yet (item 5).
    PlainSignaturePending,
    /// A claim of an address with `max_failed_claims` failed claims (item 5).
    TooManyFailedClaims,
}

/// Where the lookup of an address's claim locks ends at a commit (item 5 of
/// the module doc).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimLookup {
    /// No other digest holds `reference`, and the claims of the address kept
    /// before all failed.
    Free { reference: ObjectReference },
    /// The holder has not executed at a commit at or below the horizon.
    Pending,
    /// The holder keeps the address claimed until the epoch ends.
    Held,
    /// The address has `max_failed_claims` failed claims: it is not claimed,
    /// and no claim of it is kept until the epoch ends.
    TooManyFailedClaims,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Kept,
    Duplicate,
    Dropped(DropClass),
}

/// How an execution changed one object, the write kind its effects record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Mutate,
    Delete,
    Wrap,
    Create,
    Unwrap,
    Publish,
}

/// One object the execution of a kept candidate changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectChange {
    pub id: ObjectId,
    pub kind: ChangeKind,
    /// The consumed input; `None` for a creation, an unwrap or a publish.
    pub before: Option<Object>,
    pub after: Slot,
}

/// The execution of a kept candidate: what every other validator's
/// execution of it must produce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Execution {
    pub digest: TransactionDigest,
    pub gas: ObjectId,
    pub lamport: Version,
    pub changes: Vec<ObjectChange>,
    /// Mutable shared inputs already deleted when the transaction executed.
    /// The execution aborts and writes a deletion marker for each at
    /// `lamport`.
    pub deleted_shared_inputs: Vec<ObjectId>,
    /// Read-only shared inputs and what the state held for each at
    /// execution.
    pub read_only_shared: Vec<(ObjectId, Slot)>,
    /// The execution ended with a failure status.
    pub failed: bool,
}

impl Execution {
    /// The consumed input versions, the objects the execution superseded.
    pub fn consumed(&self) -> impl Iterator<Item = &Object> {
        self.changes
            .iter()
            .filter_map(|change| change.before.as_ref())
    }
}

/// What the oracle decided for one commit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitOutcome {
    /// One result per candidate that survived same-commit deduplication, in
    /// order.
    pub verdicts: Vec<(TransactionDigest, Verdict)>,
    /// The locks this commit's kept candidates took.
    pub locks: BTreeMap<ObjectReference, TransactionDigest>,
    /// The executions at this commit, in order: kept candidates not deferred,
    /// including reloads.
    pub executions: Vec<Execution>,
}

impl CommitOutcome {
    /// The digests that execute at this commit, which is what the handler
    /// assigns as the commit's roots.
    pub fn roots(&self) -> Vec<TransactionDigest> {
        self.executions
            .iter()
            .map(|execution| execution.digest)
            .collect()
    }

    pub fn verdict(&self, digest: &TransactionDigest) -> Option<Verdict> {
        self.verdicts
            .iter()
            .find(|(candidate, _)| candidate == digest)
            .map(|(_, verdict)| *verdict)
    }
}

/// The consensus history as the oracle has judged it so far.
#[derive(Clone, Debug)]
pub struct Oracle {
    /// `K`, the horizon distance: validation at `C` reads `S_{C-K}`.
    pub k: CommitIndex,
    /// The protocol config's `allow_claim_account_after_failed_claim`: an
    /// address whose claim failed can be claimed again.
    pub claim_after_failed_claim: bool,
    /// The protocol config's `claim_account_max_failed_claims_per_address`:
    /// the most failed claims of an address in the epoch, not limited when
    /// `None`.
    pub max_failed_claims: Option<u64>,
    /// `states[c]` is `S_c`; `states[0]` is the epoch start.
    states: Vec<State>,
    locks: BTreeMap<ObjectReference, TransactionDigest>,
    processed: BTreeSet<TransactionDigest>,
    /// For each executed digest, the commit it executed at and whether the
    /// execution failed.
    executed: BTreeMap<TransactionDigest, (CommitIndex, bool)>,
    pub outcomes: Vec<CommitOutcome>,
}

impl Oracle {
    pub fn new(
        epoch_start: State,
        k: CommitIndex,
        claim_after_failed_claim: bool,
        max_failed_claims: Option<u64>,
    ) -> Self {
        assert!(k >= 1, "a verdict must never read the commit it validates");
        Self {
            k,
            claim_after_failed_claim,
            max_failed_claims,
            states: vec![epoch_start],
            locks: BTreeMap::new(),
            processed: BTreeSet::new(),
            executed: BTreeMap::new(),
            outcomes: Vec::new(),
        }
    }

    /// The index of the next commit to judge; commits are dense from 1.
    pub fn next_commit(&self) -> CommitIndex {
        self.outcomes.len() as CommitIndex + 1
    }

    /// `S_c`; `c` must not exceed the last judged commit.
    pub fn state(&self, commit: CommitIndex) -> &State {
        &self.states[commit as usize]
    }

    /// The state validation at `commit` reads: `S_{C-K}`.
    pub fn horizon_state(&self, commit: CommitIndex) -> &State {
        self.state(commit.saturating_sub(self.k))
    }

    /// Whether `address`'s authenticator function field is live in the state
    /// validation at `commit` reads (item 6 of the module doc).
    pub fn claimed_at_horizon(&self, commit: CommitIndex, address: Address) -> bool {
        self.horizon_state(commit)
            .live(&authenticator_field_id(address))
            .is_some()
    }

    /// Where the lookup of `address`'s claim locks ends for the candidate
    /// `validated` at `commit` (item 5 of the module doc). `commit_locks` are
    /// the locks taken earlier in the commit.
    fn claim_lookup(
        &self,
        commit: CommitIndex,
        commit_locks: &BTreeMap<ObjectReference, TransactionDigest>,
        address: Address,
        validated: &TransactionDigest,
    ) -> ClaimLookup {
        let horizon = commit.saturating_sub(self.k);
        let mut reference = claim_lock(address);
        let mut failed_claims = 0;
        loop {
            let holder = commit_locks
                .get(&reference)
                .or_else(|| self.locks.get(&reference))
                .filter(|holder| *holder != validated);
            let Some(holder) = holder else {
                return ClaimLookup::Free { reference };
            };
            if !self.claim_after_failed_claim {
                return ClaimLookup::Held;
            }
            match self.executed.get(holder) {
                Some((executed_at, failed)) if *executed_at <= horizon => {
                    if !failed {
                        return ClaimLookup::Held;
                    }
                    failed_claims += 1;
                    if self
                        .max_failed_claims
                        .is_some_and(|max| failed_claims >= max)
                    {
                        return ClaimLookup::TooManyFailedClaims;
                    }
                    reference = claim_lock_after(address, holder);
                }
                _ => return ClaimLookup::Pending,
            }
        }
    }

    pub fn outcome(&self, commit: CommitIndex) -> &CommitOutcome {
        &self.outcomes[commit as usize - 1]
    }

    /// The class of every input of `candidate` at `commit`, in input order
    /// (item 7 of the module doc).
    pub fn input_classes(&self, commit: CommitIndex, candidate: &Candidate) -> Vec<InputClass> {
        let state = self.horizon_state(commit);
        candidate
            .inputs()
            .iter()
            .map(|input| input_class(state, input))
            .collect()
    }

    /// Judges the next commit's candidates in order and advances the state.
    pub fn judge_commit(&mut self, candidates: &[Candidate]) -> &CommitOutcome {
        let commit = self.next_commit();
        let mut seen = BTreeSet::new();
        let mut outcome = CommitOutcome::default();
        let mut state = self.states[commit as usize - 1].clone();
        for candidate in candidates {
            if !seen.insert(candidate.digest) {
                continue;
            }
            let verdict = self.verdict(commit, &outcome.locks, candidate);
            outcome.verdicts.push((candidate.digest, verdict));
            if verdict != Verdict::Kept {
                continue;
            }
            if !candidate.deferral_reload {
                let claim_lock = candidate.claim.map(|address| {
                    match self.claim_lookup(commit, &outcome.locks, address, &candidate.digest) {
                        ClaimLookup::Free { reference } => reference,
                        ended => panic!("a kept claim's lookup ended at {ended:?}"),
                    }
                });
                for reference in candidate.owned_inputs.iter().chain(claim_lock.as_ref()) {
                    outcome.locks.insert(*reference, candidate.digest);
                    self.locks.insert(*reference, candidate.digest);
                }
            }
            self.processed.insert(candidate.digest);
            if !candidate.defer {
                let execution = execute(&mut state, candidate);
                self.executed
                    .insert(candidate.digest, (commit, execution.failed));
                outcome.executions.push(execution);
            }
        }
        self.states.push(state);
        self.outcomes.push(outcome);
        self.outcomes.last().expect("the outcome was just pushed")
    }

    fn verdict(
        &self,
        commit: CommitIndex,
        commit_locks: &BTreeMap<ObjectReference, TransactionDigest>,
        candidate: &Candidate,
    ) -> Verdict {
        if candidate.deferral_reload {
            return Verdict::Kept;
        }
        if self.processed.contains(&candidate.digest) {
            return Verdict::Duplicate;
        }
        for reference in &candidate.owned_inputs {
            if commit_locks.contains_key(reference) || self.locks.contains_key(reference) {
                return Verdict::Dropped(DropClass::Lock);
            }
        }
        let lookup =
            |address: Address| self.claim_lookup(commit, commit_locks, address, &candidate.digest);
        match candidate.claim.map(lookup) {
            Some(ClaimLookup::Free { .. }) | None => {}
            Some(ClaimLookup::Held) => return Verdict::Dropped(DropClass::AlreadyExplicit),
            Some(ClaimLookup::Pending) => return Verdict::Dropped(DropClass::ClaimPending),
            Some(ClaimLookup::TooManyFailedClaims) => {
                return Verdict::Dropped(DropClass::TooManyFailedClaims);
            }
        }
        for address in candidate.plain_signers.iter().copied() {
            match lookup(address) {
                ClaimLookup::Free { .. } | ClaimLookup::TooManyFailedClaims => {}
                ClaimLookup::Held => return Verdict::Dropped(DropClass::PlainSignature),
                ClaimLookup::Pending => {
                    return Verdict::Dropped(DropClass::PlainSignaturePending);
                }
            }
        }
        let claimed = |address: Address| self.claimed_at_horizon(commit, address);
        if candidate.claim.is_some_and(claimed) {
            return Verdict::Dropped(DropClass::AlreadyExplicit);
        }
        if candidate.plain_signers.iter().copied().any(claimed) {
            return Verdict::Dropped(DropClass::PlainSignature);
        }
        for class in self.input_classes(commit, candidate) {
            match class {
                InputClass::Visible => {}
                InputClass::Stale => return Verdict::Dropped(DropClass::Stale),
                InputClass::Missing => return Verdict::Dropped(DropClass::Missing),
            }
        }
        Verdict::Kept
    }
}

/// The lock the first kept claim of `address` takes: the account's id at
/// version 0 with the zero digest, which no object has.
pub fn claim_lock(address: Address) -> ObjectReference {
    ObjectReference::new(
        ObjectId::from(address),
        Version::from_u64(0),
        ObjectDigest::MIN,
    )
}

/// The lock a kept claim of `address` takes when the claim kept before it,
/// `failed_claim`, failed: the account's id at version 0 with that claim's
/// digest, which no object has.
pub fn claim_lock_after(address: Address, failed_claim: &TransactionDigest) -> ObjectReference {
    ObjectReference::new(
        ObjectId::from(address),
        Version::from_u64(0),
        ObjectDigest::new(failed_claim.into_bytes()),
    )
}

/// The id of the authenticator function field a claim of `address` attaches
/// to its account.
pub fn authenticator_field_id(address: Address) -> ObjectId {
    derive_authenticator_function_ref_v1_dynamic_field_id(address)
        .expect("an address always derives the field id")
}

/// Checks one input against the state at the horizon (item 7 of the module
/// doc).
pub fn input_class(state: &State, input: &Input) -> InputClass {
    match input {
        Input::Owned(reference) | Input::Receiving(reference) => {
            match state.slots.get(&reference.object_id) {
                None => InputClass::Missing,
                Some(Slot::Live(object)) => match object.version().cmp(&reference.version) {
                    std::cmp::Ordering::Less => InputClass::Missing,
                    std::cmp::Ordering::Greater => InputClass::Stale,
                    std::cmp::Ordering::Equal if object.digest() == reference.digest => {
                        InputClass::Visible
                    }
                    std::cmp::Ordering::Equal => InputClass::Stale,
                },
                Some(Slot::Deleted(version) | Slot::Wrapped(version)) => {
                    if *version >= reference.version {
                        InputClass::Stale
                    } else {
                        InputClass::Missing
                    }
                }
            }
        }
        Input::Shared(id, declared) => match state.slots.get(id) {
            None => InputClass::Missing,
            Some(Slot::Live(object)) => match object.owner {
                Owner::Shared(initial) if initial == *declared => InputClass::Visible,
                _ => InputClass::Stale,
            },
            Some(Slot::Deleted(_) | Slot::Wrapped(_)) => InputClass::Stale,
        },
        Input::Package(id) => match state.live(id) {
            Some(object) if object.is_package() => InputClass::Visible,
            _ => InputClass::Missing,
        },
    }
}

/// Executes a kept candidate against `state`, the state at its commit before
/// it, and applies the changes. An owned input is consumed at the named
/// version: a consumer between the horizon and the commit that named the
/// version as an owned input took a lock that would have dropped the
/// candidate, or, for a deferral reload, found the reload's lock. A receive
/// takes no lock, so an owned input it consumed is not live here, which fails
/// the execution and leaves that object as it is. A shared input already
/// deleted at execution, a receiving object not live at its named version, or
/// a failing transaction, aborts: it only charges gas, mutating every live
/// owned input and every live mutable shared input.
fn execute(state: &mut State, candidate: &Candidate) -> Execution {
    let is_live_at = |state: &State, reference: &ObjectReference| {
        state
            .live(&reference.object_id)
            .is_some_and(|object| object.object_ref() == *reference)
    };
    let gas = candidate.owned_inputs[0].object_id;
    let received_away = candidate
        .owned_inputs
        .iter()
        .any(|reference| !is_live_at(state, reference));
    let owned: Vec<Object> = candidate
        .owned_inputs
        .iter()
        .filter(|reference| is_live_at(state, reference) || reference.object_id == gas)
        .map(|reference| {
            let object = state
                .live(&reference.object_id)
                .unwrap_or_else(|| panic!("kept gas {reference:?} must be live at execution"));
            assert_eq!(object.version(), reference.version, "kept gas version");
            object.clone()
        })
        .collect();
    let receiving_live = candidate
        .receiving
        .iter()
        .all(|reference| is_live_at(state, reference));
    let received: Vec<Object> = candidate
        .receiving
        .iter()
        .filter(|reference| {
            !candidate
                .owned_inputs
                .iter()
                .any(|owned| owned.object_id == reference.object_id)
        })
        .filter_map(|reference| state.live(&reference.object_id).cloned())
        .filter(|object| {
            candidate
                .receiving
                .iter()
                .any(|reference| object.object_ref() == *reference)
        })
        .collect();
    let shared: Vec<Option<Object>> = candidate
        .shared_inputs
        .iter()
        .map(|(id, _)| state.live(id).cloned())
        .collect();
    let shared_versions = candidate
        .shared_inputs
        .iter()
        .map(|(id, _)| state.slots[id].version());
    // Unwrapping names the wrapper, whose version is at least the wrapped
    // one, so the unwrapped object always takes a version above its
    // tombstone.
    let wrapped_versions = candidate.writes.iter().filter_map(|write| match write {
        Write::Unwrap(id) => match state.slots.get(id) {
            Some(Slot::Wrapped(version)) => Some(*version),
            _ => None,
        },
        _ => None,
    });
    // As in shared version assignment, every named owned and receiving
    // version counts, whether or not the object is still there.
    let lamport = Version::lamport_increment(
        candidate
            .owned_inputs
            .iter()
            .chain(&candidate.receiving)
            .map(|reference| reference.version)
            .chain(shared_versions)
            .chain(wrapped_versions),
    )
    .expect("a candidate consumes at least its gas coin");
    let read_only = |id: &ObjectId| candidate.read_only_shared.contains(id);
    let deleted_shared: Vec<ObjectId> = candidate
        .shared_inputs
        .iter()
        .zip(&shared)
        .filter(|(_, object)| object.is_none())
        .map(|((id, _), _)| *id)
        .collect();
    let deleted_shared_inputs: Vec<ObjectId> = deleted_shared
        .iter()
        .filter(|id| !read_only(id))
        .copied()
        .collect();
    let read_only_shared: Vec<(ObjectId, Slot)> = candidate
        .shared_inputs
        .iter()
        .filter(|(id, _)| read_only(id))
        .map(|(id, _)| (*id, state.slots[id].clone()))
        .collect();
    let failed = candidate.fails || !deleted_shared.is_empty() || received_away || !receiving_live;
    let aborted = failed;
    let has_write = |write: &Write| candidate.writes.contains(write);

    let mut changes = Vec::new();
    for object in &owned {
        let id = object.id();
        let (kind, after) = if aborted || id == gas {
            (
                ChangeKind::Mutate,
                Slot::Live(coin(id, lamport, object.owner)),
            )
        } else if has_write(&Write::Delete(id)) {
            (ChangeKind::Delete, Slot::Deleted(lamport))
        } else if has_write(&Write::Wrap(id)) {
            (ChangeKind::Wrap, Slot::Wrapped(lamport))
        } else {
            (
                ChangeKind::Mutate,
                Slot::Live(coin(id, lamport, object.owner)),
            )
        };
        changes.push(ObjectChange {
            id,
            kind,
            before: Some(object.clone()),
            after,
        });
    }
    for object in shared.iter().flatten() {
        let id = object.id();
        if read_only(&id) {
            continue;
        }
        let (kind, after) = if !aborted && has_write(&Write::DeleteShared(id)) {
            (ChangeKind::Delete, Slot::Deleted(lamport))
        } else {
            (
                ChangeKind::Mutate,
                Slot::Live(coin(id, lamport, object.owner)),
            )
        };
        changes.push(ObjectChange {
            id,
            kind,
            before: Some(object.clone()),
            after,
        });
    }
    if !aborted {
        for object in &received {
            changes.push(ObjectChange {
                id: object.id(),
                kind: ChangeKind::Mutate,
                before: Some(object.clone()),
                after: Slot::Live(coin(object.id(), lamport, object.owner)),
            });
        }
        for write in &candidate.writes {
            let (id, kind, after) = match write {
                Write::CreateOwned(id) if !state.slots.contains_key(id) => (
                    *id,
                    ChangeKind::Create,
                    Slot::Live(coin(*id, lamport, Owner::Address(SENDER))),
                ),
                Write::CreateShared(id) if !state.slots.contains_key(id) => (
                    *id,
                    ChangeKind::Create,
                    Slot::Live(coin(*id, lamport, Owner::Shared(lamport))),
                ),
                Write::Unwrap(id) if matches!(state.slots.get(id), Some(Slot::Wrapped(_))) => (
                    *id,
                    ChangeKind::Unwrap,
                    Slot::Live(coin(*id, lamport, Owner::Address(SENDER))),
                ),
                Write::Publish(id) if !state.slots.contains_key(id) => {
                    (*id, ChangeKind::Publish, Slot::Live(package(lamport)))
                }
                _ => continue,
            };
            if changes.iter().any(|change| change.id == id) {
                continue;
            }
            changes.push(ObjectChange {
                id,
                kind,
                before: None,
                after,
            });
        }
        // The shared account, and its authenticator function field owned by
        // it. A claim of an address whose claim succeeded is never kept, so
        // neither exists.
        if let Some(address) = candidate.claim {
            let account = ObjectId::from(address);
            for (id, owner) in [
                (account, Owner::Shared(lamport)),
                (authenticator_field_id(address), Owner::Object(account)),
            ] {
                assert!(
                    !state.slots.contains_key(&id),
                    "a claim of the claimed {address} executes"
                );
                changes.push(ObjectChange {
                    id,
                    kind: ChangeKind::Create,
                    before: None,
                    after: Slot::Live(coin(id, lamport, owner)),
                });
            }
        }
    }
    for change in &changes {
        state.slots.insert(change.id, change.after.clone());
    }
    // A mutable access moves the version the next transaction naming the
    // object is assigned to this execution's version, deleted or not.
    for id in &deleted_shared_inputs {
        state.slots.insert(*id, Slot::Deleted(lamport));
    }
    Execution {
        digest: candidate.digest,
        gas,
        lamport,
        changes,
        deleted_shared_inputs,
        read_only_shared,
        failed,
    }
}

/// A coin object at `version`; its digest is a function of id, version and
/// owner, so every validator's execution produces the same reference.
pub fn coin(id: ObjectId, version: Version, owner: Owner) -> Object {
    Object::with_id_owner_version_for_testing(id, version, owner)
}

/// The one package a history can publish: the Move standard library at
/// `version`, the only package object that can be built without compiling
/// modules. Its id is fixed.
pub const PACKAGE_ID: ObjectId = ObjectId::new([
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
]);

pub fn package(version: Version) -> Object {
    static MODULES: OnceLock<Vec<CompiledModule>> = OnceLock::new();
    let modules = MODULES
        .get_or_init(|| iota_framework::BuiltInFramework::get_package_by_id(&PACKAGE_ID).modules());
    Object::new_system_package(modules, version, vec![], TransactionDigest::ZERO)
}

/// A digest that names no object, for candidates naming a wrong digest.
pub fn wrong_digest(seed: u8) -> ObjectDigest {
    ObjectDigest::new([seed; 32])
}
