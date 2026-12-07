// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashSet, sync::LazyLock};

use diesel::prelude::*;
use fastcrypto::hash::HashFunction;
use iota_sdk_move_types::iota_framework::{
    builtin_authenticator_functions::PublicKeyFieldName, dynamic_field::Field,
    public_key::PublicKey,
};
use iota_sdk_types::{Address, Identifier, MoveStruct, ObjectId, Owner, StructTag};
use iota_types::{crypto::DefaultHash, object::Object};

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
        let smart_accounts = smart_accounts_among(objects.iter().copied());
        objects
            .into_iter()
            .filter(|object| is_key_of_smart_account(object, &smart_accounts))
            .map(Self::from_key_field)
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
        let field_contents: Field<PublicKeyFieldName, PublicKey> =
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
            key_id: key_id(&field_contents.value).to_vec(),
        })
    }
}

/// Returns the hash of `public_key` that is stored as `key_id`:
/// blake2b256(scheme flag || raw public key bytes).
///
/// The flag is hashed for every scheme, unlike in the address of the key.
pub(crate) fn key_id(public_key: &PublicKey) -> [u8; 32] {
    let mut hasher = DefaultHash::default();
    hasher.update([public_key.scheme.flag]);
    hasher.update(&public_key.raw_bytes);
    hasher.finalize().digest
}

/// Returns the ids of the `SmartAccount` objects among `objects`.
pub(crate) fn smart_accounts_among<'a>(
    objects: impl IntoIterator<Item = &'a Object>,
) -> HashSet<ObjectId> {
    objects
        .into_iter()
        .filter(|object| struct_tag(object) == Some(&*SMART_ACCOUNT_TAG))
        .map(|object| object.id())
        .collect()
}

/// Returns the rows to delete from `smart_account_keys` based on all `removed` objects in a
/// batch.
///
/// Checking if parent is a `SmartAccount` is skipped, since deleting a nonexistent row is a
/// noop.
pub(crate) fn key_rows_to_delete<'a>(
    removed: impl IntoIterator<Item = &'a RemovedObject>,
) -> Vec<StoredDeletedObject> {
    removed
        .into_iter()
        .filter(|object| object.struct_tag() == Some(&*PUBLIC_KEY_FIELD_TAG))
        .map(StoredDeletedObject::from)
        .collect()
}

/// Returns the public key dynamic fields among `objects` that are attached to
/// one of `smart_accounts`.
pub(crate) fn keys_of_smart_accounts<'a>(
    objects: &'a [LiveObject],
    smart_accounts: &'a HashSet<ObjectId>,
) -> impl Iterator<Item = &'a LiveObject> {
    objects
        .iter()
        .filter(move |live| is_key_of_smart_account(live.object(), smart_accounts))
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
pub(crate) static PUBLIC_KEY_FIELD_TAG: LazyLock<StructTag> = LazyLock::new(|| {
    StructTag::new_dynamic_field(
        StructTag::new_public_key_field_name(),
        StructTag::new(
            Address::FRAMEWORK,
            Identifier::from_static("public_key"),
            Identifier::from_static("PublicKey"),
            Vec::new(),
        ),
    )
});

/// The struct tag of `0x2::smart_account::SmartAccount`.
pub(crate) static SMART_ACCOUNT_TAG: LazyLock<StructTag> = LazyLock::new(|| {
    StructTag::new(
        Address::FRAMEWORK,
        Identifier::from_static("smart_account"),
        Identifier::from_static("SmartAccount"),
        Vec::new(),
    )
});

#[cfg(test)]
mod tests {
    use iota_sdk_crypto::{secp256k1::Secp256k1PrivateKey, secp256r1::Secp256r1PrivateKey};
    use iota_sdk_types::{
        SignatureScheme,
        crypto::{MultisigCommittee, MultisigMember},
    };
    use rand::{SeedableRng, rngs::StdRng};

    use super::*;

    const ED25519_PK_HEX: &str = "cc62332e34bb2d5cd69f60efbb2a36cb916c7eb458301ea36636c4dbb012bd88";
    const SECP256K1_PK_HEX: &str =
        "02337cca2171fdbfcfd657fa59881f46269f1e590b5ffab6023686c7ad2ecc2c1c";
    const SECP256R1_PK_HEX: &str =
        "0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a";

    #[test]
    fn key_id_ed25519() {
        assert_eq!(
            key_id_hex(SignatureScheme::Ed25519, ED25519_PK_HEX),
            "43541042c153e0e498a08a8db868f1614c9366694fa730bd8a07fc5d7c931f0d"
        );
    }

    #[test]
    fn key_id_secp256k1() {
        assert_eq!(
            key_id_hex(SignatureScheme::Secp256k1, SECP256K1_PK_HEX),
            "2fecbdf2652b089c64d127158d388621fdbbd156533fbcca5a0082aa0d2939fa"
        );
    }

    #[test]
    fn key_id_secp256r1() {
        assert_eq!(
            key_id_hex(SignatureScheme::Secp256r1, SECP256R1_PK_HEX),
            "318f591092f10b67a81963954fb9539ea3919444417726be4e1b95ce44fe2fc0"
        );
    }

    #[test]
    fn key_id_passkey() {
        assert_eq!(
            key_id_hex(SignatureScheme::PasskeyAuthenticator, SECP256R1_PK_HEX),
            "a2f90cd2552d45ab5ba157dacf19597e2018108c6a80e4d7a4a5680d1542a7e8"
        );
    }

    #[test]
    fn key_id_multisig() {
        let mut rng = StdRng::from_seed([0; 32]);
        let secp256k1_member = Secp256k1PrivateKey::random_with(&mut rng);
        let secp256r1_member = Secp256r1PrivateKey::random_with(&mut rng);
        let committee = MultisigCommittee::new(
            vec![
                MultisigMember::new(secp256k1_member.public_key(), 1),
                MultisigMember::new(secp256r1_member.public_key(), 1),
            ],
            1,
        )
        .unwrap();
        let public_key = PublicKey::new_multisig(&committee).unwrap();
        assert_eq!(
            hex::encode(key_id(&public_key)),
            "7fb2f7fa92b6253f80e47fb799de337c124d0ce2032d3a4118fd99970f337052"
        );
    }

    #[test]
    fn key_id_differs_between_schemes_of_the_same_bytes() {
        assert_ne!(
            key_id_hex(SignatureScheme::Secp256r1, SECP256R1_PK_HEX),
            key_id_hex(SignatureScheme::PasskeyAuthenticator, SECP256R1_PK_HEX)
        );
    }

    /// Returns the hex encoded key id of the public key with the raw bytes
    /// `raw_hex` under `scheme`.
    fn key_id_hex(scheme: SignatureScheme, raw_hex: &str) -> String {
        let public_key = PublicKey::new_unchecked(scheme, hex::decode(raw_hex).unwrap());
        hex::encode(key_id(&public_key))
    }
}
