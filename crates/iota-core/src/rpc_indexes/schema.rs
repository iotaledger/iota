// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The unified RPC index store's schema: the tables both the JSON-RPC and
//! gRPC read surfaces share, and the history tables that live in per-epoch
//! column families (see [`super`]).

use std::{
    collections::{BTreeSet, HashMap, hash_map::Entry},
    hash::Hasher,
    ops::Bound,
    sync::{Arc, LazyLock},
};

use iota_sdk_move_types::iota_framework::{
    builtin_authenticator_functions::PublicKeyFieldName,
    display::{Display, VersionUpdated},
    dynamic_field::Field,
    public_key::PublicKey,
    vec_map::VecMap,
};
use iota_sdk_types::{
    Address, Event, ObjectId, ObjectReference, Owner, StructTag, TransactionDigest,
    TransactionEffects, TransactionEvents, TransactionEventsDigest, TypeTag, Version,
};
use iota_types::{
    base_types::TxSequenceNumber,
    committee::EpochId,
    effects::{TransactionEffectsAPI, TransactionEffectsExt},
    error::IotaResult,
    messages_checkpoint::CheckpointSequenceNumber,
    move_package::MovePackageExt,
    object::Object,
    storage::{DynamicFieldKey, OwnedObjectCursor, PackageVersionInfo, PackageVersionKey},
    transaction::{TransactionAPI, TransactionEnvelope},
};
use move_core_types::{
    account_address::AccountAddress, identifier::Identifier, language_storage::ModuleId,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tracing::error;
use typed_store::{
    DBMapUtils, TypedStoreError,
    database::Database,
    rocks::{DBBatch, DBMap, ReadWriteOptions, TaggedDBMap},
};

use crate::epoch_buckets::{BucketReopen, bucket_metrics_label};

/// The API groups whose read surface the unified store can serve. The
/// enabled set is recorded in `MetadataInfo`, so enabling a group rebuilds
/// the store.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum IndexGroup {
    JsonRpc,
    Grpc,
}

/// Whether a store serving `groups` maintains the tables shared by the JSON-RPC
/// and gRPC groups. Both groups maintain `display` and `account_key`, so the
/// per-table gates below share this membership while staying distinct, in case
/// a future group maintains one table but not the other.
fn maintains_shared_tables(groups: &BTreeSet<IndexGroup>) -> bool {
    groups.contains(&IndexGroup::JsonRpc) || groups.contains(&IndexGroup::Grpc)
}

/// Whether a store serving `groups` maintains the shared `display` table, so
/// every write path that fills `display` gates on this rather than on a single
/// group.
pub(super) fn maintains_display(groups: &BTreeSet<IndexGroup>) -> bool {
    maintains_shared_tables(groups)
}

/// Whether a store serving `groups` maintains the shared `account_key` table,
/// so every write path that fills `account_key` gates on this rather than on a
/// single group.
pub(super) fn maintains_account_key(groups: &BTreeSet<IndexGroup>) -> bool {
    maintains_shared_tables(groups)
}

/// A singleton stored in the `meta` table.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct MetadataInfo {
    /// Version of the database.
    pub(super) version: u64,
    /// The API groups whose tables this store maintains. An enabled group
    /// missing here triggers a full re-index.
    pub(super) groups: BTreeSet<IndexGroup>,
}

/// Subdirectory of the node's database path holding the unified RPC index
/// store.
pub const RPC_INDEXES_DIR: &str = "rpc_indexes";

/// Bump this when changing the serialization format or layout of an
/// existing table. A version mismatch triggers a full re-index via
/// `needs_to_do_initialization`.
pub(super) const CURRENT_DB_VERSION: u64 = 2;

/// Prefix of the per-epoch history column families; a bucket's family is
/// `{prefix}{epoch}`. On-disk names are the ground truth for which buckets
/// exist.
pub(super) const HISTORY_CF_PREFIX: &str = "hist_rpc_e";

/// The directory of each epoch, under the historic root, that the
/// history buckets keep their files in.
pub(super) const HISTORY_BUCKET_DIR: &str = "indexes";

// The tag a history table's keys carry inside its bucket's column family.
// Do not reuse a tag for a different table: mark it retired in a comment
// instead. Public for the database inspection tooling.
pub const DB_PREFIX_HISTORIC_TX_ORDER: u8 = 0;
pub const DB_PREFIX_HISTORIC_TXS_SEQ: u8 = 1;
pub const DB_PREFIX_HISTORIC_TXS_FROM_ADDR: u8 = 2;
pub const DB_PREFIX_HISTORIC_TXS_TO_ADDR: u8 = 3;
pub const DB_PREFIX_HISTORIC_TXS_BY_INPUT_OBJECT_ID: u8 = 4;
pub const DB_PREFIX_HISTORIC_TXS_BY_MUTATED_OBJECT_ID: u8 = 5;
pub const DB_PREFIX_HISTORIC_TXS_BY_MOVE_FUNCTION: u8 = 6;
pub const DB_PREFIX_HISTORIC_EVENT_ORDER: u8 = 7;
pub const DB_PREFIX_HISTORIC_EVENT_BY_MOVE_MODULE: u8 = 8;
pub const DB_PREFIX_HISTORIC_EVENT_BY_MOVE_EVENT: u8 = 9;
pub const DB_PREFIX_HISTORIC_EVENT_BY_EVENT_MODULE: u8 = 10;
pub const DB_PREFIX_HISTORIC_EVENT_BY_SENDER: u8 = 11;
pub const DB_PREFIX_HISTORIC_EVENT_BY_TIME: u8 = 12;

