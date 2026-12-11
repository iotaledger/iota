// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! [`CommitIndexedReader`], the reader for one commit. It holds the horizon
//! and the store handles, and takes each input through its read steps, from
//! the first read to a result.

use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    hash::Hash,
    sync::Arc,
};

use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{Address, ObjectId, ObjectReference, Owner, Version};
use iota_types::{
    account_abstraction::authenticator_function::{
        AuthenticatorFunctionRef, authenticator_function_ref_v1_from_dynamic_field_object,
        derive_authenticator_function_ref_v1_dynamic_field_id,
    },
    deny_list_v1::{coin_deny_list_v1_denial, coin_type_of_object_for_denylist_check},
    error::{IotaError, IotaResult, UserInputError},
    object::Object,
    storage::{
        BackingPackageStore, ObjectKey, ObjectStore, PackageObject,
        error::{Error as StorageError, Result as StorageResult},
    },
};
use once_cell::sync::OnceCell;
use parking_lot::Mutex;
use prometheus_filtered::IntCounter;

use super::{
    AccountVerdict, ClaimedAddressAtHorizon, DropKind, DropReason, DynamicFieldAtHorizon,
    KeptObject, MissingKind, MissingReason, OwnedVerdict, PackageVerdict, SharedVerdict,
    dynamic_field::{DynamicFieldReader, HighestRowLookup, RowLookup},
    owned::{
        LiveAtVersion, NeedBytes, NotAtVersion, OwnedReader, RowsAboveLookup, SharedNamedAsOwned,
        TablesLookup, TablesRecheck, classify_shared_named_as_owned,
    },
    package::{PackageLookup, PackageReader, PackageRowLookup},
    shared::{
        CreatedObjectLookup, DeletionRowLookup, DropCheck, ObjectAbsent, SharedReader,
        SharedTablesLookup, SharedTablesRecheck, TypeObjectLookup,
    },
};
use crate::{
    authority::authority_per_epoch_store::{
        AuthorityPerEpochStore, handler_object_state::CommitIndex,
    },
    execution_cache::ObjectCacheRead,
};

/// The horizon of `commit_index`: the highest commit whose rows validation at
/// `commit_index` relies on, which is the commit minus the protocol config's
/// horizon distance. The reader treats rows produced above it as missing, and
/// the handler waits until it is fully executed before validating.
pub fn horizon(protocol_config: &ProtocolConfig, commit_index: CommitIndex) -> CommitIndex {
    commit_index.saturating_sub(protocol_config.pcool_deterministic_validation_horizon_distance())
}

/// Reads inputs as of one consensus commit. Built once per commit and passed
/// to every transition that touches a store. A shared input, a package input
/// or a dynamic field read a second time at the commit gets the first read's
/// result, and so does the coin type of a shared input.
pub struct CommitIndexedReader {
    pub(super) cache: Arc<dyn ObjectCacheRead>,
    pub(super) epoch_store: Arc<AuthorityPerEpochStore>,
    /// The horizon, `C - K`.
    horizon: CommitIndex,
    /// One verdict per shared object and declared initial shared version at
    /// this commit. This is more than a saved read: a transaction and its Move
    /// authenticator can declare one shared object with different mutability,
    /// and [`iota_transaction_checks::checked_input_objects_union()`] asserts
    /// that both declarations got the same result.
    shared_verdicts: Verdicts<(ObjectId, Version), SharedVerdict>,
    package_verdicts: Verdicts<ObjectId, PackageVerdict>,
    dynamic_fields: Verdicts<ObjectId, DynamicFieldAtHorizon>,
    /// Only the type is kept, never the object it was read from: that
    /// object is the store's latest version, not an answer as of the horizon.
    shared_coin_types: Verdicts<(ObjectId, Version), Option<String>>,
}

/// The result of each read so far at a commit: the verdict of an input, a
/// dynamic field as of the horizon, or the coin type of a shared input. One
/// caller reads a key and every other caller of it, on any thread, waits for
/// that read and gets its result. A read that fails is not kept, so a later
/// caller reads again.
struct Verdicts<K, V> {
    results: Mutex<HashMap<K, Arc<OnceCell<V>>>>,
    /// Counts the calls answered without a read.
    reused: IntCounter,
}

