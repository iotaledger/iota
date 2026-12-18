// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashMap, sync::Arc};

use arc_swap::Guard;
use async_trait::async_trait;
use iota_core::{
    authority::{AuthorityState, authority_per_epoch_store::AuthorityPerEpochStore},
    execution_cache::ObjectCacheRead,
    rpc_indexes::TotalBalance,
};
use iota_json_rpc_types::{
    Coin as IotaCoin, EventFilter, IotaEvent, IotaObjectDataFilter, OwnedObjectCursor, Page,
    TransactionFilter,
};
use iota_sdk_move_types::iota_system::{
    staking_pool::StakedIota, timelocked_staking::TimelockedStakedIota,
};
use iota_sdk_types::{
    Address, CheckpointContents, CheckpointContentsDigest, CheckpointDigest, Digest, ObjectId,
    StructTag, Transaction, TransactionDigest, TransactionEffects, TypeTag, Version,
};
use iota_storage::key_value_store::{
    KVStoreTransactionData, TransactionKeyValueStore, TransactionKeyValueStoreTrait,
};
use iota_types::{
    committee::{Committee, EpochId},
    digests::ChainIdentifier,
    dynamic_field::DynamicFieldInfo,
    error::{IotaError, UserInputError},
    event::EventID,
    iota_serde::BigInt,
    iota_system_state::IotaSystemState,
    messages_checkpoint::{CheckpointSequenceNumber, VerifiedCheckpoint},
    object::{Object, ObjectRead, PastObjectRead},
    storage::{
        BackingPackageStore, ObjectStore, OwnedObjectCursor as IndexCursor, PageSnapshotRef,
    },
    transaction::TransactionEnvelope,
    transaction_executor::{SimulateTransactionResult, VmChecks},
};
#[cfg(test)]
use mockall::automock;
use move_core_types::annotated_value::MoveStructLayout;
use thiserror::Error;
use tokio::task::JoinError;
use typed_store::TypedStoreError;

use crate::ObjectProvider;

pub type StateReadResult<T = ()> = Result<T, StateReadError>;

/// Maximum number of owner index rows one page of `get_owner_objects_page`
/// or `get_owned_coins` reads, whether their objects match the filter or can
/// be read or not.
const MAX_OWNED_OBJECTS_READ_PER_PAGE: usize = 10_000;

/// Trait for AuthorityState methods commonly used by at least two api.
#[cfg_attr(test, automock)]
#[async_trait]
pub trait StateRead: Send + Sync {
    async fn multi_get(
        &self,
        transaction_keys: &[TransactionDigest],
        effects_keys: &[TransactionDigest],
    ) -> StateReadResult<KVStoreTransactionData>;

    fn get_object_read(&self, object_id: &ObjectId) -> StateReadResult<ObjectRead>;

    fn get_past_object_read(
        &self,
        object_id: &ObjectId,
        version: Version,
    ) -> StateReadResult<PastObjectRead>;

    async fn get_object(&self, object_id: &ObjectId) -> StateReadResult<Option<Object>>;

    fn load_epoch_store_one_call_per_task(&self) -> Guard<Arc<AuthorityPerEpochStore>>;

    fn get_dynamic_fields(
        &self,
        owner: ObjectId,
        cursor: Option<ObjectId>,
        limit: usize,
    ) -> StateReadResult<Vec<(ObjectId, Option<DynamicFieldInfo>)>>;

    /// The ids of the `SmartAccount`s the public key whose id is `key_id` is
    /// attached to, from the RPC index: at most `limit`, in object-id order,
    /// starting after `cursor`.
    fn get_smart_accounts(
        &self,
        key_id: Digest,
        cursor: Option<ObjectId>,
        limit: usize,
    ) -> StateReadResult<Vec<ObjectId>>;

