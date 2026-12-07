// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The JSON-RPC read surface of the RPC index store. Every public read here
//! fails with [`IotaError::IndexStoreNotAvailable`] when the store does not
//! maintain the [`IndexGroup::JsonRpc`] group's tables.
//!
//! Coin balances and pages are scans of the `owner` table, whose key embeds a
//! coin's balance (`inverted_balance = Some(!balance)`).

use std::{
    collections::{
        HashMap, HashSet,
        hash_map::{Entry, RandomState},
    },
    hash::BuildHasher,
    ops::{Bound, RangeBounds},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use either::Either;
use iota_json_rpc_types::{IotaMoveValue, IotaObjectDataFilter, TransactionFilter};
use iota_sdk_types::{
    Address, ObjectDigest, ObjectId, Owner, StructTag, TransactionDigest, TransactionEventsDigest,
    TypeTag, Version,
};
use iota_storage::{mutex_table::MutexTable, sharded_lru::ShardedLruCache};
use iota_types::{
    base_types::{ObjectType, TxSequenceNumber},
    dynamic_field::{DynamicFieldInfo, DynamicFieldName, visitor as DFV},
    error::{IotaError, IotaResult, UserInputError},
    iota_sdk_types_conversions::type_tag_core_to_sdk,
    layout_resolver::LayoutResolver,
    object::{Object, bounded_visitor::BoundedVisitor},
    storage::{DynamicFieldKey, ObjectKey, ObjectStore, OwnedObjectCursor, PageSnapshotRef},
};
use itertools::Itertools;
use move_core_types::{annotated_value as A, language_storage::ModuleId};
use parking_lot::ArcMutexGuard;
use prometheus_filtered::{IntCounter, Registry, register_int_counter_with_registry};
use serde::{Serialize, de::DeserializeOwned};
use tracing::{error, warn};
use typed_store::{
    SharedDbSnapshot, TypedStoreError,
    rocks::{TaggedDBMap, read_size_from_env},
    traits::Map,
};

use super::{
    RpcIndexesStore,
    schema::{
        CoinIndexInfo, CoinIndexKey, EventId, EventIndex, HistoryBucket, IndexGroup,
        OwnerIndexInfo, OwnerIndexKey, OwnerTypeFilter, TotalBalance, coin_manager_coin_type,
        owner_bounds,
    },
};
use crate::epoch_buckets::absent_if_dropped;

const ENV_VAR_DISABLE_INDEX_CACHE: &str = "DISABLE_INDEX_CACHE";
const ENV_VAR_INVALIDATE_INSTEAD_OF_UPDATE: &str = "INVALIDATE_INSTEAD_OF_UPDATE";

type AllBalance = HashMap<TypeTag, TotalBalance>;
type OwnedMutexGuard<T> = ArcMutexGuard<parking_lot::RawMutex, T>;

/// Whether a commit invalidates the balance caches instead of updating them
/// with the checkpoint's deltas.
pub(super) fn invalidate_balance_caches_instead_of_updating() -> bool {
    read_size_from_env(ENV_VAR_INVALIDATE_INSTEAD_OF_UPDATE).unwrap_or(0) > 0
}

/// What one checkpoint does to the coin holdings the balance caches track,
/// per owner and coin object. Collected while the checkpoint's object changes
/// are staged, as no table holds the balances from before the checkpoint.
#[derive(Default)]
pub(super) struct CoinBalanceChanges(HashMap<(Address, ObjectId), CoinBalanceChange>);

/// The before and after balance of one coin object under one owner.
struct CoinBalanceChange {
    coin_type: TypeTag,
    /// The balance the owner held in this coin before the checkpoint, `None`
    /// when the owner did not hold it. Set by the first change touching the
    /// pair, the only one that sees the state the checkpoint started from.
    prior: Option<u64>,
    /// The balance the owner holds after the checkpoint, `None` when the coin
    /// is gone or has moved on to another owner.
    current: Option<u64>,
}

impl CoinBalanceChanges {
    /// Records that `owner` no longer holds `object`, whose state is the one
    /// before the change.
    pub(super) fn record_removed(&mut self, owner: Address, object: &Object) {
        let Some((coin_type, balance)) = coin_type_and_balance(object) else {
            return;
        };
        match self.0.entry((owner, object.id())) {
            Entry::Occupied(mut occupied) => occupied.get_mut().current = None,
            Entry::Vacant(vacant) => {
                vacant.insert(CoinBalanceChange {
                    coin_type,
                    prior: Some(balance),
                    current: None,
                });
            }
        }
    }

    /// Records the `object` that `owner` holds after the change.
    pub(super) fn record_written(&mut self, owner: Address, object: &Object) {
        let Some((coin_type, balance)) = coin_type_and_balance(object) else {
            return;
        };
        match self.0.entry((owner, object.id())) {
            Entry::Occupied(mut occupied) => occupied.get_mut().current = Some(balance),
            Entry::Vacant(vacant) => {
                // The owner did not hold this coin before the checkpoint: had
                // it, `record_removed` would have claimed the pair first.
                vacant.insert(CoinBalanceChange {
                    coin_type,
                    prior: None,
                    current: Some(balance),
                });
            }
        }
    }
}

/// The coin type and balance of a coin object, `None` for anything else.
/// Uses the balance the way [`OwnerIndexKey::for_object`] does, so a coin's
/// delta and its owner row always carry the same number.
fn coin_type_and_balance(object: &Object) -> Option<(TypeTag, u64)> {
    let coin_type = object.opt_coin_type()?.clone();
    let balance = object
        .as_coin_maybe()
        .map(|coin| coin.balance.value())
        .unwrap_or(0);
    Some((coin_type, balance))
}

/// The balance cache maintenance of one committed checkpoint, holding the
/// affected owners' locks until it is applied and dropped.
#[derive(Default)]
pub(super) struct IndexStoreCacheUpdates {
    _locks: Vec<OwnedMutexGuard<()>>,
    per_coin_type_balance_changes: Vec<((Address, TypeTag), IotaResult<TotalBalance>)>,
    all_balance_changes: Vec<(Address, IotaResult<Arc<AllBalance>>)>,
}

/// Balance caches for the coin reads, keyed by owner and coin type.
pub(super) struct BalanceCaches {
    pub(super) per_coin_type_balance: ShardedLruCache<(Address, TypeTag), IotaResult<TotalBalance>>,
    pub(super) all_balances: ShardedLruCache<Address, IotaResult<Arc<AllBalance>>>,
    pub(super) locks: MutexTable<Address>,
    /// Counts the commits that changed an owner's balances, per group of
    /// owners. A reader caches what it read from the database only if no
    /// commit changed the count while it read, so it reads without holding
    /// the owner's lock, which the checkpoint executor's commit takes.
    commits: Box<[AtomicU64]>,
    /// Picks an owner's group; seeded per process, so that a client cannot
    /// choose addresses that share another owner's group.
    commits_hasher: RandomState,
}

/// How many groups of owners [`BalanceCaches::commits`] counts commits for.
const BALANCE_COMMIT_GROUPS: usize = 4096;

impl BalanceCaches {
    pub(super) fn new() -> Self {
        Self {
            per_coin_type_balance: ShardedLruCache::new(1_000_000, 1000),
            all_balances: ShardedLruCache::new(1_000_000, 1000),
            locks: MutexTable::new(128),
            commits: (0..BALANCE_COMMIT_GROUPS)
                .map(|_| AtomicU64::new(0))
                .collect(),
            commits_hasher: RandomState::new(),
        }
    }

    fn commits_of(&self, owner: Address) -> &AtomicU64 {
        let group = self.commits_hasher.hash_one(owner) as usize % BALANCE_COMMIT_GROUPS;
        &self.commits[group]
    }

    /// The count of commits that changed `owner`'s balances so far.
    fn commit_count(&self, owner: Address) -> u64 {
        self.commits_of(owner).load(Ordering::Acquire)
    }

    /// Records a commit that changed `owners`' balances. Called after the
    /// commit's write, while it holds the owners' locks.
    pub(super) fn record_commit(&self, owners: impl Iterator<Item = Address>) {
        for owner in owners {
            self.commits_of(owner).fetch_add(1, Ordering::Release);
        }
    }
}

pub(super) struct JsonRpcMetrics {
    pub(super) balance_lookup_from_db: IntCounter,
    balance_lookup_from_total: IntCounter,
    pub(super) all_balance_lookup_from_db: IntCounter,
    all_balance_lookup_from_total: IntCounter,
}

impl JsonRpcMetrics {
    pub(super) fn new(registry: &Registry) -> Self {
        Self {
            balance_lookup_from_db: register_int_counter_with_registry!(
                "balance_lookup_from_db",
                "Total number of balance requests served from database",
                registry,
            )
            .unwrap(),
            balance_lookup_from_total: register_int_counter_with_registry!(
                "balance_lookup_from_total",
                "Total number of balance requests served ",
                registry,
            )
            .unwrap(),
            all_balance_lookup_from_db: register_int_counter_with_registry!(
                "all_balance_lookup_from_db",
                "Total number of all balance requests served from database",
                registry,
            )
            .unwrap(),
            all_balance_lookup_from_total: register_int_counter_with_registry!(
                "all_balance_lookup_from_total",
                "Total number of all balance requests served",
                registry,
            )
            .unwrap(),
        }
    }
}

/// Coin details the owner index does not store, resolved from the object
/// store per returned row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoinInfo {
    pub version: Version,
    pub digest: ObjectDigest,
    pub balance: u64,
    pub previous_transaction: TransactionDigest,
}