/// The column-family name of `epoch`'s history bucket.
pub fn history_cf_name(epoch: EpochId) -> String {
    crate::epoch_buckets::bucket_cf_name(HISTORY_CF_PREFIX, epoch)
}

/// The epoch of a history column family, `None` for other names.
pub fn history_cf_epoch(cf_name: &str) -> Option<EpochId> {
    crate::epoch_buckets::bucket_cf_epoch(HISTORY_CF_PREFIX, cf_name)
}

#[derive(Default, Copy, Clone, Debug, Eq, PartialEq)]
pub struct TotalBalance {
    pub balance: i128,
    pub num_coins: i64,
}

/// Hash-based owner index key with fixed-size layout for correct RocksDB
/// byte-order iteration.
///
/// ## Sort order (bincode big-endian serialization)
///
/// Keys are ordered by `(owner, object_type_identifier, object_type_params,
/// inverted_balance, object_id)`.
///
/// `inverted_balance` is `None` for non-coin objects and `Some(!balance)` for
/// coins. When serialized, `None` sorts before `Some(...)`, so **non-coin
/// objects sort before coins** within the same `(owner, type_id, type_params)`
/// group. Among coins, `!balance` inverts the natural order so that **higher
/// balances sort first** (richest first).
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct OwnerIndexKey {
    pub owner: Address,
    pub object_type_identifier: u64,
    pub object_type_params: u64,
    pub inverted_balance: Option<u64>,
    pub object_id: ObjectId,
}

impl OwnerIndexKey {
    /// The key at `cursor`'s position among `owner`'s rows.
    pub(super) fn for_cursor(owner: Address, cursor: &OwnedObjectCursor) -> Self {
        Self {
            owner,
            object_type_identifier: cursor.object_type_identifier,
            object_type_params: cursor.object_type_params,
            inverted_balance: cursor.inverted_balance,
            object_id: cursor.object_id,
        }
    }
}