    /// The objects of `owner`'s first `limit` dynamic fields, each read once;
    /// `None` for a field whose object is gone.
    fn get_dynamic_field_objects(
        &self,
        owner: ObjectId,
        limit: usize,
    ) -> StateReadResult<Vec<(ObjectId, Option<Object>)>>;

    fn get_cache_reader(&self) -> &Arc<dyn ObjectCacheRead>;

    fn get_object_store(&self) -> &Arc<dyn ObjectStore + Send + Sync>;

    fn get_backing_package_store(&self) -> &Arc<dyn BackingPackageStore + Send + Sync>;

    async fn query_events(
        &self,
        kv_store: &Arc<TransactionKeyValueStore>,
        query: EventFilter,
        // If `Some`, the query will start from the next item after the specified cursor
        cursor: Option<EventID>,
        limit: usize,
        descending: bool,
    ) -> StateReadResult<Vec<IotaEvent>>;

    // transaction_execution_api
    fn simulate_transaction_in_epoch(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        transaction: Transaction,
        checks: VmChecks,
    ) -> StateReadResult<SimulateTransactionResult>;

    // indexer_api
    /// Returns one page of the owner's objects that match `filter`. `cursor`
    /// is exclusive; `next_cursor` is `None` when there is no next page.
    ///
    /// A page reads a limited number of objects, so it can hold fewer than
    /// `limit` objects, even none, while `has_next_page` is set.
    ///
    /// The page reads from the snapshot `snapshot` names while this node keeps
    /// it, and `next_cursor` names the one the next page reads from.
    fn get_owner_objects_page(
        &self,
        owner: Address,
        cursor: Option<IndexCursor>,
        snapshot: Option<PageSnapshotRef>,
        limit: usize,
        filter: Option<IotaObjectDataFilter>,
    ) -> StateReadResult<Page<Object, OwnedObjectCursor>>;

    async fn get_transactions(
        &self,
        kv_store: &Arc<TransactionKeyValueStore>,
        filter: Option<TransactionFilter>,
        cursor: Option<TransactionDigest>,
        limit: Option<usize>,
        reverse: bool,
    ) -> StateReadResult<Vec<TransactionDigest>>;

    fn get_dynamic_field_object(
        &self,
        owner: ObjectId,
        name_type: TypeTag,
        name_bcs_bytes: &[u8],
    ) -> StateReadResult<Option<Object>>;

    // governance_api
    /// Reads `owner`'s objects of the stake type, so call it on a blocking thread.
    fn get_staked_iota(&self, owner: Address) -> StateReadResult<Vec<StakedIota>>;
    /// Reads `owner`'s objects of the stake type, so call it on a blocking thread.
    fn get_timelocked_staked_iota(
        &self,
        owner: Address,
    ) -> StateReadResult<Vec<TimelockedStakedIota>>;

    fn get_system_state(&self) -> StateReadResult<IotaSystemState>;
    fn get_or_latest_committee(&self, epoch: Option<BigInt<u64>>) -> StateReadResult<Committee>;

    // coin_api
    fn find_publish_txn_digest(&self, package_id: ObjectId) -> StateReadResult<TransactionDigest>;
    /// One page of the owner's coins, of `coin_type` alone when it is given.
    /// `cursor` is exclusive. As in [`Self::get_owner_objects_page`], a page
    /// reads a limited number of rows, so it can hold fewer than `limit`
    /// coins, even none, while `has_next_page` is set, and it reads from the
    /// snapshot `snapshot` names while this node keeps it.
    fn get_owned_coins(
        &self,
        owner: Address,
        cursor: Option<IndexCursor>,
        snapshot: Option<PageSnapshotRef>,
        coin_type: Option<TypeTag>,
        limit: usize,
    ) -> StateReadResult<Page<IotaCoin, OwnedObjectCursor>>;