impl CoinInfo {
    /// Returns coin metadata when `object` is a `Coin<T>`, `None` otherwise.
    pub(super) fn from_object(object: &Object) -> Option<CoinInfo> {
        // Check the type before parsing: any struct whose BCS layout matches
        // `Coin`'s `{UID, u64}` would otherwise deserialize successfully.
        if !object.is_coin() {
            return None;
        }
        object.as_coin_maybe().map(|coin| CoinInfo {
            version: object.version(),
            digest: object.digest(),
            previous_transaction: object.previous_transaction,
            balance: coin.balance.value(),
        })
    }
}

/// The `0x2::coin::Coin` struct tag without a type parameter, which matches
/// every `Coin<T>` under [`OwnerTypeFilter::BaseType`].
fn coin_base_type() -> StructTag {
    let mut coin = StructTag::new_gas_coin();
    coin.type_params_mut().clear();
    coin
}

/// The owner-index scan an object filter can be narrowed to, or
/// [`OwnerTypeFilter::None`] when the filter does not pin the object type. The
/// caller still applies the filter itself.
///
/// A `MatchAll` narrows to any element that pins a type, as every element has
/// to match.
fn owner_scan_filter(filter: Option<&IotaObjectDataFilter>) -> OwnerTypeFilter {
    match filter {
        Some(IotaObjectDataFilter::StructType(tag)) => OwnerTypeFilter::from_struct_tag(Some(tag)),
        Some(IotaObjectDataFilter::MatchAll(filters)) => filters
            .iter()
            .map(|filter| owner_scan_filter(Some(filter)))
            .find(|filter| !matches!(filter, OwnerTypeFilter::None))
            .unwrap_or(OwnerTypeFilter::None),
        _ => OwnerTypeFilter::None,
    }
}

/// Scan bounds excluding `cursor`: the inclusive lower bound for forward
/// scans and the inclusive upper bound for reverse scans. `None` when the
/// cursor leaves nothing to scan.
fn sequence_bounds_after_cursor(
    cursor: Option<TxSequenceNumber>,
    reverse: bool,
) -> Option<(TxSequenceNumber, TxSequenceNumber)> {
    let lower = match cursor {
        Some(cursor) if !reverse => cursor.checked_add(1)?,
        _ => TxSequenceNumber::MIN,
    };
    let upper = match cursor {
        Some(cursor) if reverse => cursor.checked_sub(1)?,
        _ => TxSequenceNumber::MAX,
    };
    Some((lower, upper))
}

/// One page of an owner's objects, each at the version its row names and with
/// the cursor of its row, and the cursor to continue from when rows are left.
pub struct OwnedObjectsPage {
    pub objects: Vec<(Object, OwnedObjectCursor)>,
    pub next_cursor: Option<OwnedObjectCursor>,
    /// The snapshot the next page reads from, `None` when this node keeps none
    /// for it.
    pub snapshot: Option<PageSnapshotRef>,
}

/// One page of an owner's coins, as [`RpcIndexesStore::get_owned_coins`]
/// returns them, and the snapshot the next page reads from, `None` when this
/// node keeps none for it.
pub struct OwnedCoinsPage {
    pub coins: Vec<(TypeTag, ObjectId, CoinInfo, OwnedObjectCursor)>,
    /// Where the next page starts, `None` when there is no next page.
    pub next_cursor: Option<OwnedObjectCursor>,
    pub snapshot: Option<PageSnapshotRef>,
}

impl RpcIndexesStore {
    /// Fails fast when this store does not maintain the JSON-RPC group's
    /// tables.
    fn require_jsonrpc(&self) -> IotaResult<()> {
        if self.serves(IndexGroup::JsonRpc) {
            Ok(())
        } else {
            Err(IotaError::IndexStoreNotAvailable)
        }
    }