impl From<&OwnerIndexKey> for OwnedObjectCursor {
    /// The cursor naming a row's position, so a caller can resume after it.
    fn from(key: &OwnerIndexKey) -> Self {
        Self {
            object_type_identifier: key.object_type_identifier,
            object_type_params: key.object_type_params,
            inverted_balance: key.inverted_balance,
            object_id: key.object_id,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnerIndexInfo {
    pub object_type: StructTag,
    pub version: Version,
}

/// Type filter for the owner index's range scan.
///
/// - `None` — all objects for the owner.
/// - `BaseType` — all objects whose `address::module::name` matches (e.g. all `Coin<*>`).
///   Post-filters hash collisions via `tag`.
/// - `ExactType` — only objects of the exact `StructTag` (e.g. `Coin<IOTA>`). Post-filters hash
///   collisions via `tag`.
#[derive(Clone)]
pub(crate) enum OwnerTypeFilter {
    None,
    BaseType {
        id_hash: u64,
        tag: StructTag,
    },
    ExactType {
        id_hash: u64,
        params_hash: u64,
        tag: StructTag,
    },
}

impl OwnerTypeFilter {
    /// Construct an `OwnerTypeFilter` from an optional `StructTag` filter.
    ///
    /// If `None`, returns `OwnerTypeFilter::None`. If `Some(tag)` with no
    /// type params, returns `OwnerTypeFilter::BaseType`. If `Some(tag)`
    /// with type params, returns `OwnerTypeFilter::ExactType`.
    pub(crate) fn from_struct_tag(tag: Option<&StructTag>) -> Self {
        if let Some(tag) = tag {
            if tag.type_params().is_empty() {
                Self::BaseType {
                    id_hash: hash_type_identifier(tag),
                    tag: tag.clone(),
                }
            } else {
                Self::ExactType {
                    id_hash: hash_type_identifier(tag),
                    params_hash: hash_type_params(tag),
                    tag: tag.clone(),
                }
            }
        } else {
            Self::None
        }
    }
}

fn hash_type_identifier(tag: &StructTag) -> u64 {
    let mut hasher = twox_hash::XxHash64::with_seed(0);
    hasher.write(tag.address().as_ref());
    hasher.write(tag.module().as_bytes());
    hasher.write(tag.name().as_bytes());
    hasher.finish()
}

fn hash_type_params(tag: &StructTag) -> u64 {
    let mut hasher = twox_hash::XxHash64::with_seed(1);
    let bytes = bcs::to_bytes(&tag.type_params()).expect("type_params serialization cannot fail");
    hasher.write(&bytes);
    hasher.finish()
}

/// Compute the lower and upper `OwnerIndexKey` bounds of a range scan,
/// narrowed by `type_filter`. The upper bound is exclusive.
///
/// With a `cursor`, the lower bound excludes the cursor's own position, so a
/// page resumes strictly after it whether or not that row still exists. A
/// cursor below `type_filter`'s range, which a client can forge, starts at the
/// range instead, so the scan never walks the owner's rows of other types.
/// `cursor`'s own `owner` is ignored in favor of `owner`.
pub(super) fn owner_bounds(
    owner: Address,
    cursor: Option<&OwnerIndexKey>,
    filter: &OwnerTypeFilter,
) -> (Bound<OwnerIndexKey>, OwnerIndexKey) {
    let (lower_id, upper_id, lower_params, upper_params) = match filter {
        OwnerTypeFilter::None => (0, u64::MAX, 0, u64::MAX),
        OwnerTypeFilter::BaseType { id_hash, .. } => (*id_hash, *id_hash, 0, u64::MAX),
        OwnerTypeFilter::ExactType {
            id_hash,
            params_hash,
            ..
        } => (*id_hash, *id_hash, *params_hash, *params_hash),
    };
    let range_start = OwnerIndexKey {
        owner,
        object_type_identifier: lower_id,
        object_type_params: lower_params,
        inverted_balance: None,
        object_id: ObjectId::ZERO,
    };
    let lower_bound = match cursor {
        Some(c) if OwnerIndexKey { owner, ..*c } >= range_start => {
            Bound::Excluded(OwnerIndexKey { owner, ..*c })
        }
        _ => Bound::Included(range_start),
    };

    let upper_bound = OwnerIndexKey {
        owner,
        object_type_identifier: upper_id,
        object_type_params: upper_params,
        inverted_balance: Some(u64::MAX),
        object_id: ObjectId::MAX,
    };

    (lower_bound, upper_bound)
}

impl OwnerIndexKey {
    /// The key and value an address-owned `object` occupies in the owner
    /// index, or `None` when `object` has no Move type (e.g. a package).
    pub(crate) fn for_object(
        owner: Address,
        object: &Object,
    ) -> Option<(OwnerIndexKey, OwnerIndexInfo)> {
        let struct_tag: StructTag = object.data.opt_object_type()?.clone().into();
        let id_hash = hash_type_identifier(&struct_tag);
        let params_hash = hash_type_params(&struct_tag);

        // For coins, extract the balance for inverted sorting (richest first).
        let inverted_balance = if object.is_coin() {
            let balance = object
                .as_coin_maybe()
                .map(|c| c.balance.value())
                .unwrap_or(0);
            Some(!balance)
        } else {
            None
        };

        let key = OwnerIndexKey {
            owner,
            object_type_identifier: id_hash,
            object_type_params: params_hash,
            inverted_balance,
            object_id: object.id(),
        };
        let info = OwnerIndexInfo {
            object_type: struct_tag,
            version: object.version(),
        };
        Some((key, info))
    }
}

/// Key of the `coin` table: regulated coin metadata, one entry per coin
/// type.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct CoinIndexKey {
    pub(super) coin_type: StructTag,
}

/// Coin index value with regulated coin metadata.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub(crate) struct CoinIndexInfo {
    pub(super) coin_metadata_object_id: Option<ObjectId>,
    pub(super) treasury_object_id: Option<ObjectId>,
    pub(super) regulated_coin_metadata_object_id: Option<ObjectId>,
    pub(super) coin_manager_object_id: Option<ObjectId>,
}

impl CoinIndexInfo {
    /// Fills in the object ids `self` does not have yet from `other`.
    pub(super) fn merge(&mut self, other: Self) {
        self.coin_metadata_object_id = self
            .coin_metadata_object_id
            .or(other.coin_metadata_object_id);
        self.treasury_object_id = self.treasury_object_id.or(other.treasury_object_id);
        self.regulated_coin_metadata_object_id = self
            .regulated_coin_metadata_object_id
            .or(other.regulated_coin_metadata_object_id);
        self.coin_manager_object_id = self.coin_manager_object_id.or(other.coin_manager_object_id);
    }
}

/// Adds `info` to the coin metadata gathered so far, merging it into an
/// entry that is already there.
pub(super) fn merge_coin_into(
    index: &mut HashMap<CoinIndexKey, CoinIndexInfo>,
    key: CoinIndexKey,
    info: CoinIndexInfo,
) {
    match index.entry(key) {
        Entry::Occupied(mut occupied) => occupied.get_mut().merge(info),
        Entry::Vacant(vacant) => {
            vacant.insert(info);
        }
    }
}

/// Key of the `display` table: one entry per type that has a published
/// Display template.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct DisplayIndexKey {
    pub(super) object_type: StructTag,
}