    /// The cursors of `owner`'s next `limit` rows of `Coin<coin_type>` after
    /// `cursor`, largest balance first, each carrying the balance its row was
    /// written with. Reads no object.
    fn owned_coin_rows(
        &self,
        owner: Address,
        cursor: Option<IndexCursor>,
        coin_type: TypeTag,
        limit: usize,
    ) -> StateReadResult<Vec<IndexCursor>>;

    /// The layout of `object`'s Move struct, `None` for a package.
    fn get_object_layout(&self, object: &Object) -> StateReadResult<Option<MoveStructLayout>>;
    async fn get_executed_transaction_and_effects(
        &self,
        digest: TransactionDigest,
        kv_store: Arc<TransactionKeyValueStore>,
    ) -> StateReadResult<(TransactionEnvelope, TransactionEffects)>;
    /// The id of the `CoinMetadata<T>`, `TreasuryCap<T>` or `CoinManager<T>`
    /// object `object_type` names, from the RPC index; `None` when the index
    /// does not know it.
    fn find_coin_object_id(&self, object_type: &StructTag) -> StateReadResult<Option<ObjectId>>;
    /// The published Display template of `object_type` as `(field, template)`
    /// pairs, from the RPC index; `None` when the type has no Display or the
    /// index is absent.
    fn get_display_fields(
        &self,
        object_type: &StructTag,
    ) -> StateReadResult<Option<Vec<(String, String)>>>;
    async fn get_balance(
        &self,
        owner: Address,
        coin_type: TypeTag,
    ) -> StateReadResult<TotalBalance>;
    async fn get_all_balance(
        &self,
        owner: Address,
    ) -> StateReadResult<Arc<HashMap<TypeTag, TotalBalance>>>;

    // read_api
    fn get_verified_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> StateReadResult<VerifiedCheckpoint>;

    fn get_checkpoint_contents(
        &self,
        digest: CheckpointContentsDigest,
    ) -> StateReadResult<CheckpointContents>;

    fn get_verified_checkpoint_summary_by_digest(
        &self,
        digest: CheckpointDigest,
    ) -> StateReadResult<VerifiedCheckpoint>;

    fn multi_get_transactions_perpetual_checkpoints(
        &self,
        digests: &[TransactionDigest],
    ) -> StateReadResult<Vec<Option<(EpochId, CheckpointSequenceNumber)>>>;

    fn get_transaction_perpetual_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> StateReadResult<Option<(EpochId, CheckpointSequenceNumber)>>;

    fn multi_get_checkpoint_by_sequence_number(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> StateReadResult<Vec<Option<VerifiedCheckpoint>>>;

    fn get_total_transaction_blocks(&self) -> StateReadResult<u64>;

    fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> StateReadResult<Option<VerifiedCheckpoint>>;

    fn get_latest_checkpoint_sequence_number(&self) -> StateReadResult<CheckpointSequenceNumber>;

    fn get_chain_identifier(&self) -> StateReadResult<ChainIdentifier>;
}

#[async_trait]
impl StateRead for AuthorityState {
    async fn multi_get(
        &self,
        transaction_keys: &[TransactionDigest],
        effects_keys: &[TransactionDigest],
    ) -> StateReadResult<KVStoreTransactionData> {
        Ok(
            <AuthorityState as TransactionKeyValueStoreTrait>::multi_get(
                self,
                transaction_keys,
                effects_keys,
            )
            .await?,
        )
    }

    fn get_object_read(&self, object_id: &ObjectId) -> StateReadResult<ObjectRead> {
        Ok(self.get_object_read(object_id)?)
    }

    async fn get_object(&self, object_id: &ObjectId) -> StateReadResult<Option<Object>> {
        Ok(self.try_get_object(object_id)?)
    }

    fn get_past_object_read(
        &self,
        object_id: &ObjectId,
        version: Version,
    ) -> StateReadResult<PastObjectRead> {
        Ok(self.get_past_object_read(object_id, version)?)
    }

    fn load_epoch_store_one_call_per_task(&self) -> Guard<Arc<AuthorityPerEpochStore>> {
        self.load_epoch_store_one_call_per_task()
    }