    pub fn get_transactions(
        &self,
        filter: Option<TransactionFilter>,
        cursor: Option<TransactionDigest>,
        limit: Option<usize>,
        reverse: bool,
    ) -> IotaResult<Vec<TransactionDigest>> {
        self.require_jsonrpc()?;
        let cursor = cursor
            .map(|cursor| {
                self.lookup_digest(&cursor)?
                    .ok_or(IotaError::TransactionNotFound { digest: cursor })
            })
            .transpose()?;
        match filter {
            Some(TransactionFilter::MoveFunction {
                package,
                module,
                function,
            }) => self.get_transactions_by_move_function(
                package, module, function, cursor, limit, reverse,
            ),
            Some(TransactionFilter::InputObject(object_id)) => {
                self.get_transactions_by_input_object(object_id, cursor, limit, reverse)
            }
            Some(TransactionFilter::ChangedObject(object_id)) => {
                self.get_transactions_by_mutated_object(object_id, cursor, limit, reverse)
            }
            Some(TransactionFilter::FromAddress(address)) => {
                self.get_transactions_from_addr(address, cursor, limit, reverse)
            }
            Some(TransactionFilter::ToAddress(address)) => {
                self.get_transactions_to_addr(address, cursor, limit, reverse)
            }
            // NOTE: filter via checkpoint sequence number is implemented in
            // `get_transactions` of authority.rs.
            Some(_) => Err(IotaError::UserInput {
                error: UserInputError::Unsupported(format!("{filter:?}")),
            }),
            None => {
                let Some((lower, upper)) = sequence_bounds_after_cursor(cursor, reverse) else {
                    return Ok(vec![]);
                };
                self.scan_history_buckets(
                    |bucket| &bucket.tx_order,
                    lower..=upper,
                    limit,
                    reverse,
                    |(_, digest)| digest,
                )
            }
        }
    }

    fn get_transactions_from_index<KeyT: Clone + Serialize + DeserializeOwned>(
        &self,
        select: impl Fn(&HistoryBucket) -> &TaggedDBMap<(KeyT, TxSequenceNumber), TransactionDigest>,
        key: KeyT,
        cursor: Option<TxSequenceNumber>,
        limit: Option<usize>,
        reverse: bool,
    ) -> IotaResult<Vec<TransactionDigest>> {
        // Applying the exclusive cursor through the scan bounds, rather than by
        // skipping the first row, lets every bucket get the same bounds.
        let Some((lower, upper)) = sequence_bounds_after_cursor(cursor, reverse) else {
            return Ok(vec![]);
        };
        self.scan_history_buckets(
            select,
            (key.clone(), lower)..=(key, upper),
            limit,
            reverse,
            |(_, digest)| digest,
        )
    }

    pub fn get_transactions_by_input_object(
        &self,
        input_object: ObjectId,
        cursor: Option<TxSequenceNumber>,
        limit: Option<usize>,
        reverse: bool,
    ) -> IotaResult<Vec<TransactionDigest>> {
        self.require_jsonrpc()?;
        self.get_transactions_from_index(
            |bucket| &bucket.txs_by_input_object_id,
            input_object,
            cursor,
            limit,
            reverse,
        )
    }

    pub fn get_transactions_by_mutated_object(
        &self,
        mutated_object: ObjectId,
        cursor: Option<TxSequenceNumber>,
        limit: Option<usize>,
        reverse: bool,
    ) -> IotaResult<Vec<TransactionDigest>> {
        self.require_jsonrpc()?;
        self.get_transactions_from_index(
            |bucket| &bucket.txs_by_mutated_object_id,
            mutated_object,
            cursor,
            limit,
            reverse,
        )
    }

    pub fn get_transactions_from_addr(
        &self,
        addr: Address,
        cursor: Option<TxSequenceNumber>,
        limit: Option<usize>,
        reverse: bool,
    ) -> IotaResult<Vec<TransactionDigest>> {
        self.require_jsonrpc()?;
        self.get_transactions_from_index(
            |bucket| &bucket.txs_from_addr,
            addr,
            cursor,
            limit,
            reverse,
        )
    }

    pub fn get_transactions_by_move_function(
        &self,
        package: ObjectId,
        module: Option<String>,
        function: Option<String>,
        cursor: Option<TxSequenceNumber>,
        limit: Option<usize>,
        reverse: bool,
    ) -> IotaResult<Vec<TransactionDigest>> {
        self.require_jsonrpc()?;
        // If we are passed a function with no module return a UserInputError
        if function.is_some() && module.is_none() {
            return Err(IotaError::UserInput {
                error: UserInputError::MoveFunctionInput(
                    "Cannot supply function without supplying module".to_string(),
                ),
            });
        }

        // We cannot have a cursor without filling out the other keys.
        if cursor.is_some() && (module.is_none() || function.is_none()) {
            return Err(IotaError::UserInput {
                error: UserInputError::MoveFunctionInput(
                    "Cannot supply cursor without supplying module and function".to_string(),
                ),
            });
        }

        let Some((lower, upper)) = sequence_bounds_after_cursor(cursor, reverse) else {
            return Ok(vec![]);
        };

        // An unset module or function spans its whole range: identifiers are
        // at most `max_type_length` characters from an alphabet that sorts
        // at or below `z`.
        let max_string = "z".repeat(self.max_type_length().try_into().unwrap());
        let module_lower = module.clone().unwrap_or_default();
        let module_upper = module.unwrap_or_else(|| max_string.clone());
        let function_lower = function.clone().unwrap_or_default();
        let function_upper = function.unwrap_or(max_string);
        let lower_key = (package, module_lower, function_lower, lower);
        let upper_key = (package, module_upper, function_upper, upper);

        self.scan_history_buckets(
            |bucket| &bucket.txs_by_move_function,
            lower_key..=upper_key,
            limit,
            reverse,
            |(_, digest)| digest,
        )
    }

    pub fn get_transactions_to_addr(
        &self,
        addr: Address,
        cursor: Option<TxSequenceNumber>,
        limit: Option<usize>,
        reverse: bool,
    ) -> IotaResult<Vec<TransactionDigest>> {
        self.require_jsonrpc()?;
        self.get_transactions_from_index(|bucket| &bucket.txs_to_addr, addr, cursor, limit, reverse)
    }

    /// The retained history buckets in scan order: ascending epochs for
    /// forward scans, descending for reverse scans. Chaining per-bucket scans
    /// in this order preserves the global sequence order.
    fn history_buckets(&self, reverse: bool) -> Vec<Arc<HistoryBucket>> {
        self.history.iter(reverse)
    }

    /// Maps an `event_order` row to the query result shape.
    fn event_order_row(
        ((_, event_seq), (digest, tx_digest, time)): (EventId, EventIndex),
    ) -> (TransactionEventsDigest, TransactionDigest, usize, u64) {
        (digest, tx_digest, event_seq, time)
    }