/// Display index value: the `Display<T>` object the template came from, its
/// version, and the template as `(field, template)` pairs in publication order.
/// The object id lets the seed tell one `Display<T>` of a type from another, so
/// it never overwrites the event path's row with a different object's template.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub(crate) struct DisplayIndexInfo {
    pub(super) object_id: ObjectId,
    pub(super) version: u16,
    pub(super) fields: Vec<(String, String)>,
}

/// The display row `event` contributes, when it is a
/// `DisplayVersionUpdatedEvent<T>`; keyed by the displayed type `T`.
pub(super) fn try_create_display_index_info(
    event: &Event,
) -> Option<(DisplayIndexKey, DisplayIndexInfo)> {
    if !event.struct_tag.is_display_version_updated() {
        return None;
    }
    let [TypeTag::Struct(object_type)] = event.struct_tag.type_params() else {
        return None;
    };
    let display_event: VersionUpdated<()> = bcs::from_bytes(&event.contents).ok()?;
    let fields: VecMap<String, String> = display_event.fields.try_into().ok()?;
    let fields = fields
        .contents
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect();

    Some((
        DisplayIndexKey {
            object_type: (**object_type).clone(),
        },
        DisplayIndexInfo {
            object_id: display_event.id.bytes,
            version: display_event.version,
            fields,
        },
    ))
}

/// The display row a live `0x2::display::Display<T>` object contributes, keyed
/// by the displayed type `T`.
///
/// Lets a rebuild or a formal-snapshot restore seed the display table from the
/// live object set, which a node keeps even after pruning the checkpoints that
/// carried the `DisplayVersionUpdatedEvent`s.
pub(super) fn try_create_display_index_info_from_object(
    object: &Object,
) -> Option<(DisplayIndexKey, DisplayIndexInfo)> {
    let move_object = object.data.as_opt_struct()?;
    let struct_tag = move_object.struct_tag();
    if !is_display(struct_tag) {
        return None;
    }
    let [TypeTag::Struct(object_type)] = struct_tag.type_params() else {
        return None;
    };
    let display: Display<()> = bcs::from_bytes(move_object.contents()).ok()?;
    // Version 0 is a `Display<T>` created but never published with
    // `update_version`, so the event path recorded no template for it. The
    // seed carries only published templates, to match.
    if display.version == 0 {
        return None;
    }
    let fields: VecMap<String, String> = display.fields.try_into().ok()?;
    let fields = fields
        .contents
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect();

    Some((
        DisplayIndexKey {
            object_type: (**object_type).clone(),
        },
        DisplayIndexInfo {
            object_id: object.id(),
            version: display.version,
            fields,
        },
    ))
}

/// Whether `struct_tag` is `0x2::display::Display<T>`.
fn is_display(struct_tag: &StructTag) -> bool {
    use iota_sdk_types::Identifier;
    const DISPLAY_STRUCT_NAME: Identifier = Identifier::from_static("Display");
    struct_tag.address() == Address::FRAMEWORK
        && struct_tag.module() == &Identifier::DISPLAY_MODULE
        && struct_tag.name() == &DISPLAY_STRUCT_NAME
}

/// Keeps the display row with the highest `(version, object id)` gathered for a
/// type so far. The object id breaks ties so the result does not depend on the
/// order the events or live objects are merged in.
pub(super) fn merge_display_into(
    index: &mut HashMap<DisplayIndexKey, DisplayIndexInfo>,
    key: DisplayIndexKey,
    info: DisplayIndexInfo,
) {
    match index.entry(key) {
        Entry::Occupied(mut occupied) => {
            let current = occupied.get();
            if (info.version, info.object_id) > (current.version, current.object_id) {
                occupied.insert(info);
            }
        }
        Entry::Vacant(vacant) => {
            vacant.insert(info);
        }
    }
}

/// Whether the object is a `Field` object of a dynamic field — the only
/// objects the dynamic-field index stores.
pub(super) fn is_dynamic_field(object: &Object) -> bool {
    object
        .data
        .as_opt_struct()
        .is_some_and(|move_object| move_object.struct_tag().is_dynamic_field())
}

/// Key of the `account_key` table: a public key and a `SmartAccount` it is
/// attached to.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct AccountKeyIndexKey {
    /// The key's [`account_key_id`].
    pub(crate) key_id: [u8; 32],
    /// The account the key is attached to.
    pub(crate) account_id: ObjectId,
}

pub(crate) use iota_types::account_abstraction::builtin_authenticator_functions::account_key_id;

/// `0x2::dynamic_field::Field<PublicKeyFieldName, PublicKey>`, the field that
/// holds the public key of an account's built-in authenticator.
static ACCOUNT_KEY_FIELD_TYPE: LazyLock<StructTag> = LazyLock::new(|| {
    StructTag::new_dynamic_field(
        StructTag::new_public_key_field_name(),
        StructTag::new(
            Address::FRAMEWORK,
            iota_sdk_types::Identifier::from_static("public_key"),
            iota_sdk_types::Identifier::from_static("PublicKey"),
            Vec::new(),
        ),
    )
});

