// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The gRPC reads of the RPC index store. Every public read here fails when
//! the store does not maintain the [`IndexGroup::Grpc`] tables.

use std::sync::Arc;

use iota_node_storage::PageIter;
use iota_sdk_types::{Address, ObjectId, StructTag};
use iota_types::storage::{
    AccountOwnedObjectInfo, DynamicFieldIteratorItem, DynamicFieldKey, OwnedObjectCursor,
    OwnedObjectIteratorItem, PackageVersionIteratorItem, PageSnapshotRef,
    error::Error as StorageError,
};
use typed_store::{SharedDbSnapshot, TypedStoreError, traits::Map};

use super::{
    RpcIndexesStore,
    schema::{CoinIndexInfo, CoinIndexKey, IndexGroup, OwnerIndexKey, OwnerTypeFilter},
};

impl From<CoinIndexInfo> for iota_types::storage::CoinInfo {
    fn from(info: CoinIndexInfo) -> Self {
        Self {
            coin_metadata_object_id: info.coin_metadata_object_id,
            treasury_object_id: info.treasury_object_id,
            regulated_coin_metadata_object_id: info.regulated_coin_metadata_object_id,
        }
    }
}

impl RpcIndexesStore {
    /// Fails when this store does not maintain the gRPC group's tables.
    fn require_grpc(&self) -> Result<(), StorageError> {
        if self.serves(IndexGroup::Grpc) {
            Ok(())
        } else {
            Err(StorageError::custom("the gRPC index group is not enabled"))
        }
    }

    /// The dynamic fields of `parent`, keyed on the field's own object id.
    /// Only the key is stored; field metadata is resolved on demand from the
    /// object store at query time.
    pub fn dynamic_field_iter(
        &self,
        parent: ObjectId,
        cursor: Option<ObjectId>,
    ) -> Result<impl Iterator<Item = Result<DynamicFieldKey, TypedStoreError>> + '_, StorageError>
    {
        self.dynamic_field_iter_at(parent, cursor, None)
    }

    /// [`Self::dynamic_field_iter`] as of `snapshot`, or of the current state
    /// when it is `None`.
    fn dynamic_field_iter_at(
        &self,
        parent: ObjectId,
        cursor: Option<ObjectId>,
        snapshot: Option<Arc<SharedDbSnapshot>>,
    ) -> Result<impl Iterator<Item = Result<DynamicFieldKey, TypedStoreError>> + '_, StorageError>
    {
        self.require_grpc()?;
        let rows = match snapshot {
            Some(snapshot) => self
                .tables
                .dynamic_field
                .safe_iter_with_prefix_after_at_shared_snapshot(snapshot, &parent, cursor.as_ref()),
            None => self
                .tables
                .dynamic_field
                .safe_iter_with_prefix_after(&parent, cursor.as_ref()),
        };
        Ok(rows.map(|r| r.map(|(key, ())| key)))
    }

    /// The owned objects of `owner` as of `snapshot`, or of the current state
    /// when it is `None`.
    fn owned_objects_info_iter_at(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        object_type: Option<StructTag>,
        snapshot: Option<Arc<SharedDbSnapshot>>,
    ) -> Result<impl Iterator<Item = OwnedObjectIteratorItem> + '_ + use<'_>, StorageError> {
        self.require_grpc()?;
        let cursor_key = cursor.map(|cursor| OwnerIndexKey::for_cursor(owner, cursor));
        let cursor_object_id = cursor.map(|cursor| cursor.object_id);
        let type_filter = OwnerTypeFilter::from_struct_tag(object_type.as_ref());
        Ok(self
            .owner_iter_at(owner, cursor_key.as_ref(), type_filter, snapshot)
            .map_err(|e| StorageError::custom(e.to_string()))?
            // The cursor's object moved to a later key because its balance
            // changed; it was returned on the previous page.
            .filter(move |result| {
                !matches!(result, Ok((key, _)) if Some(key.object_id) == cursor_object_id)
            })
            .map(|result| {
                result.map(|(key, info)| {
                    let cursor = OwnedObjectCursor::from(&key);
                    let obj_info = AccountOwnedObjectInfo {
                        owner: key.owner,
                        object_id: key.object_id,
                        version: info.version,
                        object_type: info.object_type.into(),
                    };
                    (obj_info, cursor)
                })
            }))
    }

