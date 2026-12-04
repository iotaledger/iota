// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Full-node-specific storage traits.
//!
//! This crate defines the [`GrpcStateReader`] and [`GrpcIndexes`] traits, which
//! extend the core [`ObjectStore`] and [`ReadStore`] interfaces from
//! `iota-types` with queries that are only available on full nodes (e.g. epoch
//! info, transaction-to-checkpoint mapping, type layout resolution).
//!
//! It also defines [`TransactionKeyValueStoreTrait`], for reading transactions,
//! effects, events, checkpoints and objects from a key-value store.
//!
//! These traits live in a dedicated lightweight crate so that:
//! - `iota-core` can implement them without depending on `iota-grpc-server`
//! - `iota-grpc-server` can consume them without depending on `iota-core`
//! - `simulacrum` and other test harnesses can implement them freely

mod key_value_store;

use iota_sdk_types::{Address, ObjectId, StructTag, TransactionDigest, TypeTag};
use iota_types::{
    base_types::EpochId,
    digests::ChainIdentifier,
    messages_checkpoint::{CheckpointSequenceNumber, VerifiedCheckpoint},
    storage::{
        AccountKeyIteratorItem, CoinInfo, DynamicFieldIteratorItem, EpochInfoV2, ObjectStore,
        OwnedObjectCursor, OwnedObjectIteratorItem, PackageVersionIteratorItem, ReadStore,
        error::Result,
    },
};

pub use crate::key_value_store::{
    KVStoreCheckpointData, KVStoreTransactionData, TransactionKeyValueStoreTrait,
};

/// Trait extending [`ReadStore`] with full-node-specific queries that may
/// require richer databases or indexes to support.
pub trait GrpcStateReader: ObjectStore + ReadStore + Send + Sync {
    /// Lowest available checkpoint for which object data can be requested.
    ///
    /// Specifically this is the lowest checkpoint for which input/output object
    /// data will be available.
    fn get_lowest_available_checkpoint_objects(&self) -> Result<CheckpointSequenceNumber>;

    fn get_chain_identifier(&self) -> Result<ChainIdentifier>;

    fn get_epoch_last_checkpoint(&self, epoch_id: EpochId) -> Result<Option<VerifiedCheckpoint>>;

    /// Per-epoch verified metadata, held by every node in the CheckpointStore's
    /// `epoch_info` table (served by `GetEpoch`).
    fn get_epoch_info(&self, epoch: EpochId) -> Result<Option<EpochInfoV2>>;

    /// Get a handle to an instance of the gRPC indexes.
    fn grpc_indexes(&self) -> Option<&dyn GrpcIndexes>;

    /// The checkpoint that confirmed `digest`, or `None` if the transaction
    /// is not in a checkpoint this node has executed and indexed yet, or
    /// this node no longer holds it.
    fn get_transaction_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> Result<Option<CheckpointSequenceNumber>>;

    fn get_type_layout(
        &self,
        type_tag: &TypeTag,
    ) -> Result<Option<move_core_types::annotated_value::MoveTypeLayout>> {
        use move_core_types::annotated_value::MoveTypeLayout;
        match type_tag {
            TypeTag::Bool => Ok(Some(MoveTypeLayout::Bool)),
            TypeTag::U8 => Ok(Some(MoveTypeLayout::U8)),
            TypeTag::U64 => Ok(Some(MoveTypeLayout::U64)),
            TypeTag::U128 => Ok(Some(MoveTypeLayout::U128)),
            TypeTag::Address => Ok(Some(MoveTypeLayout::Address)),
            TypeTag::Signer => Ok(Some(MoveTypeLayout::Signer)),
            TypeTag::Vector(type_tag) => Ok(self
                .get_type_layout(type_tag)?
                .map(|layout| MoveTypeLayout::Vector(Box::new(layout)))),
            TypeTag::Struct(struct_tag) => self.get_struct_layout(struct_tag),
            TypeTag::U16 => Ok(Some(MoveTypeLayout::U16)),
            TypeTag::U32 => Ok(Some(MoveTypeLayout::U32)),
            TypeTag::U256 => Ok(Some(MoveTypeLayout::U256)),
        }
    }

    fn get_struct_layout(
        &self,
        type_tag: &StructTag,
    ) -> Result<Option<move_core_types::annotated_value::MoveTypeLayout>>;
}

/// GRPC-index-specific queries.
///
/// Provides access to the on-disk indexes needed by the gRPC server: owned
/// objects, dynamic fields, coin info, and package versions.
pub trait GrpcIndexes: Send + Sync {
    /// Iterate over objects owned by `owner`, optionally filtered by
    /// `object_type`.
    ///
    /// Each item includes an [`OwnedObjectCursor`] for seek-based pagination.
    /// The `cursor` is **exclusive**.
    fn account_owned_objects_info_iter(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        object_type: Option<StructTag>,
    ) -> Result<Box<dyn Iterator<Item = OwnedObjectIteratorItem> + '_>>;

    /// Iterate over the dynamic fields of `parent`.
    ///
    /// The `cursor` is **exclusive**.
    /// Only the `DynamicFieldKey` is returned; field metadata is loaded on
    /// demand from the object store.
    fn dynamic_field_iter(
        &self,
        parent: ObjectId,
        cursor: Option<ObjectId>,
    ) -> Result<Box<dyn Iterator<Item = DynamicFieldIteratorItem> + '_>>;

    /// Get unified coin info.
    fn get_coin_info(&self, coin_type: &StructTag) -> Result<Option<CoinInfo>>;

    /// Iterate over the `SmartAccount`s the key with this `key_id` is attached
    /// to, in object id order. `key_id` is the key's
    /// [`account_key_id`](iota_types::account_abstraction::builtin_authenticator_functions::account_key_id).
    ///
    /// The `cursor` is **exclusive**. A row says the key was attached when the
    /// index last saw the account; load the account to check that it still
    /// holds the key (see
    /// [`public_key_field_has_key_id`](iota_types::account_abstraction::builtin_authenticator_functions::public_key_field_has_key_id)).
    fn account_key_iter_by_id(
        &self,
        key_id: [u8; 32],
        cursor: Option<ObjectId>,
    ) -> Result<Box<dyn Iterator<Item = AccountKeyIteratorItem> + '_>>;

    /// The highest checkpoint this index has processed, or `None` if it has
    /// indexed nothing yet. Comparing it with the latest executed checkpoint
    /// tells whether an index row (such as an `account_key_iter` row) may be
    /// stale relative to the object store, which is indexed ahead of it.
    fn indexed_checkpoint(&self) -> Result<Option<CheckpointSequenceNumber>>;

    /// Iterate over all versions of a package by its original package ID.
    ///
    /// The `cursor` is **exclusive**.
    fn package_versions_iter(
        &self,
        original_package_id: ObjectId,
        cursor: Option<u64>,
    ) -> Result<Box<dyn Iterator<Item = PackageVersionIteratorItem> + '_>>;

    /// The published Display template of `object_type` as `(field, template)`
    /// pairs in publication order, `None` if the type has no Display.
    fn get_display_fields(&self, object_type: &StructTag) -> Result<Option<Vec<(String, String)>>>;
}