/// The `account_key` row of `object`, when it is the field that holds the
/// public key of an account's built-in authenticator.
///
/// The row does not check the type of the account; see [`is_smart_account`].
pub(super) fn try_create_account_key(object: &Object) -> Option<AccountKeyIndexKey> {
    let Owner::Object(account_id) = object.owner else {
        return None;
    };
    let move_object = object.data.as_opt_struct()?;
    if move_object.struct_tag() != &*ACCOUNT_KEY_FIELD_TYPE {
        return None;
    }
    let field: Field<PublicKeyFieldName, PublicKey> = match bcs::from_bytes(move_object.contents())
    {
        Ok(field) => field,
        Err(e) => {
            error!(
                object_id = %object.id(),
                "cannot decode the public key field of an account: {e}"
            );
            return None;
        }
    };
    Some(AccountKeyIndexKey {
        key_id: account_key_id(&field.value),
        account_id,
    })
}

/// Whether `object` is a `0x2::smart_account::SmartAccount`, the only account
/// type whose keys the `account_key` table holds.
pub(super) fn is_smart_account(object: &Object) -> bool {
    // A key is attached to a `SmartAccount` only with a signature by that key,
    // so nobody can make another key's lookup list their account. Any other
    // object can attach any key.
    object
        .data
        .as_opt_struct()
        .is_some_and(|move_object| move_object.struct_tag().is_smart_account())
}

/// The coin metadata row `object` contributes, when it is a `CoinMetadata<T>`,
/// a `TreasuryCap<T>` or a `CoinManager<T>`.
pub(super) fn try_create_coin_index_info(object: &Object) -> Option<(CoinIndexKey, CoinIndexInfo)> {
    let object_type = object.data.opt_object_type()?;

    if let Some(coin_type) = coin_metadata_coin_type(object_type) {
        return Some((
            CoinIndexKey { coin_type },
            CoinIndexInfo {
                coin_metadata_object_id: Some(object.id()),
                ..Default::default()
            },
        ));
    }

    if let Some(coin_type) = treasury_cap_coin_type(object_type) {
        return Some((
            CoinIndexKey { coin_type },
            CoinIndexInfo {
                treasury_object_id: Some(object.id()),
                ..Default::default()
            },
        ));
    }

    if let Some(coin_type) = coin_manager_coin_type(object_type) {
        return Some((
            CoinIndexKey { coin_type },
            CoinIndexInfo {
                coin_manager_object_id: Some(object.id()),
                ..Default::default()
            },
        ));
    }

    None
}

/// `T` of a `CoinMetadata<T>` type, `None` for any other type.
pub(super) fn coin_metadata_coin_type(object_type: &StructTag) -> Option<StructTag> {
    if !object_type.is_coin_metadata() {
        return None;
    }
    match object_type.type_params().first()? {
        TypeTag::Struct(coin_type) => Some(*coin_type.clone()),
        _ => None,
    }
}

/// `T` of a `TreasuryCap<T>` type, `None` for any other type.
pub(super) fn treasury_cap_coin_type(object_type: &StructTag) -> Option<StructTag> {
    if !object_type.is_treasury_cap() {
        return None;
    }
    match object_type.type_params().first()? {
        TypeTag::Struct(coin_type) => Some(*coin_type.clone()),
        _ => None,
    }
}

/// `T` of a `CoinManager<T>` type, `None` for any other type.
pub(super) fn coin_manager_coin_type(object_type: &StructTag) -> Option<StructTag> {
    if !object_type.is_coin_manager() {
        return None;
    }
    match object_type.type_params().first()? {
        TypeTag::Struct(coin_type) => Some(*coin_type.clone()),
        _ => None,
    }
}

/// The coin type and object id of a `RegulatedCoinMetadata<T>`, for the
/// coin table's third field.
pub(super) fn try_create_regulated_coin_info(object: &Object) -> Option<(CoinIndexKey, ObjectId)> {
    let move_object_type = object.data.opt_object_type()?;
    if !move_object_type.is_regulated_coin_metadata() {
        return None;
    }
    // RegulatedCoinMetadata<T> has one type parameter: the coin type
    let coin_type = match move_object_type.type_params().first()? {
        TypeTag::Struct(s) => *s.clone(),
        _ => return None,
    };
    Some((CoinIndexKey { coin_type }, object.id()))
}

/// The package-version row `object` occupies, when it is a Move package.
pub(super) fn try_create_package_version_info(
    object: &Object,
) -> Option<(PackageVersionKey, PackageVersionInfo)> {
    let package = object.data.as_opt_package()?;
    Some((
        PackageVersionKey {
            original_package_id: package.original_package_id(),
            version: object.version().as_u64(),
        },
        PackageVersionInfo {
            storage_id: object.id(),
        },
    ))
}

