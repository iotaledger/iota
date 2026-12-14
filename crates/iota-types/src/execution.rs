// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    time::Duration,
};

use iota_sdk_types::{
    Argument, Event, ObjectData, ObjectDigest, ObjectId, ObjectReference, Owner, TransactionDigest,
    TransactionEffects, TypeTag, Version,
};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

use crate::{
    error::{ExecutionError, ExecutionErrorKind},
    gas::IotaGasStatus,
    inner_temporary_store::InnerTemporaryStore,
    object::{MoveStructExt, Object},
    storage::BackingPackageStore,
};

/// A type containing all of the information needed to work with a deleted
/// shared object in execution and when committing the execution effects of the
/// transaction. This holds:
/// 0. The object ID of the deleted shared object.
/// 1. The version of the shared object.
/// 2. Whether the object appeared as mutable (or owned) in the transaction, or as a read-only
///    shared object.
/// 3. The transaction digest of the previous transaction that used this shared object mutably or
///    took it by value.
pub type DeletedSharedObjectInfo = (ObjectId, Version, bool, TransactionDigest);

/// A sequence of information about deleted shared objects in the transaction's
/// inputs.
pub type DeletedSharedObjects = Vec<DeletedSharedObjectInfo>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SharedInput {
    Existing(ObjectReference),
    Deleted(DeletedSharedObjectInfo),
    Cancelled((ObjectId, Version)),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct DynamicallyLoadedObjectMetadata {
    pub version: Version,
    pub digest: ObjectDigest,
    pub owner: Owner,
    pub storage_rebate: u64,
    pub previous_transaction: TransactionDigest,
}

/// View of the store necessary to produce the layouts of types.
pub trait TypeLayoutStore: BackingPackageStore {}
impl<T> TypeLayoutStore for T where T: BackingPackageStore {}

#[derive(Debug)]
pub enum ExecutionResults {
    V1(ExecutionResultsV1),
}

/// Used by iota-execution v1 and above, to capture the execution results from
/// Move. The results represent the primitive information that can then be used
/// to construct both transaction effect V1.
#[derive(Debug, Default)]
pub struct ExecutionResultsV1 {
    /// All objects written regardless of whether they were mutated, created, or
    /// unwrapped.
    pub written_objects: BTreeMap<ObjectId, Object>,
    /// All objects that existed prior to this transaction, and are modified in
    /// this transaction. This includes any type of modification, including
    /// mutated, wrapped and deleted objects.
    pub modified_objects: BTreeSet<ObjectId>,
    /// All object IDs created in this transaction.
    pub created_object_ids: BTreeSet<ObjectId>,
    /// All object IDs deleted in this transaction.
    /// No object ID should be in both created_object_ids and
    /// deleted_object_ids.
    pub deleted_object_ids: BTreeSet<ObjectId>,
    /// All Move events emitted in this transaction.
    pub user_events: Vec<Event>,
}

pub type ExecutionResult = (
    // mutable_reference_outputs
    Vec<(Argument, Vec<u8>, TypeTag)>,
    // return_values
    Vec<(Vec<u8>, TypeTag)>,
);

/// What authenticating and then executing a transaction returns: the temporary
/// store, the gas status, the effects, the timings and the execution result,
/// plus the Move authentication error when that phase failed. The body's own
/// checks may replace that error in the effects.
pub type AuthenticateThenExecuteOutput<R> = (
    InnerTemporaryStore,
    IotaGasStatus,
    TransactionEffects,
    Vec<ExecutionTiming>,
    Result<R, ExecutionError>,
    Option<ExecutionErrorKind>,
);

/// Called by `authenticate_then_execute_transaction_to_effects` once the Move
/// authenticators have passed, before the transaction body runs. An error
/// fails the transaction there and the body does not run. The effects carry
/// the error, unless charging for the inputs or a check on them fails after
/// it; then they carry that failure.
pub type BeforeBody<'a> = dyn FnMut() -> Result<(), ExecutionError> + 'a;

/// Returns the error wrapped in an [`ExecutionErrorKind::MoveAuthentication`]
/// status, the way the engine reports a failed authentication when the
/// protocol feature flag `report_move_authentication_error` is on, so the
/// authenticator's own failure can be matched. Any other kind is returned as
/// it is.
pub fn unwrap_move_authentication_error(kind: &ExecutionErrorKind) -> &ExecutionErrorKind {
    match kind {
        ExecutionErrorKind::MoveAuthentication { error } => error.as_ref(),
        kind => kind,
    }
}

/// Whether `kind` says the execution was canceled rather than failed: canceled
/// at the consensus commit because of shared object congestion, execution
/// worker congestion or unavailable randomness, or denied by
/// [`is_certificate_denied()`]. A Move authentication never reports a denial:
/// its input checks skip the deny list, which applies after authentication. A
/// kind wrapped in an [`ExecutionErrorKind::MoveAuthentication`] status must
/// be unwrapped first with [`unwrap_move_authentication_error()`].
pub fn is_cancellation(kind: &ExecutionErrorKind) -> bool {
    matches!(
        kind,
        ExecutionErrorKind::CertificateDenied
            | ExecutionErrorKind::ExecutionCanceledDueToSharedObjectCongestion { .. }
            | ExecutionErrorKind::ExecutionCanceledDueToSharedObjectCongestionV2 { .. }
            | ExecutionErrorKind::ExecutionCanceledDueToExecutionWorkerCongestion { .. }
            | ExecutionErrorKind::ExecutionCanceledDueToRandomnessUnavailable
    )
}

/// Whether `kind` is an invariant violation of the execution layer or of the
/// Move VM: an internal error, not a failure the transaction caused. A kind
/// wrapped in an [`ExecutionErrorKind::MoveAuthentication`] status must be
/// unwrapped first with [`unwrap_move_authentication_error()`].
pub fn is_any_invariant_violation(kind: &ExecutionErrorKind) -> bool {
    matches!(
        kind,
        ExecutionErrorKind::InvariantViolation | ExecutionErrorKind::VmInvariantViolation
    )
}

impl ExecutionResultsV1 {
    pub fn drop_writes(&mut self) {
        self.written_objects.clear();
        self.modified_objects.clear();
        self.created_object_ids.clear();
        self.deleted_object_ids.clear();
        self.user_events.clear();
    }

    pub fn merge_results(&mut self, new_results: Self) {
        self.written_objects.extend(new_results.written_objects);
        self.modified_objects.extend(new_results.modified_objects);
        self.created_object_ids
            .extend(new_results.created_object_ids);
        self.deleted_object_ids
            .extend(new_results.deleted_object_ids);
        self.user_events.extend(new_results.user_events);
    }

    pub fn update_version_and_previous_tx(
        &mut self,
        lamport_version: Version,
        prev_tx: TransactionDigest,
        input_objects: &BTreeMap<ObjectId, Object>,
    ) {
        for (id, obj) in self.written_objects.iter_mut() {
            // TODO: We can now get rid of the following logic by passing in lamport version
            // into the execution layer, and create new objects using the lamport version
            // directly.

            // Update the version for the written object.
            match &mut obj.data {
                ObjectData::Struct(obj) => {
                    // Move objects all get the transaction's lamport timestamp
                    obj.increment_version_to(lamport_version);
                }

                ObjectData::Package(pkg) => {
                    // Modified packages get their version incremented (this is a special case that
                    // only applies to system packages).  All other packages can only be created,
                    // and they are left alone.
                    if self.modified_objects.contains(id) {
                        debug_assert!(id.is_system_package());
                        pkg.increment_version()
                            .expect("package version should never overflow");
                    }
                }

                _ => unimplemented!(
                    "a new ObjectData enum variant was added and needs to be handled"
                ),
            }

            // Record the version that the shared object was created at in its owner field.
            // Note, this only works because shared objects must be created as
            // shared (not created as owned in one transaction and later
            // converted to shared in another).
            if let Owner::Shared(initial_shared_version) = &mut obj.owner {
                if self.created_object_ids.contains(id) {
                    assert_eq!(
                        *initial_shared_version,
                        Version::default(),
                        "Initial version should be blank before this point for {id}",
                    );
                    *initial_shared_version = lamport_version;
                }

                // Update initial_shared_version for reshared objects
                if let Some(previous_initial_shared_version) = input_objects
                    .get(id)
                    .and_then(|obj| obj.owner.as_opt_shared())
                {
                    debug_assert!(!self.created_object_ids.contains(id));
                    debug_assert!(!self.deleted_object_ids.contains(id));
                    debug_assert!(
                        *initial_shared_version == Version::default()
                            || *initial_shared_version == *previous_initial_shared_version
                    );

                    *initial_shared_version = *previous_initial_shared_version;
                }
            }

            obj.previous_transaction = prev_tx;
        }
    }
}

pub enum ExecutionTiming {
    Success(Duration),
    Abort(Duration),
}
pub type ResultWithTimings<R, E> = Result<(R, Vec<ExecutionTiming>), (E, Vec<ExecutionTiming>)>;

/// If a transaction digest shows up in this list, when executing such
/// transaction, we will always return `ExecutionError::CertificateDenied`
/// without executing it (but still do gas smashing). Because this list is not
/// gated by protocol version, there are a few important criteria for adding a
/// digest to this list:
/// 1. The certificate must be causing all validators to either panic or hang forever
///    deterministically.
/// 2. If we ever ship a fix to make it no longer panic or hang when executing such transaction, we
///    must make sure the transaction is already in this list. Otherwise nodes running the newer
///    version without these transactions in the list will generate forked result.
///
/// Below is a scenario of when we need to use this list:
/// 1. We detect that a specific transaction is causing all validators to either panic or hang
///    forever deterministically.
/// 2. We push a CertificateDenyConfig to deny such transaction to all validators asap.
/// 3. To make sure that all fullnodes are able to sync to the latest version, we need to add the
///    transaction digest to this list as well asap, and ship this binary to all fullnodes, so that
///    they can sync past this transaction.
/// 4. We then can start fixing the issue, and ship the fix to all nodes.
/// 5. Unfortunately, we can't remove the transaction digest from this list, because if we do so,
///    any future node that sync from genesis will fork on this transaction. We may be able to
///    remove it once we have stable snapshots and the binary has a minimum supported protocol
///    version past the epoch.
pub fn get_denied_certificates() -> &'static HashSet<TransactionDigest> {
    static DENIED_CERTIFICATES: Lazy<HashSet<TransactionDigest>> = Lazy::new(|| HashSet::from([]));
    Lazy::force(&DENIED_CERTIFICATES)
}

pub fn is_certificate_denied(
    transaction_digest: &TransactionDigest,
    certificate_deny_set: &HashSet<TransactionDigest>,
) -> bool {
    certificate_deny_set.contains(transaction_digest)
        || get_denied_certificates().contains(transaction_digest)
}