impl<K: Eq + Hash, V: Clone> Verdicts<K, V> {
    fn new(reused: IntCounter) -> Self {
        Self {
            results: Mutex::new(HashMap::new()),
            reused,
        }
    }

    /// The result of `key`, from `read` when no caller has read it yet.
    fn get_or_read(&self, key: K, read: impl FnOnce() -> IotaResult<V>) -> IotaResult<V> {
        let result = self.results.lock().entry(key).or_default().clone();
        let mut read_here = false;
        let result = result.get_or_try_init(|| {
            read_here = true;
            read()
        })?;
        if !read_here {
            self.reused.inc();
        }
        Ok(result.clone())
    }
}

impl CommitIndexedReader {
    pub fn new(
        cache: Arc<dyn ObjectCacheRead>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        commit_index: CommitIndex,
    ) -> Self {
        let horizon = horizon(epoch_store.protocol_config(), commit_index);
        let reused = |kind| {
            epoch_store
                .metrics
                .consensus_handler_validation_reader_reused_verdicts
                .with_label_values(&[kind])
        };
        Self {
            shared_verdicts: Verdicts::new(reused("shared")),
            package_verdicts: Verdicts::new(reused("package")),
            dynamic_fields: Verdicts::new(reused("dynamic_field")),
            shared_coin_types: Verdicts::new(reused("shared_coin_type")),
            cache,
            epoch_store,
            horizon,
        }
    }

    /// Reads one owned or immutable input: the row at the named version, or
    /// without one the store and then, unless the store holds the named
    /// reference, the other rows of `id`. A keep from the row first reads the
    /// rows above it, and every keep loads the object. A storage error is
    /// returned as `Err`, never as a result.
    pub fn read_owned(&self, input: ObjectReference) -> IotaResult<OwnedVerdict> {
        // The row at the named version, when it exists, decides a drop or a
        // missing. A keep from it goes on to the rows above it.
        let no_tables_entry =
            match OwnedReader::start(input, self.horizon).read_handler_row(self)? {
                TablesLookup::LiveAtVersion(live_at_version) => {
                    return self.read_rows_above(live_at_version);
                }
                TablesLookup::Missing(reason) => return Ok(OwnedVerdict::Missing(reason)),
                TablesLookup::Drop(reason) => return Ok(OwnedVerdict::Drop(reason)),
                TablesLookup::NoEntry(no_tables_entry) => no_tables_entry,
            };

        // No row: read the store, keep its answer, and read the row once more
        // before using that answer.
        match no_tables_entry.read_store(self)?.reread_handler_row(self)? {
            TablesRecheck::LiveAtVersion(live_at_version) => self.read_rows_above(live_at_version),
            TablesRecheck::NeedBytes(need_bytes) => self.load_bytes(need_bytes),
            TablesRecheck::NotAtVersion(not_at_version) => self.read_other_rows(not_at_version),
            TablesRecheck::Missing(reason) => Ok(OwnedVerdict::Missing(reason)),
            TablesRecheck::Drop(reason) => Ok(OwnedVerdict::Drop(reason)),
        }
    }

    /// Drops a kept owned input when a row of `id` above it, produced at or
    /// below the horizon, shows it consumed. Otherwise loads its object.
    fn read_rows_above(
        &self,
        live_at_version: OwnedReader<LiveAtVersion>,
    ) -> IotaResult<OwnedVerdict> {
        self.decide_rows_above(live_at_version.read_rows_above(self)?)
    }

    /// With no row at the named version and another store answer, the other
    /// rows of `id` decide, so that a validator ahead of the horizon answers
    /// as one that is not.
    fn read_other_rows(
        &self,
        not_at_version: OwnedReader<NotAtVersion>,
    ) -> IotaResult<OwnedVerdict> {
        self.decide_rows_above(not_at_version.read_other_rows(self)?)
    }