pub(super) type EventId = (TxSequenceNumber, usize);
pub(super) type EventIndex = (TransactionEventsDigest, TransactionDigest, u64);

/// Per-transaction inputs for the history tables of the index batch.
pub(super) struct TransactionIndexData {
    digest: TransactionDigest,
    sender: Address,
    active_inputs: Vec<ObjectId>,
    mutated_objects: Vec<(ObjectReference, Owner)>,
    move_functions: Vec<(ObjectId, String, String)>,
    events: TransactionEvents,
}

/// Extracts one transaction's history-table index inputs.
pub(super) fn transaction_index_data(
    transaction: &TransactionEnvelope,
    effects: &TransactionEffects,
    events: Option<&TransactionEvents>,
) -> IotaResult<TransactionIndexData> {
    let tx_data = &transaction.intent_message().value;

    Ok(TransactionIndexData {
        digest: *effects.transaction_digest(),
        sender: tx_data.sender(),
        active_inputs: tx_data
            .input_objects()?
            .iter()
            .map(|o| o.object_id())
            .collect(),
        mutated_objects: effects
            .all_changed_objects()
            .into_iter()
            .map(|(changed, _kind)| (*changed.reference(), *changed.owner()))
            .collect(),
        move_functions: tx_data
            .move_calls()
            .into_iter()
            .map(|(package, module, function)| (*package, module.to_owned(), function.to_owned()))
            .collect(),
        events: events.cloned().unwrap_or_default(),
    })
}

/// One epoch's history tables, sharing a single per-epoch column family and
/// told apart by a tag byte prefixed to every key. Epochs partition the
/// network order contiguously, so chaining per-bucket scans in epoch order
/// preserves the global iteration order.
///
/// The indexes retention window must never exceed the ledger's, or a query
/// can return a digest whose transaction has already been pruned.
pub(super) struct HistoryBucket {
    /// Ordering of all indexed transactions. Filled only when the JSON-RPC
    /// group is enabled.
    pub(super) tx_order: TaggedDBMap<TxSequenceNumber, TransactionDigest>,

    /// Index from transaction digest to its position in the network order.
    /// Written whatever the enabled groups are, because checkpoint ingest
    /// reads it to tell a replayed checkpoint from a new one. The confirming
    /// checkpoint is kept with the ledger, in
    /// `HistoricLedgerBucket::tx_to_checkpoint`.
    pub(super) txs_seq: TaggedDBMap<TransactionDigest, TxSequenceNumber>,

    /// Index from iota address to transactions initiated by that address.
    pub(super) txs_from_addr: TaggedDBMap<(Address, TxSequenceNumber), TransactionDigest>,

    /// Index from iota address to transactions that were sent to that address.
    pub(super) txs_to_addr: TaggedDBMap<(Address, TxSequenceNumber), TransactionDigest>,

    /// Index from object id to transactions that used that object id as input.
    pub(super) txs_by_input_object_id: TaggedDBMap<(ObjectId, TxSequenceNumber), TransactionDigest>,

    /// Index from object id to transactions that modified/created that object
    /// id.
    pub(super) txs_by_mutated_object_id:
        TaggedDBMap<(ObjectId, TxSequenceNumber), TransactionDigest>,

    /// Index from package id, module and function identifier to transactions
    /// that used that move function call as input.
    pub(super) txs_by_move_function:
        TaggedDBMap<(ObjectId, String, String, TxSequenceNumber), TransactionDigest>,

    pub(super) event_order: TaggedDBMap<EventId, EventIndex>,

    pub(super) event_by_move_module: TaggedDBMap<(ModuleId, EventId), EventIndex>,

    pub(super) event_by_move_event: TaggedDBMap<(StructTag, EventId), EventIndex>,

    pub(super) event_by_event_module: TaggedDBMap<(ModuleId, EventId), EventIndex>,

    pub(super) event_by_sender: TaggedDBMap<(Address, EventId), EventIndex>,

    pub(super) event_by_time: TaggedDBMap<(u64, EventId), EventIndex>,
}