    fn get_dynamic_fields(
        &self,
        owner: ObjectId,
        cursor: Option<ObjectId>,
        limit: usize,
    ) -> StateReadResult<Vec<(ObjectId, Option<DynamicFieldInfo>)>> {
        Ok(self.get_dynamic_fields(owner, cursor, limit)?)
    }

    fn get_smart_accounts(
        &self,
        key_id: Digest,
        cursor: Option<ObjectId>,
        limit: usize,
    ) -> StateReadResult<Vec<ObjectId>> {
        let indexes = self
            .rpc_indexes_store
            .as_ref()
            .ok_or(IotaError::IndexStoreNotAvailable)?;
        let key_id = key_id.into_bytes();

        // A row can briefly outlive a key rotation or detach: the index trails
        // the node's executed checkpoints by at most the checkpoint being
        // committed, so right after a rotation a row names the account for about
        // one checkpoint before it is removed. That lag is within this API's
        // contract and self-corrects on the next request, and a wallet re-reads
        // each returned account anyway, so the rows are listed as the index
        // holds them, matching gRPC `ListSmartAccountsByKey`.
        let mut accounts = Vec::with_capacity(limit);
        for result in indexes
            .account_key_iter_by_id(key_id, cursor)
            .map_err(IotaError::from)?
        {
            accounts.push(result.map_err(IotaError::from)?);
            if accounts.len() >= limit {
                break;
            }
        }
        Ok(accounts)
    }

    fn get_dynamic_field_objects(
        &self,
        owner: ObjectId,
        limit: usize,
    ) -> StateReadResult<Vec<(ObjectId, Option<Object>)>> {
        Ok(self.get_dynamic_field_objects(owner, limit)?)
    }

    fn get_cache_reader(&self) -> &Arc<dyn ObjectCacheRead> {
        self.get_object_cache_reader()
    }

    fn get_object_store(&self) -> &Arc<dyn ObjectStore + Send + Sync> {
        self.get_object_store()
    }

    fn get_backing_package_store(&self) -> &Arc<dyn BackingPackageStore + Send + Sync> {
        self.get_backing_package_store()
    }

    async fn query_events(
        &self,
        kv_store: &Arc<TransactionKeyValueStore>,
        query: EventFilter,
        // If `Some`, the query will start from the next item after the specified cursor
        cursor: Option<EventID>,
        limit: usize,
        descending: bool,
    ) -> StateReadResult<Vec<IotaEvent>> {
        Ok(self
            .query_events(kv_store, query, cursor, limit, descending)
            .await?)
    }

    fn simulate_transaction_in_epoch(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        transaction: Transaction,
        checks: VmChecks,
    ) -> StateReadResult<SimulateTransactionResult> {
        Ok(self.simulate_transaction_in_epoch(epoch_store, transaction, checks)?)
    }

    fn get_owner_objects_page(
        &self,
        owner: Address,
        cursor: Option<IndexCursor>,
        snapshot: Option<PageSnapshotRef>,
        limit: usize,
        filter: Option<IotaObjectDataFilter>,
    ) -> StateReadResult<Page<Object, OwnedObjectCursor>> {
        if limit == 0 {
            // only when RPC_QUERY_MAX_RESULT_LIMIT is set to 0
            return Ok(Page::empty());
        }
        let page = self.get_owner_objects(
            owner,
            cursor.as_ref(),
            snapshot,
            limit,
            filter,
            MAX_OWNED_OBJECTS_READ_PER_PAGE,
        )?;
        Ok(Page {
            data: page.objects.into_iter().map(|(object, _)| object).collect(),
            has_next_page: page.next_cursor.is_some(),
            next_cursor: page.next_cursor.map(|cursor| {
                OwnedObjectCursor::from_position(cursor).with_snapshot(page.snapshot)
            }),
            oldest_available_checkpoint: None,
        })
    }