    fn decide_rows_above(&self, lookup: RowsAboveLookup) -> IotaResult<OwnedVerdict> {
        match lookup {
            RowsAboveLookup::NeedBytes(need_bytes) => self.load_bytes(need_bytes),
            RowsAboveLookup::Missing(reason) => Ok(OwnedVerdict::Missing(reason)),
            RowsAboveLookup::Drop(reason) => Ok(OwnedVerdict::Drop(reason)),
        }
    }

    /// Reads one shared input declared at `initial_shared_version`: whether
    /// the object exists and is shared at that version. Its contents are not
    /// read. A drop is checked against the lowest row of `id`, so that a
    /// validator that executed the creation of `id` above the horizon answers
    /// as one that did not. A storage error is returned as `Err`, never as a
    /// result. The same input read again at this commit gets the same
    /// verdict without another read.
    pub fn read_shared(
        &self,
        id: ObjectId,
        initial_shared_version: Version,
    ) -> IotaResult<SharedVerdict> {
        self.shared_verdicts
            .get_or_read((id, initial_shared_version), || {
                self.read_shared_once(id, initial_shared_version)
            })
    }

    fn read_shared_once(
        &self,
        id: ObjectId,
        initial_shared_version: Version,
    ) -> IotaResult<SharedVerdict> {
        match self.read_shared_rows_and_store(id, initial_shared_version)? {
            SharedVerdict::Drop(reason) => Ok(
                match SharedReader::start_drop_check(
                    id,
                    initial_shared_version,
                    self.horizon,
                    reason,
                )
                .read_lowest_row(self)?
                {
                    DropCheck::Drop(reason) => SharedVerdict::Drop(reason),
                    DropCheck::Missing(reason) => SharedVerdict::Missing(reason),
                },
            ),
            verdict => Ok(verdict),
        }
    }

    fn read_shared_rows_and_store(
        &self,
        id: ObjectId,
        initial_shared_version: Version,
    ) -> IotaResult<SharedVerdict> {
        // The row at the declared initial shared version is the object's
        // creation row, and decides when it exists. One at or below the
        // horizon shows the object was created shared at that version, so
        // only whether the object still exists is left to check.
        let no_tables_entry = match SharedReader::start(id, initial_shared_version, self.horizon)
            .read_creation_row(self)?
        {
            SharedTablesLookup::Created(created) => {
                return match created.read_object(self)? {
                    CreatedObjectLookup::Exists => Ok(SharedVerdict::Exists),
                    CreatedObjectLookup::Absent(object_absent) => {
                        self.check_deletion(object_absent)
                    }
                };
            }
            SharedTablesLookup::Missing(reason) => return Ok(SharedVerdict::Missing(reason)),
            SharedTablesLookup::Drop(reason) => return Ok(SharedVerdict::Drop(reason)),
            SharedTablesLookup::NoEntry(no_tables_entry) => no_tables_entry,
        };

        // No creation row: read the latest object from the store, keep it, and
        // read the creation row once more before using it.
        match no_tables_entry
            .read_object(self)?
            .reread_creation_row(self)?
        {
            SharedTablesRecheck::Created(created) => match created.read_object(self)? {
                CreatedObjectLookup::Exists => Ok(SharedVerdict::Exists),
                CreatedObjectLookup::Absent(object_absent) => self.check_deletion(object_absent),
            },
            SharedTablesRecheck::Exists => Ok(SharedVerdict::Exists),
            SharedTablesRecheck::Missing(reason) => Ok(SharedVerdict::Missing(reason)),
            SharedTablesRecheck::Drop(reason) => Ok(SharedVerdict::Drop(reason)),
            SharedTablesRecheck::Absent(object_absent) => self.check_deletion(object_absent),
        }
    }

    /// Decides a shared input whose object is not in the store, from the
    /// highest row of `id`. Called after either read of the creation row.
    fn check_deletion(
        &self,
        object_absent: SharedReader<ObjectAbsent>,
    ) -> IotaResult<SharedVerdict> {
        Ok(match object_absent.read_deletion_row(self)? {
            DeletionRowLookup::Deleted(version, digest) => SharedVerdict::Deleted(version, digest),
            DeletionRowLookup::Drop(reason) => SharedVerdict::Drop(reason),
            DeletionRowLookup::Missing(reason) => SharedVerdict::Missing(reason),
        })
    }