impl BucketReopen for HistoryBucket {
    fn reopen(db: &Arc<Database>, cf_name: &str) -> Result<Self, TypedStoreError> {
        // Per-epoch column families skip the periodic metrics reporter task:
        // with up to ~100 retained epochs, one task per family adds up.
        fn map<K, V>(
            db: &Arc<Database>,
            cf_name: &str,
            tag: u8,
        ) -> Result<TaggedDBMap<K, V>, TypedStoreError>
        where
            K: Clone + Serialize + DeserializeOwned,
            V: Serialize + DeserializeOwned,
        {
            TaggedDBMap::reopen(db, cf_name, tag, &ReadWriteOptions::default(), true)
                .map(|map| map.with_metrics_label(bucket_metrics_label(cf_name)))
        }
        Ok(Self {
            tx_order: map(db, cf_name, DB_PREFIX_HISTORIC_TX_ORDER)?,
            txs_seq: map(db, cf_name, DB_PREFIX_HISTORIC_TXS_SEQ)?,
            txs_from_addr: map(db, cf_name, DB_PREFIX_HISTORIC_TXS_FROM_ADDR)?,
            txs_to_addr: map(db, cf_name, DB_PREFIX_HISTORIC_TXS_TO_ADDR)?,
            txs_by_input_object_id: map(db, cf_name, DB_PREFIX_HISTORIC_TXS_BY_INPUT_OBJECT_ID)?,
            txs_by_mutated_object_id: map(
                db,
                cf_name,
                DB_PREFIX_HISTORIC_TXS_BY_MUTATED_OBJECT_ID,
            )?,
            txs_by_move_function: map(db, cf_name, DB_PREFIX_HISTORIC_TXS_BY_MOVE_FUNCTION)?,
            event_order: map(db, cf_name, DB_PREFIX_HISTORIC_EVENT_ORDER)?,
            event_by_move_module: map(db, cf_name, DB_PREFIX_HISTORIC_EVENT_BY_MOVE_MODULE)?,
            event_by_move_event: map(db, cf_name, DB_PREFIX_HISTORIC_EVENT_BY_MOVE_EVENT)?,
            event_by_event_module: map(db, cf_name, DB_PREFIX_HISTORIC_EVENT_BY_EVENT_MODULE)?,
            event_by_sender: map(db, cf_name, DB_PREFIX_HISTORIC_EVENT_BY_SENDER)?,
            event_by_time: map(db, cf_name, DB_PREFIX_HISTORIC_EVENT_BY_TIME)?,
        })
    }
}

impl HistoryBucket {
    /// Appends one transaction's history-table rows to a checkpoint's batch.
    /// Only for the JSON-RPC group; a gRPC-only store fills `txs_seq` itself
    /// (see `RpcIndexesStore::replay_checkpoint_history`).
    pub(super) fn index_tx(
        &self,
        batch: &mut DBBatch,
        sequence: TxSequenceNumber,
        timestamp_ms: u64,
        tx: TransactionIndexData,
    ) -> IotaResult {
        let TransactionIndexData {
            digest,
            sender,
            active_inputs,
            mutated_objects,
            move_functions,
            events,
        } = tx;

        batch.insert_batch_tagged(&self.tx_order, std::iter::once((sequence, digest)))?;

        batch.insert_batch_tagged(&self.txs_seq, std::iter::once((digest, sequence)))?;

        batch.insert_batch_tagged(
            &self.txs_from_addr,
            std::iter::once(((sender, sequence), digest)),
        )?;

        batch.insert_batch_tagged(
            &self.txs_by_input_object_id,
            active_inputs.into_iter().map(|id| ((id, sequence), digest)),
        )?;

        batch.insert_batch_tagged(
            &self.txs_by_mutated_object_id,
            mutated_objects
                .iter()
                .map(|(obj_ref, _)| ((obj_ref.object_id, sequence), digest)),
        )?;

        batch.insert_batch_tagged(
            &self.txs_by_move_function,
            move_functions
                .into_iter()
                .map(|(obj_id, module, function)| ((obj_id, module, function, sequence), digest)),
        )?;

        batch.insert_batch_tagged(
            &self.txs_to_addr,
            mutated_objects.iter().filter_map(|(_, owner)| {
                owner
                    .into_opt_address()
                    .map(|addr| ((addr, sequence), digest))
            }),
        )?;

        // events
        let event_digest = events.digest();
        batch.insert_batch_tagged(
            &self.event_order,
            events
                .iter()
                .enumerate()
                .map(|(i, _)| ((sequence, i), (event_digest, digest, timestamp_ms))),
        )?;
        batch.insert_batch_tagged(
            &self.event_by_move_module,
            events
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    (
                        i,
                        ModuleId::new(
                            AccountAddress::new(e.package_id.into_bytes()),
                            Identifier::new(e.module.as_str()).unwrap(),
                        ),
                    )
                })
                .map(|(i, m)| ((m, (sequence, i)), (event_digest, digest, timestamp_ms))),
        )?;
        batch.insert_batch_tagged(
            &self.event_by_sender,
            events.iter().enumerate().map(|(i, e)| {
                (
                    (e.sender, (sequence, i)),
                    (event_digest, digest, timestamp_ms),
                )
            }),
        )?;
        batch.insert_batch_tagged(
            &self.event_by_move_event,
            events.iter().enumerate().map(|(i, e)| {
                (
                    (e.struct_tag.clone(), (sequence, i)),
                    (event_digest, digest, timestamp_ms),
                )
            }),
        )?;

        batch.insert_batch_tagged(
            &self.event_by_time,
            events.iter().enumerate().map(|(i, _)| {
                (
                    (timestamp_ms, (sequence, i)),
                    (event_digest, digest, timestamp_ms),
                )
            }),
        )?;

        batch.insert_batch_tagged(
            &self.event_by_event_module,
            events.iter().enumerate().map(|(i, e)| {
                (
                    (
                        ModuleId::new(
                            AccountAddress::new(e.struct_tag.address().into_bytes()),
                            Identifier::new(e.struct_tag.module().as_str()).unwrap(),
                        ),
                        (sequence, i),
                    ),
                    (event_digest, digest, timestamp_ms),
                )
            }),
        )?;

        Ok(())
    }
}