    async fn get_transactions(
        &self,
        kv_store: &Arc<TransactionKeyValueStore>,
        filter: Option<TransactionFilter>,
        cursor: Option<TransactionDigest>,
        limit: Option<usize>,
        reverse: bool,
    ) -> StateReadResult<Vec<TransactionDigest>> {
        Ok(self
            .get_transactions(kv_store, filter, cursor, limit, reverse)
            .await?)
    }

    fn get_dynamic_field_object(
        // indexer
        &self,
        owner: ObjectId,
        name_type: TypeTag,
        name_bcs_bytes: &[u8],
    ) -> StateReadResult<Option<Object>> {
        Ok(self.get_dynamic_field_object(owner, name_type, name_bcs_bytes)?)
    }

    fn get_staked_iota(&self, owner: Address) -> StateReadResult<Vec<StakedIota>> {
        Ok(self.get_move_objects(owner, StructTag::new_staked_iota())?)
    }

    fn get_timelocked_staked_iota(
        &self,
        owner: Address,
    ) -> StateReadResult<Vec<TimelockedStakedIota>> {
        Ok(self.get_move_objects(owner, StructTag::new_timelocked_staked_iota())?)
    }

    fn get_system_state(&self) -> StateReadResult<IotaSystemState> {
        Ok(self
            .get_cache_reader()
            .try_get_iota_system_state_object_unsafe()?)
    }

    fn get_or_latest_committee(&self, epoch: Option<BigInt<u64>>) -> StateReadResult<Committee> {
        Ok(self
            .committee_store()
            .get_or_latest_committee(epoch.map(|e| *e))?)
    }

    fn find_publish_txn_digest(&self, package_id: ObjectId) -> StateReadResult<TransactionDigest> {
        Ok(self.find_publish_txn_digest(package_id)?)
    }
    fn owned_coin_rows(
        &self,
        owner: Address,
        cursor: Option<IndexCursor>,
        coin_type: TypeTag,
        limit: usize,
    ) -> StateReadResult<Vec<IndexCursor>> {
        Ok(self.owned_coin_rows(owner, cursor.as_ref(), coin_type, limit)?)
    }

    fn get_object_layout(&self, object: &Object) -> StateReadResult<Option<MoveStructLayout>> {
        Ok(self.get_object_layout(object)?)
    }

    fn get_owned_coins(
        &self,
        owner: Address,
        cursor: Option<IndexCursor>,
        snapshot: Option<PageSnapshotRef>,
        coin_type: Option<TypeTag>,
        limit: usize,
    ) -> StateReadResult<Page<IotaCoin, OwnedObjectCursor>> {
        let page = self.get_owned_coins_page(
            owner,
            cursor.as_ref(),
            snapshot,
            coin_type,
            limit,
            MAX_OWNED_OBJECTS_READ_PER_PAGE,
        )?;
        Ok(Page {
            data: page
                .coins
                .into_iter()
                .map(|(coin_type, coin_object_id, coin, _)| IotaCoin {
                    coin_type: coin_type.to_string(),
                    coin_object_id,
                    version: coin.version,
                    digest: coin.digest,
                    balance: coin.balance,
                    previous_transaction: coin.previous_transaction,
                })
                .collect(),
            has_next_page: page.next_cursor.is_some(),
            next_cursor: page.next_cursor.map(|cursor| {
                OwnedObjectCursor::from_position(cursor).with_snapshot(page.snapshot)
            }),
            oldest_available_checkpoint: None,
        })
    }

    async fn get_executed_transaction_and_effects(
        &self,
        digest: TransactionDigest,
        kv_store: Arc<TransactionKeyValueStore>,
    ) -> StateReadResult<(TransactionEnvelope, TransactionEffects)> {
        Ok(self
            .get_executed_transaction_and_effects(digest, kv_store)
            .await?)
    }