    /// Reads one package input: whether it is visible at this commit. The
    /// store is read first, because a package input names no version, then
    /// the row. The package module doc explains the order. A storage error is
    /// returned as `Err`, never as a result, and so is an id that names a Move
    /// object (`UserInputError::MoveObjectAsPackage`). The same package read
    /// again at this commit gets the same verdict without another read.
    pub fn read_package(&self, id: ObjectId) -> IotaResult<PackageVerdict> {
        self.package_verdicts
            .get_or_read(id, || self.read_package_once(id))
    }

    fn read_package_once(&self, id: ObjectId) -> IotaResult<PackageVerdict> {
        let loaded = match PackageReader::start(id, self.horizon).read_package(self)? {
            PackageLookup::Loaded(loaded) => loaded,
            PackageLookup::Missing(reason) => return Ok(PackageVerdict::Missing(reason)),
        };
        Ok(match loaded.read_row(self)? {
            PackageRowLookup::Visible(package) => PackageVerdict::Visible(package),
            PackageRowLookup::Missing(reason) => PackageVerdict::Missing(reason),
        })
    }

    /// The object at exactly `key`, a version a validation at this commit
    /// keeps. Such a version was live at a horizon of this epoch, so it is in
    /// the live state or, once consumed and committed, in this epoch's
    /// historic objects bucket, which is not expired while the epoch runs. A
    /// miss is a storage error, which stops commit processing, or
    /// [`IotaError::EpochEnded`] once the epoch has ended, which abandons the
    /// commit.
    pub(super) fn load_kept_version(&self, key: &ObjectKey) -> IotaResult<Object> {
        let epoch = self.epoch_store.epoch();
        if let Some(object) = self
            .cache
            .try_get_object_by_key_with_historic_fallback(&key.0, key.1, epoch)?
        {
            return Ok(object);
        }
        if self.epoch_store.is_epoch_terminated() {
            return Err(IotaError::EpochEnded(epoch));
        }
        Err(IotaError::Storage(format!(
            "no bytes for {key:?} in the object store"
        )))
    }

    /// Loads the object of a kept input at exactly `(id, V)`. Takes the
    /// `NeedBytes` step, which only a keep result creates. An object with
    /// another digest drops the input: a keep through a row that replaced `V`
    /// has not compared the named digest yet. A shared object named as owned
    /// is decided from its creation row, see the owned module doc.
    fn load_bytes(&self, need_bytes: OwnedReader<NeedBytes>) -> IotaResult<OwnedVerdict> {
        let input = need_bytes.into_reference();
        let object = self.load_kept_version(&ObjectKey(input.object_id, input.version))?;
        if object.digest() != input.digest {
            return Ok(OwnedVerdict::Drop(DropReason(
                DropKind::StoreDigestMismatch,
            )));
        }
        if let Owner::Shared(initial) = object.owner {
            let creation_row = self
                .epoch_store
                .handler_processed_object(&ObjectKey(input.object_id, initial))?;
            return Ok(
                match classify_shared_named_as_owned(creation_row.as_ref(), self.horizon) {
                    SharedNamedAsOwned::Missing(reason) => OwnedVerdict::Missing(reason),
                    SharedNamedAsOwned::Drop(reason) => OwnedVerdict::Drop(reason),
                },
            );
        }
        Ok(OwnedVerdict::Keep(KeptObject(object)))
    }

    /// The dynamic field `id` as of the horizon, live or absent. The field
    /// must change only through its shared parent object, as a field of the
    /// coin deny list or an account's authenticator function field does.
    /// Storage errors propagate, and so does a version the read needs but the
    /// store no longer holds. The same field read again at this commit gets
    /// the same result without another read.
    pub fn read_dynamic_field(&self, id: ObjectId) -> IotaResult<DynamicFieldAtHorizon> {
        self.dynamic_fields
            .get_or_read(id, || self.read_dynamic_field_once(id))
    }