    /// Maps a keyed event-table row to the query result shape.
    fn keyed_event_row<K>(
        ((_, (_, event_seq)), (digest, tx_digest, time)): ((K, EventId), EventIndex),
    ) -> (TransactionEventsDigest, TransactionDigest, usize, u64) {
        (digest, tx_digest, event_seq, time)
    }

    /// Chains one range scan per retained history bucket, in
    /// global sequence order, collecting up to `limit` mapped rows. A bucket
    /// dropped while the scan runs contributes no rows.
    fn scan_history_buckets<K, V, R>(
        &self,
        select: impl Fn(&HistoryBucket) -> &TaggedDBMap<K, V>,
        range: impl RangeBounds<K> + Clone,
        limit: Option<usize>,
        reverse: bool,
        row: impl Fn((K, V)) -> R,
    ) -> IotaResult<Vec<R>>
    where
        K: Serialize + DeserializeOwned,
        V: Serialize + DeserializeOwned,
    {
        let mut results = Vec::new();
        for bucket in self.history_buckets(reverse) {
            if limit.is_some_and(|l| results.len() >= l) {
                break;
            }
            let remaining = limit.map_or(usize::MAX, |l| l - results.len());
            let index = select(&bucket);
            let iter = if reverse {
                Either::Left(index.safe_range_iter_reversed(range.clone()))
            } else {
                Either::Right(index.safe_range_iter(range.clone()))
            };
            for result in iter.take(remaining) {
                // A scan of a dropped bucket yields one error and nothing else.
                let Some(entry) = absent_if_dropped(result.map(Some))? else {
                    break;
                };
                results.push(row(entry));
            }
        }
        Ok(results)
    }

