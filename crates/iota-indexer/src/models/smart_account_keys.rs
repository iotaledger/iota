// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashSet, sync::LazyLock};

use diesel::prelude::*;
use iota_sdk_move_types::iota_framework::dynamic_field::Field;
use iota_sdk_types::{Address, Identifier, MoveStruct, ObjectId, Owner, StructTag};
use iota_types::{
    account_abstraction::builtin_authenticator_functions::PublicKeyFieldName,
    move_public_key::MovePublicKey, object::Object,
};

use crate::{
    errors::IndexerError,
    ingestion::common::prepare::{LiveObject, RemovedObject},
    models::objects::StoredDeletedObject,
    schema::smart_account_keys,
};

/// A public key dynamic field `Field<PublicKeyFieldName, PublicKey>` that is
/// attached to a `SmartAccount` object, with the hash of the public key it
/// contains.
#[derive(Queryable, Insertable, Debug, Identifiable, Clone, PartialEq, Eq)]
#[diesel(table_name = smart_account_keys, primary_key(object_id))]
pub struct StoredSmartAccountKey {
    /// The id of the dynamic field that contains a key.
    pub object_id: Vec<u8>,
    /// Object version of the dynamic field.
    pub object_version: i64,
    /// The id of `SmartAccount` the field is attached to.
    pub account_id: Vec<u8>,
    /// Hash of public key that is stored in the dynamic field:
    /// blake2b256(scheme flag || raw public key bytes).
    pub key_id: Vec<u8>,
}

impl StoredSmartAccountKey {
    /// Returns the ids of the `SmartAccount` objects among `objects`.
    pub(crate) fn smart_account_ids<'a>(
        objects: impl IntoIterator<Item = &'a Object>,
    ) -> HashSet<ObjectId> {
        objects
            .into_iter()
            .filter(|object| struct_tag(object) == Some(&*SMART_ACCOUNT_TAG))
            .map(|object| object.id())
            .collect()
    }

    /// Returns the rows for the public key dynamic fields in `objects` that
    /// are attached to a `SmartAccount` object.
    ///
    /// Attaching, replacing or removing a dynamic field mutates the object it
    /// is attached to, so the parent `SmartAccount` objects are expected to be present in the same
    /// `objects` batch. Public keys attached to objects other than `SmartAccount` are
    /// filtered out.
    ///
    /// # Errors
    /// Fails if a key field does not decode as a public key, see
    /// [`Self::from_key_field`].
    pub(crate) fn from_objects<'a>(
        objects: impl IntoIterator<Item = &'a Object>,
    ) -> Result<Vec<Self>, IndexerError> {
        let objects: Vec<&Object> = objects.into_iter().collect();
        let smart_accounts = Self::smart_account_ids(objects.iter().copied());
        objects
            .into_iter()
            .filter(|object| is_key_of_smart_account(object, &smart_accounts))
            .map(Self::from_key_field)
            .collect()
    }

    /// Returns the rows to delete from `smart_account_keys` based on all `removed` objects in a
    /// batch.
    ///
    /// Checking if parent is a `SmartAccount` is skipped, since deleting a nonexistent row is a
    /// noop.
    pub(crate) fn deletions<'a>(
        removed: impl IntoIterator<Item = &'a RemovedObject>,
    ) -> Vec<StoredDeletedObject> {
        removed
            .into_iter()
            .filter(|object| object.struct_tag() == Some(&*PUBLIC_KEY_FIELD_TAG))
            .map(StoredDeletedObject::from)
            .collect()
    }

    /// Returns the row for `field`, a public key dynamic field
    /// `Field<PublicKeyFieldName, PublicKey>` that is known to be attached to a
    /// `SmartAccount` object.
    ///
    /// # Errors
    /// Fails if the field is not attached to an object or its contents do not
    /// decode as a public key.
    pub(crate) fn from_key_field(field: &Object) -> Result<Self, IndexerError> {
        let Owner::Object(account_id) = field.owner() else {
            return Err(IndexerError::DynamicField(format!(
                "public key dynamic field {} is not attached to an object, its owner is {:?}",
                field.id(),
                field.owner()
            )));
        };
        let field_contents: Field<PublicKeyFieldName, MovePublicKey> =
            bcs::from_bytes(field.data.as_struct().contents()).map_err(|e| {
                IndexerError::DynamicField(format!(
                    "public key dynamic field {} does not decode: {e}",
                    field.id()
                ))
            })?;
        Ok(Self {
            object_id: field.id().as_bytes().to_vec(),
            object_version: field.version().as_u64() as i64,
            account_id: account_id.as_bytes().to_vec(),
            key_id: field_contents.value.key_id().to_vec(),
        })
    }
}

/// Returns the public key dynamic fields among `objects` that are attached to
/// one of `smart_accounts`.
pub(crate) fn keys_of_smart_accounts(
    objects: &[LiveObject],
    smart_accounts: &HashSet<ObjectId>,
) -> Vec<LiveObject> {
    objects
        .iter()
        .filter(|live| is_key_of_smart_account(live.object(), smart_accounts))
        .cloned()
        .collect()
}

fn struct_tag(object: &Object) -> Option<&StructTag> {
    object.data.as_opt_struct().map(MoveStruct::struct_tag)
}

/// Returns whether `object` is a public key dynamic field attached to one of
/// `smart_accounts`.
fn is_key_of_smart_account(object: &Object, smart_accounts: &HashSet<ObjectId>) -> bool {
    struct_tag(object) == Some(&*PUBLIC_KEY_FIELD_TAG)
        && matches!(object.owner(), Owner::Object(account_id) if smart_accounts.contains(account_id))
}

/// The struct tag of `Field<PublicKeyFieldName, PublicKey>`, the public key
/// dynamic field of a `SmartAccount`.
pub(crate) static PUBLIC_KEY_FIELD_TAG: LazyLock<StructTag> =
    LazyLock::new(|| StructTag::new_dynamic_field(PublicKeyFieldName::tag(), MovePublicKey::tag()));

/// The struct tag of `0x2::smart_account::SmartAccount`.
pub(crate) static SMART_ACCOUNT_TAG: LazyLock<StructTag> = LazyLock::new(|| {
    StructTag::new(
        Address::FRAMEWORK,
        Identifier::from_static("smart_account"),
        Identifier::from_static("SmartAccount"),
        Vec::new(),
    )
});