    fn find_coin_object_id(&self, object_type: &StructTag) -> StateReadResult<Option<ObjectId>> {
        let Some(indexes) = &self.rpc_indexes_store else {
            return Ok(None);
        };
        Ok(indexes.find_coin_object_id(object_type)?)
    }

    fn get_display_fields(
        &self,
        object_type: &StructTag,
    ) -> StateReadResult<Option<Vec<(String, String)>>> {
        let Some(indexes) = &self.rpc_indexes_store else {
            return Ok(None);
        };
        Ok(indexes
            .get_display_fields(object_type)
            .map_err(iota_types::error::IotaError::from)?)
    }

    async fn get_balance(
        &self,
        owner: Address,
        coin_type: TypeTag,
    ) -> StateReadResult<TotalBalance> {
        let indexes = self.rpc_indexes_store.clone();
        Ok(tokio::task::spawn_blocking(move || {
            indexes
                .as_ref()
                .ok_or(IotaError::IndexStoreNotAvailable)?
                .get_balance(owner, coin_type)
        })
        .await
        .map_err(|e: JoinError| IotaError::Execution(e.to_string()))??)
    }

    async fn get_all_balance(
        &self,
        owner: Address,
    ) -> StateReadResult<Arc<HashMap<TypeTag, TotalBalance>>> {
        let indexes = self.rpc_indexes_store.clone();
        Ok(tokio::task::spawn_blocking(move || {
            indexes
                .as_ref()
                .ok_or(IotaError::IndexStoreNotAvailable)?
                .get_all_balance(owner)
        })
        .await
        .map_err(|e: JoinError| IotaError::Execution(e.to_string()))??)
    }

    fn get_verified_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> StateReadResult<VerifiedCheckpoint> {
        Ok(self.get_verified_checkpoint_by_sequence_number(sequence_number)?)
    }

    fn get_checkpoint_contents(
        &self,
        digest: CheckpointContentsDigest,
    ) -> StateReadResult<CheckpointContents> {
        Ok(self.get_checkpoint_contents(digest)?)
    }

    fn get_verified_checkpoint_summary_by_digest(
        &self,
        digest: CheckpointDigest,
    ) -> StateReadResult<VerifiedCheckpoint> {
        Ok(self.get_verified_checkpoint_summary_by_digest(digest)?)
    }

    fn multi_get_transactions_perpetual_checkpoints(
        &self,
        digests: &[TransactionDigest],
    ) -> StateReadResult<Vec<Option<(EpochId, CheckpointSequenceNumber)>>> {
        Ok(self
            .get_checkpoint_cache()
            .try_multi_get_transactions_perpetual_checkpoints(digests)?)
    }

    fn get_transaction_perpetual_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> StateReadResult<Option<(EpochId, CheckpointSequenceNumber)>> {
        Ok(self
            .get_checkpoint_cache()
            .try_get_transaction_perpetual_checkpoint(digest)?)
    }

    fn multi_get_checkpoint_by_sequence_number(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> StateReadResult<Vec<Option<VerifiedCheckpoint>>> {
        Ok(self.multi_get_checkpoint_by_sequence_number(sequence_numbers)?)
    }

    fn get_total_transaction_blocks(&self) -> StateReadResult<u64> {
        Ok(self.get_total_transaction_blocks()?)
    }

    fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> StateReadResult<Option<VerifiedCheckpoint>> {
        Ok(self.get_checkpoint_by_sequence_number(sequence_number)?)
    }

    fn get_latest_checkpoint_sequence_number(&self) -> StateReadResult<CheckpointSequenceNumber> {
        Ok(self.get_latest_checkpoint_sequence_number()?)
    }

    fn get_chain_identifier(&self) -> StateReadResult<ChainIdentifier> {
        Ok(self.get_chain_identifier())
    }
}

/// This implementation allows `S` to be a dynamically sized type (DST) that
/// implements ObjectProvider Valid as `S` is referenced only, and memory
/// management is handled by `Arc`
#[async_trait]
impl<S: ?Sized + StateRead> ObjectProvider for Arc<S> {
    type Error = StateReadError;