    fn read_dynamic_field_once(&self, id: ObjectId) -> IotaResult<DynamicFieldAtHorizon> {
        let mut lookup = match DynamicFieldReader::start(id, self.horizon).read_highest_row(self)? {
            HighestRowLookup::Row(lookup) => lookup,
            HighestRowLookup::NoRow(no_row) => {
                no_row.read_object(self)?.reread_highest_row(self)?
            }
        };
        loop {
            lookup = match lookup {
                RowLookup::NeedBytes(need_bytes) => return need_bytes.load_bytes(self),
                RowLookup::Decided(field) => return Ok(field),
                RowLookup::AboveHorizon(above) => above.read_row_below(self)?,
            };
        }
    }

    /// Reads the authenticator function field of the account `account_id` as
    /// of the horizon: [`AccountVerdict::Account`] with the field's object
    /// when the field was live at the horizon, [`AccountVerdict::Missing`]
    /// otherwise. Storage errors propagate.
    pub fn read_account(&self, account_id: ObjectId) -> IotaResult<AccountVerdict> {
        // Checking the field at the horizon is enough for receives. An object
        // can receive only while it is not an account, and a receive takes no
        // lock. So for an account whose field is live at the horizon, every
        // receive through it is at or below the horizon too, where the owned
        // input read sees what the receive consumed. The field changes only
        // through the account object, in the order of the commits that change
        // it, as `read_dynamic_field` requires.
        let field_id = derive_authenticator_function_ref_v1_dynamic_field_id(account_id)?;
        Ok(match self.read_dynamic_field(field_id)? {
            DynamicFieldAtHorizon::Live(field) => AccountVerdict::Account(field),
            DynamicFieldAtHorizon::Absent => {
                AccountVerdict::Missing(MissingReason(MissingKind::AuthenticatorFunctionNotFound))
            }
        })
    }

    /// Whether `address` was claimed as of the horizon: whether the
    /// authenticator function field that a `ClaimAccount` attaches to the
    /// account at that address was live at the horizon. Storage errors
    /// propagate.
    ///
    /// The field records the claim. Only `iota::account` can build the field's
    /// key, and it removes the field only to add it back in the same rotation.
    /// The account a claim creates is a `SmartAccount`, which is shared, lacks
    /// `store` and has no function that unpacks or deletes it, so the object
    /// stays too; the field is read so that the claim stays recorded even if a
    /// later version lets the object go. A field created above the horizon
    /// reads as absent, as on a validator that has not executed that commit;
    /// the claim that created it holds the address's lock, which
    /// post-consensus validation checks first.
    ///
    /// Almost every transaction asks this for its plain signers, and almost
    /// none of them was ever claimed, so an address whose field this
    /// validator's latest state holds neither live nor deleted is answered
    /// from the object cache, without reading the rows: every commit at or
    /// below the horizon is executed before the commit is validated, so the
    /// field was absent at the horizon too. Like the reads of owned inputs,
    /// this relies on the store holding every write of those commits. A
    /// deleted field takes the full read, so a later way to remove the field
    /// could not make validators answer differently.
    pub fn read_claimed_address(&self, address: Address) -> IotaResult<ClaimedAddressAtHorizon> {
        let field_id = derive_authenticator_function_ref_v1_dynamic_field_id(address)?;
        // The object read caches what it finds, an absent or deleted field
        // included, so the lookup of a deleted field after it is a cache hit.
        if self.cache.try_get_object(&field_id)?.is_none()
            && self
                .cache
                .try_get_latest_object_ref_or_tombstone(field_id)?
                .is_none()
        {
            if cfg!(debug_assertions) {
                // A storage error is left to the reads that need the rows.
                if let Ok(at_horizon) = self.read_claimed_address_at_horizon(address) {
                    assert_eq!(
                        at_horizon,
                        ClaimedAddressAtHorizon::NotClaimed,
                        "{address} has no authenticator function field in the latest state"
                    );
                }
            }
            return Ok(ClaimedAddressAtHorizon::NotClaimed);
        }
        self.read_claimed_address_at_horizon(address)
    }