    pub fn all_events(
        &self,
        tx_seq: TxSequenceNumber,
        event_seq: usize,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<(TransactionEventsDigest, TransactionDigest, usize, u64)>> {
        self.require_jsonrpc()?;
        let range = if descending {
            (Bound::Unbounded, Bound::Included((tx_seq, event_seq)))
        } else {
            (Bound::Included((tx_seq, event_seq)), Bound::Unbounded)
        };
        self.scan_history_buckets(
            |bucket| &bucket.event_order,
            range,
            Some(limit),
            descending,
            Self::event_order_row,
        )
    }

    fn get_event_from_index<KeyT: Clone + Serialize + DeserializeOwned>(
        &self,
        select: impl Fn(&HistoryBucket) -> &TaggedDBMap<(KeyT, EventId), EventIndex>,
        key: &KeyT,
        tx_seq: TxSequenceNumber,
        event_seq: usize,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<(TransactionEventsDigest, TransactionDigest, usize, u64)>> {
        let range = if descending {
            (key.clone(), (TxSequenceNumber::MIN, 0))..=(key.clone(), (tx_seq, event_seq))
        } else {
            (key.clone(), (tx_seq, event_seq))..=(key.clone(), (TxSequenceNumber::MAX, usize::MAX))
        };
        self.scan_history_buckets(
            select,
            range,
            Some(limit),
            descending,
            Self::keyed_event_row,
        )
    }

    pub fn events_by_module_id(
        &self,
        module: &ModuleId,
        tx_seq: TxSequenceNumber,
        event_seq: usize,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<(TransactionEventsDigest, TransactionDigest, usize, u64)>> {
        self.require_jsonrpc()?;
        self.get_event_from_index(
            |bucket| &bucket.event_by_move_module,
            module,
            tx_seq,
            event_seq,
            limit,
            descending,
        )
    }

    pub fn events_by_move_event_struct_name(
        &self,
        struct_name: &StructTag,
        tx_seq: TxSequenceNumber,
        event_seq: usize,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<(TransactionEventsDigest, TransactionDigest, usize, u64)>> {
        self.require_jsonrpc()?;
        self.get_event_from_index(
            |bucket| &bucket.event_by_move_event,
            struct_name,
            tx_seq,
            event_seq,
            limit,
            descending,
        )
    }

    pub fn events_by_move_event_module(
        &self,
        module_id: &ModuleId,
        tx_seq: TxSequenceNumber,
        event_seq: usize,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<(TransactionEventsDigest, TransactionDigest, usize, u64)>> {
        self.require_jsonrpc()?;
        self.get_event_from_index(
            |bucket| &bucket.event_by_event_module,
            module_id,
            tx_seq,
            event_seq,
            limit,
            descending,
        )
    }

    pub fn events_by_sender(
        &self,
        sender: &Address,
        tx_seq: TxSequenceNumber,
        event_seq: usize,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<(TransactionEventsDigest, TransactionDigest, usize, u64)>> {
        self.require_jsonrpc()?;
        self.get_event_from_index(
            |bucket| &bucket.event_by_sender,
            sender,
            tx_seq,
            event_seq,
            limit,
            descending,
        )
    }

    /// The events indexed under a timestamp in `start_time..=end_time`, in
    /// time order, continuing at `cursor`, an event of an earlier page,
    /// which the result includes. Empty for a `cursor` no retained bucket
    /// holds.
    pub fn event_iterator(
        &self,
        start_time: u64,
        end_time: u64,
        cursor: Option<EventId>,
        limit: usize,
        descending: bool,
    ) -> IotaResult<Vec<(TransactionEventsDigest, TransactionDigest, usize, u64)>> {
        self.require_jsonrpc()?;
        if start_time > end_time {
            return Ok(vec![]);
        }
        // Rows are ordered by timestamp first, so a page continues from the
        // cursor event's own timestamp, not from the range's edge.
        let cursor = match cursor {
            Some(cursor) => match self.event_timestamp(cursor)? {
                Some(time) => Some((time.clamp(start_time, end_time), cursor)),
                // Scanning from the range's edge instead would repeat the
                // events of earlier pages.
                None => return Ok(vec![]),
            },
            None => None,
        };
        let range = if descending {
            let (time, event) = cursor.unwrap_or((end_time, (TxSequenceNumber::MAX, usize::MAX)));
            (start_time, (TxSequenceNumber::MIN, 0))..=(time, event)
        } else {
            let (time, event) = cursor.unwrap_or((start_time, (TxSequenceNumber::MIN, 0)));
            (time, event)..=(end_time, (TxSequenceNumber::MAX, usize::MAX))
        };
        self.scan_history_buckets(
            |bucket| &bucket.event_by_time,
            range,
            Some(limit),
            descending,
            Self::keyed_event_row,
        )
    }

    /// The timestamp `event` is indexed under, `None` if no retained bucket
    /// holds it.
    pub fn event_timestamp(&self, event: EventId) -> IotaResult<Option<u64>> {
        for bucket in self.history.iter(true) {
            if let Some((_, _, time)) = absent_if_dropped(bucket.event_order.get(&event))? {
                return Ok(Some(time));
            }
        }
        Ok(None)
    }

    pub fn get_dynamic_field_ids_iterator(
        &self,
        object: ObjectId,
        cursor: Option<ObjectId>,
    ) -> IotaResult<impl Iterator<Item = Result<ObjectId, TypedStoreError>> + '_> {
        self.require_jsonrpc()?;
        Ok(self
            .tables
            .dynamic_field
            .safe_iter_with_prefix_after(&object, cursor.as_ref())
            .map_ok(|(key, ())| key.field_id))
    }

    /// Whether `field_id` is an indexed dynamic field of `object`.
    pub fn dynamic_field_exists(&self, object: ObjectId, field_id: ObjectId) -> IotaResult<bool> {
        self.require_jsonrpc()?;
        Ok(self
            .tables
            .dynamic_field
            .contains_key(&DynamicFieldKey::new(object, field_id))?)
    }

    /// Objects owned by `owner` in owner-index order (grouped by type, coins
    /// by descending balance, then by id), resolving the fields the index does
    /// not store from the object store. The page resumes strictly after
    /// `cursor`, whether or not the object it names is still there.
    ///
    /// Returns at most `limit` objects `filter` keeps, read from at most
    /// `max_read` index rows, and the cursor to continue from when rows are
    /// left: that of the last row read, which need not be on the page. So a
    /// page can hold fewer than `limit` objects, or none, and still have a
    /// next one; a full page does not read further to find out whether more
    /// objects match, so the last page can be empty.
    ///
    /// A `filter` that pins the object type narrows the scan to that type's
    /// rows; any other filter walks everything `owner` holds.
    ///
    /// The rows are read as of the snapshot `snapshot` names if this node
    /// still keeps it, otherwise as of a new snapshot of the latest indexed
    /// checkpoint, which is kept for the next page when there is one.
    pub fn get_owner_objects(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        snapshot: Option<PageSnapshotRef>,
        limit: usize,
        filter: Option<IotaObjectDataFilter>,
        max_read: usize,
        object_store: &dyn ObjectStore,
    ) -> IotaResult<OwnedObjectsPage> {
        self.require_jsonrpc()?;
        let cursor_key = cursor.map(|cursor| OwnerIndexKey::for_cursor(owner, cursor));
        let mut results = Vec::new();
        if limit == 0 {
            return Ok(OwnedObjectsPage {
                objects: results,
                next_cursor: None,
                snapshot: None,
            });
        }
        let type_filter = owner_scan_filter(filter.as_ref());
        // Only address-owned objects are indexed.
        let row_owner = Owner::Address(owner);
        // The row holds every field a filter looks at, so only the objects a
        // filter keeps are read.
        let keeps = |key: &OwnerIndexKey, info: &OwnerIndexInfo| {
            filter.as_ref().is_none_or(|filter| {
                filter.matches_fields(
                    &key.object_id,
                    info.version,
                    &ObjectType::Struct(info.object_type.clone().into()),
                    &row_owner,
                )
            })
        };
        // Held until the page is built, which keeps the object versions the
        // rows name readable.
        let page = self
            .page_snapshots
            .acquire(snapshot, &self.tables.watermark)?;
        let mut rows = self.owner_iter_at(
            owner,
            cursor_key.as_ref(),
            type_filter,
            page.snapshot.clone(),
        )?;
        let mut read = 0;
        let mut last_read = None;
        loop {
            let mut matched = Vec::new();
            while matched.len() < limit - results.len() && read < max_read {
                let Some(row) = rows.next() else {
                    break;
                };
                let (key, info) = row?;
                read += 1;
                last_read = Some(OwnedObjectCursor::from(&key));
                // The cursor's object moved to a later key because its
                // balance changed; it was returned on the previous page.
                if Some(key.object_id) != cursor.map(|cursor| cursor.object_id)
                    && keeps(&key, &info)
                {
                    matched.push((key, info));
                }
            }
            if matched.is_empty() {
                break;
            }
            // The row's version, not the latest: the latest may belong to an
            // object this owner has since transferred away or spent.
            let keys: Vec<ObjectKey> = matched
                .iter()
                .map(|(key, info)| ObjectKey(key.object_id, info.version))
                .collect();
            let objects = object_store.try_multi_get_objects_by_key(&keys)?;
            for ((key, _), object) in matched.iter().zip(objects) {
                // Gone since the row was read; the next rows fill its place.
                let Some(object) = object else {
                    continue;
                };
                results.push((object, OwnedObjectCursor::from(key)));
            }
            if results.len() == limit || read == max_read {
                break;
            }
        }
        let next_cursor = match rows.next() {
            None => None,
            Some(row) => {
                row?;
                last_read
            }
        };
        let snapshot = page.reference.filter(|_| next_cursor.is_some());
        if let Some(snapshot) = snapshot {
            self.page_snapshots.extend(snapshot);
        }
        Ok(OwnedObjectsPage {
            objects: results,
            next_cursor,
            snapshot,
        })
    }

    /// Owner-index rows of `owner`, narrowed by `type_filter` (excluding rows
    /// whose type only collides with it by hash) and, when given, resuming
    /// right after `cursor`.
    pub(crate) fn owner_iter(
        &self,
        owner: Address,
        cursor: Option<&OwnerIndexKey>,
        type_filter: OwnerTypeFilter,
    ) -> IotaResult<
        impl Iterator<Item = Result<(OwnerIndexKey, OwnerIndexInfo), TypedStoreError>> + '_,
    > {
        self.owner_iter_at(owner, cursor, type_filter, None)
    }

    /// [`Self::owner_iter`] as of `snapshot`, or of the current state when it
    /// is `None`.
    pub(crate) fn owner_iter_at(
        &self,
        owner: Address,
        cursor: Option<&OwnerIndexKey>,
        type_filter: OwnerTypeFilter,
        snapshot: Option<Arc<SharedDbSnapshot>>,
    ) -> IotaResult<
        impl Iterator<Item = Result<(OwnerIndexKey, OwnerIndexInfo), TypedStoreError>> + '_,
    > {
        let (lower_bound, upper_bound) = owner_bounds(owner, cursor, &type_filter);
        let range = (lower_bound, Bound::Excluded(upper_bound));
        let rows = match snapshot {
            Some(snapshot) => self
                .tables
                .owner
                .safe_range_iter_at_shared_snapshot(snapshot, range),
            None => self.tables.owner.safe_range_iter(range),
        };
        Ok(rows.filter(move |result| match result {
            // Post-filter out hash collisions based on the full `StructTag` stored in the
            // value.
            Ok((_, info)) => match &type_filter {
                OwnerTypeFilter::None => true,
                OwnerTypeFilter::BaseType { tag, .. } => {
                    info.object_type.address() == tag.address()
                        && info.object_type.module() == tag.module()
                        && info.object_type.name() == tag.name()
                }
                OwnerTypeFilter::ExactType { tag, .. } => info.object_type == *tag,
            },
            // Don't filter out DB errors — let them pass through to the caller.
            Err(_) => true,
        }))
    }

    /// Coins owned by `owner`, in owner-index order (balance-descending within
    /// a type). `coin_type` narrows the scan to `Coin<coin_type>`; `None` scans
    /// every coin type. `cursor` works as in [`Self::get_owner_objects`].
    ///
    /// Each row carries the coin's `T`, which the JSON-RPC `coinType` field
    /// reports, not the object's `Coin<T>` type.
    ///
    /// Like [`Self::get_owner_objects`], a page reads at most `max_read` rows,
    /// so it can hold fewer than `limit` coins, or none, and still have a next
    /// one, and it reads from a snapshot that is kept for the next page when
    /// there is one.
    pub fn get_owned_coins(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        snapshot: Option<PageSnapshotRef>,
        coin_type: Option<TypeTag>,
        limit: usize,
        max_read: usize,
        object_store: &dyn ObjectStore,
    ) -> IotaResult<OwnedCoinsPage> {
        self.require_jsonrpc()?;
        let tag = coin_type.map_or_else(coin_base_type, StructTag::new_coin);
        let filter = OwnerTypeFilter::from_struct_tag(Some(&tag));
        let cursor_key = cursor.map(|cursor| OwnerIndexKey::for_cursor(owner, cursor));
        let mut results = Vec::new();
        if limit == 0 {
            return Ok(OwnedCoinsPage {
                coins: results,
                next_cursor: None,
                snapshot: None,
            });
        }
        // Held until the page is built, which keeps the object versions the
        // rows name readable.
        let page = self
            .page_snapshots
            .acquire(snapshot, &self.tables.watermark)?;
        let mut rows =
            self.owner_iter_at(owner, cursor_key.as_ref(), filter, page.snapshot.clone())?;
        let mut read = 0;
        let mut last_read = None;
        loop {
            // The rows the page still needs, then their coins in one read.
            let mut batch = Vec::new();
            while batch.len() < limit - results.len() && read < max_read {
                let Some(row) = rows.next() else {
                    break;
                };
                let (key, info) = row?;
                read += 1;
                last_read = Some(OwnedObjectCursor::from(&key));
                if Some(key.object_id) != cursor.map(|cursor| cursor.object_id) {
                    batch.push((key, info));
                }
            }
            if batch.is_empty() {
                break;
            }
            let keys: Vec<ObjectKey> = batch
                .iter()
                .map(|(key, info)| ObjectKey(key.object_id, info.version))
                .collect();
            let objects = object_store.try_multi_get_objects_by_key(&keys)?;
            for ((key, info), object) in batch.iter().zip(objects) {
                // Gone since the row was read; the next rows fill its place.
                let Some(object) = object else {
                    continue;
                };
                let Some(coin) = CoinInfo::from_object(&object) else {
                    continue;
                };
                // A row the coin filters yield is a `Coin<T>`, so the inner
                // type is always there.
                let Some(coin_type) = info.object_type.opt_coin_type().cloned() else {
                    continue;
                };
                results.push((coin_type, key.object_id, coin, OwnedObjectCursor::from(key)));
            }
            if results.len() == limit || read == max_read {
                break;
            }
        }
        let next_cursor = match rows.next() {
            None => None,
            Some(row) => {
                row?;
                last_read
            }
        };
        let snapshot = page.reference.filter(|_| next_cursor.is_some());
        if let Some(snapshot) = snapshot {
            self.page_snapshots.extend(snapshot);
        }
        Ok(OwnedCoinsPage {
            coins: results,
            next_cursor,
            snapshot,
        })
    }

    /// The cursors of `owner`'s next `limit` rows of `Coin<coin_type>` after
    /// `cursor`, in the owner index's order, largest balance first; each
    /// carries the balance the row was written with. Reads no object.
    pub fn owned_coin_rows(
        &self,
        owner: Address,
        cursor: Option<&OwnedObjectCursor>,
        coin_type: TypeTag,
        limit: usize,
    ) -> IotaResult<Vec<OwnedObjectCursor>> {
        self.require_jsonrpc()?;
        let tag = StructTag::new_coin(coin_type);
        let filter = OwnerTypeFilter::from_struct_tag(Some(&tag));
        let cursor_key = cursor.map(|cursor| OwnerIndexKey::for_cursor(owner, cursor));
        let mut rows = Vec::new();
        if limit == 0 {
            return Ok(rows);
        }
        for item in self.owner_iter(owner, cursor_key.as_ref(), filter)? {
            let (key, _) = item?;
            if Some(key.object_id) == cursor.map(|cursor| cursor.object_id) {
                continue;
            }
            rows.push(OwnedObjectCursor::from(&key));
            if rows.len() >= limit {
                break;
            }
        }
        Ok(rows)
    }

    /// The id of the `CoinMetadata<T>`, `TreasuryCap<T>` or `CoinManager<T>`
    /// object that `object_type` names, from the coin table; `None` for any
    /// other type and for a coin type the table has no such object of. The
    /// object may have been wrapped since, e.g. into a coin manager.
    pub fn find_coin_object_id(&self, object_type: &StructTag) -> IotaResult<Option<ObjectId>> {
        use iota_types::coin::{CoinMetadata, TreasuryCap};

        let (coin_type, pick): (StructTag, fn(&CoinIndexInfo) -> Option<ObjectId>) =
            if let Some(coin_type) = CoinMetadata::is_coin_metadata_with_coin_type(object_type) {
                (coin_type.clone(), |info| info.coin_metadata_object_id)
            } else if let Some(coin_type) = TreasuryCap::is_treasury_with_coin_type(object_type) {
                (coin_type.clone(), |info| info.treasury_object_id)
            } else if let Some(coin_type) = coin_manager_coin_type(object_type) {
                (coin_type, |info| info.coin_manager_object_id)
            } else {
                return Ok(None);
            };
        Ok(self
            .tables
            .coin
            .get(&CoinIndexKey { coin_type })?
            .and_then(|info| pick(&info)))
    }

    /// This method first gets the balance from `per_coin_type_balance` cache.
    /// On a cache miss, it gets the balance for passed in `coin_type` from
    /// the `all_balance` cache. Only on the second cache miss, we go to the
    /// database (expensive) and update the cache.
    pub fn get_balance(&self, owner: Address, coin_type: TypeTag) -> IotaResult<TotalBalance> {
        self.require_jsonrpc()?;
        self.jsonrpc_metrics.balance_lookup_from_total.inc();
        let force_disable_cache = read_size_from_env(ENV_VAR_DISABLE_INDEX_CACHE).unwrap_or(0) > 0;
        if force_disable_cache {
            return self.get_balance_from_db(owner, &coin_type);
        }

        if let Some(balance) = self
            .caches
            .per_coin_type_balance
            .get(&(owner, coin_type.clone()))
        {
            return balance;
        }
        // cache miss, lookup in all balance cache
        if let Some(Ok(all_balance)) = self.caches.all_balances.get(&owner) {
            if let Some(balance) = all_balance.get(&coin_type) {
                return Ok(*balance);
            }
        }
        let commits = self.caches.commit_count(owner);
        let balance = self.get_balance_from_db(owner, &coin_type);
        // The committer holds the owner's lock across its batch write and
        // cache merge, and counts the commit after the write; a value read
        // across a commit would get its delta applied twice, so it is
        // answered but not cached.
        let _lock = self.caches.locks.acquire_lock(owner);
        if self.caches.commit_count(owner) != commits {
            return balance;
        }
        // A reader ahead of this one may have filled the entry meanwhile.
        self.caches
            .per_coin_type_balance
            .get_with((owner, coin_type), move || balance)
    }

    /// This method gets the balance for all coin types from the `all_balance`
    /// cache. On a cache miss, we go to the database (expensive) and update
    /// the cache. This cache is dual purpose in the sense that it not only
    /// serves `get_AllBalance()` calls but is also used for serving
    /// `get_Balance()` queries.
    pub fn get_all_balance(&self, owner: Address) -> IotaResult<Arc<AllBalance>> {
        self.require_jsonrpc()?;
        self.jsonrpc_metrics.all_balance_lookup_from_total.inc();
        let force_disable_cache = read_size_from_env(ENV_VAR_DISABLE_INDEX_CACHE).unwrap_or(0) > 0;
        if force_disable_cache {
            return self.get_all_balances_from_db(owner);
        }

        if let Some(all_balance) = self.caches.all_balances.get(&owner) {
            return all_balance;
        }
        // Read and cached the same way as in `get_balance`.
        let commits = self.caches.commit_count(owner);
        let all_balance = self.get_all_balances_from_db(owner);
        let _lock = self.caches.locks.acquire_lock(owner);
        if self.caches.commit_count(owner) != commits {
            return all_balance;
        }
        self.caches
            .all_balances
            .get_with(owner, move || all_balance)
    }

    /// Sums the owner index's coin rows of `owner` for `Coin<coin_type>`.
    pub(super) fn get_balance_from_db(
        &self,
        owner: Address,
        coin_type: &TypeTag,
    ) -> IotaResult<TotalBalance> {
        self.jsonrpc_metrics.balance_lookup_from_db.inc();
        let tag = StructTag::new_coin(coin_type.clone());
        let filter = OwnerTypeFilter::from_struct_tag(Some(&tag));
        let mut balance = 0i128;
        let mut num_coins = 0i64;
        for item in self.owner_iter(owner, None, filter)? {
            let (key, _) = item?;
            balance += coin_balance(&key) as i128;
            num_coins += 1;
        }
        Ok(TotalBalance { balance, num_coins })
    }

    /// Sums the owner index's coin rows of `owner`, grouped by the coin type
    /// each row's value carries.
    pub(super) fn get_all_balances_from_db(&self, owner: Address) -> IotaResult<Arc<AllBalance>> {
        self.jsonrpc_metrics.all_balance_lookup_from_db.inc();
        let filter = OwnerTypeFilter::from_struct_tag(Some(&coin_base_type()));
        let mut balances: AllBalance = HashMap::new();
        for item in self.owner_iter(owner, None, filter)? {
            let (key, info) = item?;
            let Some(coin_type) = info.object_type.opt_coin_type().cloned() else {
                continue;
            };
            let entry = balances.entry(coin_type).or_default();
            entry.balance += coin_balance(&key) as i128;
            entry.num_coins += 1;
        }
        Ok(Arc::new(balances))
    }

    /// Turns a committed checkpoint's coin changes into the balance cache
    /// deltas, holding the affected owners' locks for as long as the returned
    /// value lives.
    pub(super) fn balance_cache_updates(
        &self,
        coin_changes: CoinBalanceChanges,
    ) -> IndexStoreCacheUpdates {
        if coin_changes.0.is_empty() {
            return IndexStoreCacheUpdates::default();
        }

        let addresses: HashSet<Address> = coin_changes.0.keys().map(|(owner, _)| *owner).collect();
        let _locks = self.caches.locks.acquire_locks(addresses.into_iter());

        let mut balance_changes: HashMap<Address, AllBalance> = HashMap::new();
        for ((owner, _), change) in coin_changes.0 {
            let entry = balance_changes
                .entry(owner)
                .or_default()
                .entry(change.coin_type)
                .or_insert(TotalBalance {
                    num_coins: 0,
                    balance: 0,
                });
            match (change.prior, change.current) {
                (Some(prior), Some(current)) => {
                    entry.balance += current as i128 - prior as i128;
                }
                (None, Some(current)) => {
                    entry.num_coins += 1;
                    entry.balance += current as i128;
                }
                (Some(prior), None) => {
                    entry.num_coins -= 1;
                    entry.balance -= prior as i128;
                }
                // The owner neither held the coin before the checkpoint nor
                // holds it after: a coin created and spent within it.
                (None, None) => {}
            }
        }

        let per_coin_type_balance_changes: Vec<_> = balance_changes
            .iter()
            .flat_map(|(address, balance_map)| {
                balance_map.iter().map(|(type_tag, balance)| {
                    (
                        (*address, type_tag.clone()),
                        Ok::<TotalBalance, IotaError>(*balance),
                    )
                })
            })
            .collect();
        let all_balance_changes: Vec<_> = balance_changes
            .into_iter()
            .map(|(address, balance_map)| {
                (
                    address,
                    Ok::<Arc<AllBalance>, IotaError>(Arc::new(balance_map)),
                )
            })
            .collect();
        IndexStoreCacheUpdates {
            _locks,
            per_coin_type_balance_changes,
            all_balance_changes,
        }
    }

    /// Records the commit of `updates` for readers that read the database
    /// without the owners' locks; see [`BalanceCaches::commits`]. Call it
    /// after the commit's write, with `updates` still holding the locks.
    pub(super) fn record_balance_commit(&self, updates: &IndexStoreCacheUpdates) {
        self.caches
            .record_commit(updates.all_balance_changes.iter().map(|(owner, _)| *owner));
    }

    /// Drops the affected entries, so the next read repopulates them from the
    /// database.
    pub(super) fn invalidate_balance_caches(&self, updates: &IndexStoreCacheUpdates) {
        self.caches.per_coin_type_balance.batch_invalidate(
            updates
                .per_coin_type_balance_changes
                .iter()
                .map(|(key, _)| key.clone()),
        );
        self.caches.all_balances.batch_invalidate(
            updates
                .all_balance_changes
                .iter()
                .map(|(address, _)| *address),
        );
    }

    /// Applies the deltas to the entries the caches already hold.
    pub(super) fn merge_balance_cache_updates(&self, updates: IndexStoreCacheUpdates) {
        self.update_per_coin_type_cache(updates.per_coin_type_balance_changes);
        self.update_all_balance_cache(updates.all_balance_changes);
    }

    fn update_per_coin_type_cache(
        &self,
        keys: impl IntoIterator<Item = ((Address, TypeTag), IotaResult<TotalBalance>)>,
    ) {
        self.caches
            .per_coin_type_balance
            .batch_merge(keys, Self::merge_balance);
    }

    fn merge_balance(
        old_balance: &IotaResult<TotalBalance>,
        balance_delta: &IotaResult<TotalBalance>,
    ) -> IotaResult<TotalBalance> {
        if let Ok(old_balance) = old_balance {
            if let Ok(balance_delta) = balance_delta {
                Ok(TotalBalance {
                    balance: old_balance.balance + balance_delta.balance,
                    num_coins: old_balance.num_coins + balance_delta.num_coins,
                })
            } else {
                balance_delta.clone()
            }
        } else {
            old_balance.clone()
        }
    }

    fn update_all_balance_cache(
        &self,
        keys: impl IntoIterator<Item = (Address, IotaResult<Arc<AllBalance>>)>,
    ) {
        self.caches
            .all_balances
            .batch_merge(keys, Self::merge_all_balance);
    }

    fn merge_all_balance(
        old_balance: &IotaResult<Arc<AllBalance>>,
        balance_delta: &IotaResult<Arc<AllBalance>>,
    ) -> IotaResult<Arc<AllBalance>> {
        if let Ok(old_balance) = old_balance {
            if let Ok(balance_delta) = balance_delta {
                // create a deep copy of the old balance hashmap
                let mut new_balance = old_balance.as_ref().clone();
                for (key, delta) in balance_delta.iter() {
                    let old = new_balance.get(key).unwrap_or(&TotalBalance {
                        balance: 0,
                        num_coins: 0,
                    });
                    let new_total = TotalBalance {
                        balance: old.balance + delta.balance,
                        num_coins: old.num_coins + delta.num_coins,
                    };

                    // Remove entries where num_coins becomes zero to prevent cache bloat
                    if new_total.num_coins == 0 {
                        new_balance.remove(key);
                    } else {
                        new_balance.insert(key.clone(), new_total);
                    }
                }
                Ok(Arc::new(new_balance))
            } else {
                balance_delta.clone()
            }
        } else {
            old_balance.clone()
        }
    }
}

/// The balance a coin's owner-index key carries. Panics on a row that is not
/// a coin's.
fn coin_balance(key: &OwnerIndexKey) -> u64 {
    !key.inverted_balance
        .expect("a coin owner-index row always carries a balance")
}

/// A [`LayoutResolver`] memoizing layouts by struct tag, for callers that
/// resolve many values of few types, e.g. scanning a dynamic-field table
/// whose entries share one type.
pub(crate) struct CachingLayoutResolver<'a> {
    resolver: &'a mut dyn LayoutResolver,
    layouts: HashMap<StructTag, A::MoveDatatypeLayout>,
}

impl<'a> CachingLayoutResolver<'a> {
    pub(crate) fn new(resolver: &'a mut dyn LayoutResolver) -> Self {
        Self {
            resolver,
            layouts: HashMap::new(),
        }
    }
}

impl LayoutResolver for CachingLayoutResolver<'_> {
    fn get_annotated_layout(
        &mut self,
        struct_tag: &StructTag,
    ) -> Result<A::MoveDatatypeLayout, IotaError> {
        if let Some(layout) = self.layouts.get(struct_tag) {
            return Ok(layout.clone());
        }
        let layout = self.resolver.get_annotated_layout(struct_tag)?;
        self.layouts.insert(struct_tag.clone(), layout.clone());
        Ok(layout)
    }
}

/// Resolves a `Field` object into the [`DynamicFieldInfo`] served by the
/// JSON-RPC API. Returns `None` when `o` is not a `Field` object, its layout
/// cannot be resolved, or a dynamic object field's value object is gone.
pub(crate) fn try_create_dynamic_field_info(
    o: &Object,
    object_store: &dyn ObjectStore,
    resolver: &mut dyn LayoutResolver,
) -> IotaResult<Option<DynamicFieldInfo>> {
    // Skip if not a move object
    let Some(move_object) = o.data.as_opt_struct() else {
        return Ok(None);
    };

    // Only dynamic field objects are resolvable
    if !move_object.struct_tag().is_dynamic_field() {
        return Ok(None);
    }

    let layout = match resolver.get_annotated_layout(move_object.struct_tag()) {
        Ok(annotated_layout) => annotated_layout.into_layout(),
        Err(e) => {
            error!(
                "unable to load layout for type `{:?}`: {e}",
                move_object.struct_tag()
            );
            return Ok(None);
        }
    };

    let field = DFV::FieldVisitor::deserialize(move_object.contents(), &layout).map_err(|e| {
        IotaError::ObjectDeserialization {
            error: e.to_string(),
        }
    })?;

    let type_ = field.kind;
    let name_type: TypeTag = type_tag_core_to_sdk(&field.name_layout.into());
    let bcs_name = field.name_bytes.to_owned();

    let name_value = BoundedVisitor::deserialize_value(field.name_bytes, field.name_layout)
        .map_err(|e| {
            warn!("{e}");
            IotaError::ObjectDeserialization {
                error: e.to_string(),
            }
        })?;

    let name = DynamicFieldName {
        type_tag: name_type,
        value: IotaMoveValue::from(name_value).to_json_value(),
    };

    let value_metadata = field.value_metadata().map_err(|e| {
        warn!("{e}");
        IotaError::ObjectDeserialization {
            error: e.to_string(),
        }
    })?;

    Ok(Some(match value_metadata {
        DFV::ValueMetadata::DynamicField(object_type) => DynamicFieldInfo {
            name,
            bcs_name,
            type_,
            object_type: object_type.to_canonical_string(/* with_prefix */ true),
            object_id: o.id(),
            version: o.version(),
            digest: o.digest(),
        },

        DFV::ValueMetadata::DynamicObjectField(object_id) => {
            // The wrapper is not rewritten when its child is mutated, so its
            // version is not the child's.
            let Some(object) = object_store.try_get_object(&object_id)? else {
                return Ok(None);
            };
            let version = object.version();
            let digest = object.digest();
            let object_type = object.data.opt_object_type().unwrap().clone();

            DynamicFieldInfo {
                name,
                bcs_name,
                type_,
                object_type: object_type.to_string(),
                object_id,
                version,
                digest,
            }
        }
    }))
}