/// The live-state and singleton tables of the unified RPC index. The history
/// tables live in per-epoch column families of the same database
/// (`HistoryBucket`).
///
/// `owner`, `dynamic_field`, `coin`, `display` and `account_key` are shared by
/// both API groups; `package_version` is gRPC-only. JSON-RPC reads coin
/// balances from `owner`.
#[derive(DBMapUtils)]
pub struct IndexStoreTables {
    /// A singleton that stores metadata information on the DB.
    ///
    /// A missing `meta` row or a version mismatch triggers a full re-index.
    /// During a rebuild, `meta` is written first and `watermark` last, so a
    /// crashed rebuild is re-detected on the next open.
    pub(super) meta: DBMap<(), MetadataInfo>,

    /// Highest checkpoint sequence number indexed.
    ///
    /// Written inside each checkpoint's batch, so index data and watermark
    /// land atomically. Falling behind `highest_executed_checkpoint`
    /// triggers a full re-index via `needs_to_do_initialization`.
    pub(super) watermark: DBMap<(), CheckpointSequenceNumber>,

    /// Lowest checkpoint whose transactions are in the history tables.
    ///
    /// A rebuild seeds this to one past the watermark; the background replay
    /// then lowers it inside each checkpoint's batch, down to the lowest
    /// checkpoint whose contents the node still holds. Absent on databases
    /// that were never rebuilt, whose history is complete.
    pub(super) history_watermark: DBMap<(), CheckpointSequenceNumber>,

    /// Earliest epoch retained by the last index pruning pass. History
    /// buckets below it are never recreated, and the backfill stops at it
    /// instead of replaying epochs the next pruning pass would drop again.
    pub(super) earliest_retained_epoch: DBMap<(), EpochId>,

    /// This is an index of object references to currently existing objects,
    /// indexed by the composite key of the address of their owner and the
    /// object ID of the object. Shared by both API groups.
    pub owner: DBMap<OwnerIndexKey, OwnerIndexInfo>,

    /// An index of the currently existing dynamic fields, keyed by the
    /// object ID of their parent and the object ID of the `Field` object.
    /// Only the key is stored; field metadata is resolved on demand from the
    /// object store at query time. Shared by both API groups.
    pub dynamic_field: DBMap<DynamicFieldKey, ()>,

    /// The ids of a coin type's metadata, treasury cap, regulated metadata and
    /// coin manager objects, one entry per coin type. Shared by both API
    /// groups: JSON-RPC finds a coin's metadata and supply through it.
    pub(super) coin: DBMap<CoinIndexKey, CoinIndexInfo>,

    /// Maps original package ID and version to the storage ID of that
    /// version, allowing efficient listing of all versions of a package.
    /// gRPC-only.
    pub package_version: DBMap<PackageVersionKey, PackageVersionInfo>,

    /// The latest published Display template of each type, keyed by the
    /// displayed type. Shared by both API groups.
    ///
    /// Kept current from the `DisplayVersionUpdatedEvent`s of each indexed
    /// checkpoint, and seeded for the checkpoints a node no longer holds from
    /// the live `Display<T>` objects: by the live object scan of a rebuild or
    /// restore, and, when `display_backfilled` is behind `watermark`, by a
    /// scan at startup.
    pub(super) display: DBMap<DisplayIndexKey, DisplayIndexInfo>,

    /// The checkpoint up to which the `display` table is current.
    ///
    /// Set by the live object scan that seeds the table, and advanced with
    /// each checkpoint indexed after it. A value below `watermark`, or none on
    /// a store that has indexed a checkpoint, means checkpoints were indexed
    /// without the table: by a binary that predates it or does not maintain
    /// it. The next open then seeds the table again from the live object
    /// set. Unlike `history_watermark` it is not lowered or
    /// resumed: an interrupted scan re-runs in full on the next open.
    pub(super) display_backfilled: DBMap<(), CheckpointSequenceNumber>,

    /// The `SmartAccount`s each built-in authenticator public key is attached
    /// to, keyed by the key's [`account_key_id`] and the account's id.
    /// Shared by both API groups.
    ///
    /// Kept current from the key fields each indexed checkpoint writes or
    /// removes, and seeded from the live key fields: by the live object scan
    /// of a rebuild or restore, and, when `account_key_backfilled` is behind
    /// `watermark`, by a scan at startup.
    pub(super) account_key: DBMap<AccountKeyIndexKey, ()>,

    /// The checkpoint up to which the `account_key` table is current, like
    /// `display_backfilled` for the `display` table, except that the table is
    /// cleared before it is seeded again.
    pub(super) account_key_backfilled: DBMap<(), CheckpointSequenceNumber>,
}