    async fn get_object(&self, id: &ObjectId, version: &Version) -> Result<Object, Self::Error> {
        Ok(self.get_past_object_read(id, *version)?.into_object()?)
    }

    async fn find_object_lt_or_eq_version(
        &self,
        id: &ObjectId,
        version: &Version,
    ) -> Result<Option<Object>, Self::Error> {
        Ok(self
            .get_cache_reader()
            .try_find_object_lt_or_eq_version(*id, *version)?)
    }
}

#[async_trait]
impl<S: ?Sized + StateRead> ObjectProvider for (Arc<S>, Arc<TransactionKeyValueStore>) {
    type Error = StateReadError;

    async fn get_object(&self, id: &ObjectId, version: &Version) -> Result<Object, Self::Error> {
        let object_read = self.0.get_past_object_read(id, *version)?;
        match object_read {
            PastObjectRead::ObjectNotExists(_) | PastObjectRead::VersionNotFound(..) => {
                match self.1.get_object(*id, *version).await? {
                    Some(object) => Ok(object),
                    None => Ok(PastObjectRead::VersionNotFound(*id, *version).into_object()?),
                }
            }
            _ => Ok(object_read.into_object()?),
        }
    }

    async fn find_object_lt_or_eq_version(
        &self,
        id: &ObjectId,
        version: &Version,
    ) -> Result<Option<Object>, Self::Error> {
        Ok(self
            .0
            .get_cache_reader()
            .try_find_object_lt_or_eq_version(*id, *version)?)
    }
}

#[derive(Debug, Error)]
pub enum StateReadInternalError {
    #[error(transparent)]
    Iota(#[from] IotaError),
    #[error(transparent)]
    Join(#[from] JoinError),
    #[error(transparent)]
    Anyhow(#[from] anyhow::Error),
}

#[derive(Debug, Error)]
pub enum StateReadClientError {
    #[error(transparent)]
    Iota(#[from] IotaError),
    #[error(transparent)]
    UserInput(#[from] UserInputError),
}

/// `StateReadError` is the error type for callers to work with.
/// It captures all possible errors that can occur while reading state,
/// classifying them into two categories. Unless `StateReadError` is the final
/// error state before returning to caller, the app may still want error
/// context. This context is preserved in `Internal` and `Client` variants.
#[derive(Debug, Error)]
pub enum StateReadError {
    // iota_json_rpc::Error will do the final conversion to generic error message
    #[error(transparent)]
    Internal(#[from] StateReadInternalError),

    // Client errors
    #[error(transparent)]
    Client(#[from] StateReadClientError),
}

impl From<IotaError> for StateReadError {
    fn from(e: IotaError) -> Self {
        match e {
            IotaError::IndexStoreNotAvailable
            | IotaError::TransactionNotFound { .. }
            | IotaError::UnsupportedFeature { .. }
            | IotaError::UserInput { .. }
            | IotaError::WrongMessageVersion { .. } => StateReadError::Client(e.into()),
            _ => StateReadError::Internal(e.into()),
        }
    }
}

impl From<UserInputError> for StateReadError {
    fn from(e: UserInputError) -> Self {
        StateReadError::Client(e.into())
    }
}

impl From<JoinError> for StateReadError {
    fn from(e: JoinError) -> Self {
        StateReadError::Internal(e.into())
    }
}

impl From<anyhow::Error> for StateReadError {
    fn from(e: anyhow::Error) -> Self {
        StateReadError::Internal(e.into())
    }
}

impl From<TypedStoreError> for StateReadError {
    fn from(e: TypedStoreError) -> Self {
        let error: IotaError = e.into();
        StateReadError::Internal(error.into())
    }
}