    /// [`Self::read_claimed_address`] from the rows of the field.
    fn read_claimed_address_at_horizon(
        &self,
        address: Address,
    ) -> IotaResult<ClaimedAddressAtHorizon> {
        Ok(match self.read_account(ObjectId::from(address))? {
            AccountVerdict::Account(_) => ClaimedAddressAtHorizon::Claimed,
            AccountVerdict::Missing(_) => ClaimedAddressAtHorizon::NotClaimed,
        })
    }

    /// The authenticate function that `field`, the authenticator function
    /// field [`Self::read_account`] read for the account `account_id`, names,
    /// for the authenticator package deny check at the commit. A package this
    /// reader sees stays visible to it, so the check reads it again through
    /// this reader as its package store.
    ///
    /// On chain, the field can only be created from the package's metadata
    /// object, which exists only once the package is published, so a field
    /// live at the horizon names a package this reader sees. `None` when it
    /// does not, which only a field written directly to the store can cause;
    /// the deny check then skips the function.
    ///
    /// # Errors
    ///
    /// Storage errors, and a field that does not decode.
    pub fn visible_authenticator_function_ref(
        &self,
        account_id: ObjectId,
        field: &Object,
    ) -> IotaResult<Option<AuthenticatorFunctionRef>> {
        let function_ref =
            authenticator_function_ref_v1_from_dynamic_field_object(account_id, field)?
                .authenticator_function_ref;
        let package_id = match &function_ref {
            AuthenticatorFunctionRef::V1(v1) => v1.package.bytes,
        };
        Ok(match self.read_package(package_id)? {
            PackageVerdict::Visible(_) => Some(function_ref),
            PackageVerdict::Missing(_) => None,
        })
    }

    /// The coin type of the shared input `id` declared at
    /// `initial_shared_version`, as
    /// [`coin_type_of_object_for_denylist_check`] gives it. The input must be
    /// one [`Self::read_shared`] kept at this commit. The answer holds for
    /// the rest of the commit.
    ///
    /// # Errors
    ///
    /// Storage errors, and an input with neither a live object nor the
    /// version its deletion replaced.
    pub fn read_shared_coin_type(
        &self,
        id: ObjectId,
        initial_shared_version: Version,
    ) -> IotaResult<Option<String>> {
        // Reuse is correct because an object's type never changes, not
        // because of the horizon: the object is read at whatever version the
        // store holds.
        self.shared_coin_types
            .get_or_read((id, initial_shared_version), || {
                let object = self.read_shared_object_for_type(id, initial_shared_version)?;
                Ok(coin_type_of_object_for_denylist_check(&object))
            })
    }

    /// An object of the kept shared input `id` declared at
    /// `initial_shared_version`, for its type. Storage errors propagate, and
    /// so does an input with neither a live object nor the version its
    /// deletion replaced.
    fn read_shared_object_for_type(
        &self,
        id: ObjectId,
        initial_shared_version: Version,
    ) -> IotaResult<Object> {
        match SharedReader::start_type_read(id, initial_shared_version, self.horizon)
            .read_object(self)?
        {
            TypeObjectLookup::Live(object) => Ok(object),
            TypeObjectLookup::Deleted(deleted) => deleted.read_deletion_row(self)?.load_bytes(self),
        }
    }
}

/// The coin deny list as of a commit's horizon, for the deny check at the
/// commit. It reads through the commit's one reader, so every transaction in
/// the commit sees the same deny list. Only latest-object reads are answered:
/// reading an exact version through it is a storage error.
pub struct DenyListAtCommit<'a> {
    reader: &'a CommitIndexedReader,
    /// The reader's error behind the storage error the last failed read
    /// returned, which keeps only its text.
    reader_error: RefCell<Option<IotaError>>,
}

impl<'a> DenyListAtCommit<'a> {
    pub fn new(reader: &'a CommitIndexedReader) -> Self {
        Self {
            reader,
            reader_error: RefCell::new(None),
        }
    }

    /// [`coin_deny_list_v1_denial`] as of the horizon. A failed read returns
    /// the reader's own error, so the end of the epoch stays
    /// `IotaError::EpochEnded`.
    pub fn denial(
        &self,
        address: Address,
        coin_types: BTreeSet<String>,
    ) -> IotaResult<Option<UserInputError>> {
        coin_deny_list_v1_denial(address, coin_types, self)
            .map_err(|error| self.reader_error.take().unwrap_or(error))
    }
}