    /// Regulated coin metadata for `coin_type`, `None` if the type has none.
    pub(crate) fn get_coin_info(
        &self,
        coin_type: &StructTag,
    ) -> Result<Option<CoinIndexInfo>, StorageError> {
        self.require_grpc()?;
        let key = CoinIndexKey {
            coin_type: coin_type.to_owned(),
        };
        Ok(self.tables.coin.get(&key)?)
    }

    /// Every storage id of `original_package_id`'s versions, from `cursor`
    /// (inclusive) on.
    pub fn package_versions_iter(
        &self,
        original_package_id: ObjectId,
        cursor: Option<u64>,
    ) -> Result<impl Iterator<Item = PackageVersionIteratorItem> + '_, StorageError> {
        self.require_grpc()?;
        Ok(self
            .tables
            .package_version
            .safe_iter_with_prefix_after(&original_package_id, cursor.as_ref()))
    }
}

// ---------------------------------------------------------------------------
// GrpcIndexes trait implementation
// ---------------------------------------------------------------------------

impl iota_node_storage::GrpcIndexes for RpcIndexesStore {
    fn account_owned_objects_info_iter(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        object_type: Option<StructTag>,
    ) -> iota_types::storage::error::Result<Box<dyn Iterator<Item = OwnedObjectIteratorItem> + '_>>
    {
        let iter = self.owned_objects_info_iter_at(owner, cursor, object_type, None)?;
        Ok(Box::new(iter))
    }

    fn dynamic_field_iter(
        &self,
        parent: ObjectId,
        cursor: Option<ObjectId>,
    ) -> iota_types::storage::error::Result<Box<dyn Iterator<Item = DynamicFieldIteratorItem> + '_>>
    {
        let iter = RpcIndexesStore::dynamic_field_iter(self, parent, cursor)?;
        Ok(Box::new(iter))
    }

    fn account_key_iter_by_id(
        &self,
        key_id: [u8; 32],
        cursor: Option<ObjectId>,
    ) -> iota_types::storage::error::Result<
        Box<dyn Iterator<Item = iota_types::storage::AccountKeyIteratorItem> + '_>,
    > {
        let iter = RpcIndexesStore::account_key_iter_by_id(self, key_id, cursor)?;
        Ok(Box::new(iter))
    }

    fn get_coin_info(
        &self,
        coin_type: &StructTag,
    ) -> iota_types::storage::error::Result<Option<iota_types::storage::CoinInfo>> {
        Ok(RpcIndexesStore::get_coin_info(self, coin_type)?.map(Into::into))
    }

    fn package_versions_iter(
        &self,
        original_package_id: ObjectId,
        cursor: Option<u64>,
    ) -> iota_types::storage::error::Result<Box<dyn Iterator<Item = PackageVersionIteratorItem> + '_>>
    {
        let iter = RpcIndexesStore::package_versions_iter(self, original_package_id, cursor)?;
        Ok(Box::new(iter))
    }

    fn get_display_fields(
        &self,
        object_type: &StructTag,
    ) -> iota_types::storage::error::Result<Option<Vec<(String, String)>>> {
        RpcIndexesStore::get_display_fields(self, object_type)
    }

    fn account_owned_objects_info_page_iter(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        object_type: Option<StructTag>,
        snapshot: Option<PageSnapshotRef>,
    ) -> iota_types::storage::error::Result<PageIter<'_, OwnedObjectIteratorItem>> {
        self.require_grpc()?;
        let page = self
            .page_snapshots
            .acquire(snapshot, &self.tables.watermark)?;
        let iter =
            self.owned_objects_info_iter_at(owner, cursor, object_type, page.snapshot.clone())?;
        Ok(PageIter {
            iter: Box::new(page.holding_objects(iter)),
            snapshot: page.reference,
        })
    }

    fn dynamic_field_page_iter(
        &self,
        parent: ObjectId,
        cursor: Option<ObjectId>,
        snapshot: Option<PageSnapshotRef>,
    ) -> iota_types::storage::error::Result<PageIter<'_, DynamicFieldIteratorItem>> {
        self.require_grpc()?;
        let page = self
            .page_snapshots
            .acquire(snapshot, &self.tables.watermark)?;
        let iter = self.dynamic_field_iter_at(parent, cursor, page.snapshot.clone())?;
        Ok(PageIter {
            iter: Box::new(page.holding_objects(iter)),
            snapshot: page.reference,
        })
    }

    fn extend_page_snapshot(&self, snapshot: PageSnapshotRef) {
        self.page_snapshots.extend(snapshot);
    }
}