impl ObjectStore for DenyListAtCommit<'_> {
    fn try_get_object(&self, object_id: &ObjectId) -> StorageResult<Option<Object>> {
        self.reader
            .read_dynamic_field(*object_id)
            .map(|field| match field {
                DynamicFieldAtHorizon::Live(object) => Some(object),
                DynamicFieldAtHorizon::Absent => None,
            })
            .map_err(|error| {
                let storage_error = StorageError::custom(error.to_string());
                *self.reader_error.borrow_mut() = Some(error);
                storage_error
            })
    }

    fn try_get_object_by_key(
        &self,
        object_id: &ObjectId,
        version: Version,
    ) -> StorageResult<Option<Object>> {
        Err(StorageError::custom(format!(
            "the deny list at a commit reads no exact version, asked for {object_id} at {version}"
        )))
    }
}

/// Lets the deny checks load packages as of the commit. A package the reader
/// answers missing reads as absent, which the deny checks report as not
/// found. So validation runs the deny check of the commands only after every
/// package input has loaded, and gives the authenticator package check only
/// functions whose package this reader sees.
impl BackingPackageStore for CommitIndexedReader {
    fn get_package_object(&self, package_id: &ObjectId) -> IotaResult<Option<PackageObject>> {
        Ok(match self.read_package(*package_id)? {
            PackageVerdict::Visible(package) => Some(package),
            PackageVerdict::Missing(_) => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, sync::mpsc, thread, time::Duration};

    use super::*;

    /// A caller that arrives while another one reads the same key waits for
    /// that read. It does not finish before the read does, it does not read
    /// on its own, and it gets the read's result.
    #[test]
    fn a_caller_waits_for_a_read_in_progress() {
        let reused = IntCounter::new("reused", "calls answered without a read").unwrap();
        let verdicts = &Verdicts::<u8, u8>::new(reused.clone());
        let (read_started, started) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let (waiter_arriving, arrived) = mpsc::channel();

        thread::scope(|scope| {
            let reader = scope.spawn(move || {
                verdicts.get_or_read(7, || {
                    read_started.send(()).unwrap();
                    released.recv().unwrap();
                    Ok(3)
                })
            });
            started.recv().unwrap();
            let waiter = scope.spawn(move || {
                waiter_arriving.send(()).unwrap();
                verdicts.get_or_read(7, || panic!("a waiting caller must not read"))
            });
            arrived.recv().unwrap();
            // Nothing signals that the waiter has reached the read in
            // progress, so give it time to.
            thread::sleep(Duration::from_millis(50));
            // Asserted after the release, so a failure does not leave the
            // reader blocked.
            let finished_before_the_read = waiter.is_finished();

            release.send(()).unwrap();
            assert_eq!(reader.join().unwrap().unwrap(), 3);
            assert_eq!(waiter.join().unwrap().unwrap(), 3);
            assert!(!finished_before_the_read);
        });
        assert_eq!(reused.get(), 1);
    }

    /// A read that fails is not kept, so the next caller reads again. A read
    /// that succeeds is the last one for its input, and only a call answered
    /// without a read is counted.
    #[test]
    fn a_failed_read_is_read_again_and_a_verdict_is_read_once() {
        let reused = IntCounter::new("reused", "calls answered without a read").unwrap();
        let verdicts = Verdicts::<u8, u8>::new(reused.clone());
        let reads = Cell::new(0);
        let read = |result: IotaResult<u8>| {
            verdicts.get_or_read(7, || {
                reads.set(reads.get() + 1);
                result
            })
        };

        assert!(read(Err(IotaError::Storage("failed".to_string()))).is_err());
        assert_eq!((reads.get(), reused.get()), (1, 0));
        assert_eq!(read(Ok(3)).unwrap(), 3);
        assert_eq!((reads.get(), reused.get()), (2, 0));
        assert_eq!(read(Ok(9)).unwrap(), 3);
        assert_eq!((reads.get(), reused.get()), (2, 1));
    }
}
