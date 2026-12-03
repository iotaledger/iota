// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_json_rpc_types::{
    DynamicFieldNameSchema, DynamicFieldPage, EventFilter, EventPage, IotaDynamicFieldInfo,
    IotaEvent, IotaEventID, IotaNameRecord, IotaObjectDataOptions, IotaObjectResponse,
    IotaObjectResponseQuery, IotaTransactionBlockResponse, IotaTransactionBlockResponseQuery,
    IotaTransactionBlockResponseQueryV2, ObjectsPage, OwnedObjectCursor, Page, SmartAccountsPage,
    TransactionBlocksPage,
    iota_primitives::{
        Address as AddressSchema, Base58 as Base58Schema, ObjectId as ObjectIdSchema,
    },
};
use iota_open_rpc_macros::open_rpc;
use iota_sdk_types::{Address, Digest, ObjectId, TransactionDigest};
use iota_types::{dynamic_field::DynamicFieldName, event::EventID};
use jsonrpsee::{core::RpcResult, proc_macros::rpc};

/// Provides methods to query transactions, events, or objects.
#[open_rpc(namespace = "iotax", tag = "Extended API")]
#[rpc(server, client, namespace = "iotax")]
pub trait IndexerApi {
    /// Return the list of objects owned by an address.
    ///
    /// A full node reads the pages that follow a cursor it returned from the
    /// state of the first page, for a few minutes at most, so they show the
    /// objects as they were then; query again without a cursor to see the
    /// latest state. A cursor of another full node, or one used after that
    /// time, reads the latest state instead.
    ///
    /// A full node reads a limited number of objects per page, so a page can
    /// hold fewer objects than `limit`, even none, while `hasNextPage` is
    /// true: keep fetching pages until `hasNextPage` is false. A full node
    /// also refuses filters with more than 10 nested levels or more than 64
    /// filters, counting each object ID of `ObjectIds`.
    #[rustfmt::skip]
    #[method(name = "getOwnedObjects")]
    #[schemars(with = "Page<IotaObjectResponse, OwnedObjectCursor>")]
    async fn get_owned_objects(
        &self,
        /// the owner's IOTA address
        #[schemars(with = "AddressSchema")]
        address: Address,
        /// the objects query criteria.
        query: Option<IotaObjectResponseQuery>,
        /// An optional paging cursor. If provided, the query will start from the next item after the specified cursor. Default to start from the first item if not specified.
        cursor: Option<OwnedObjectCursor>,
        /// Max number of items returned per page, default to [QUERY_MAX_RESULT_LIMIT] if not specified.
        limit: Option<usize>,
    ) -> RpcResult<ObjectsPage>;

    /// Return list of transactions for a specified query criteria.
    #[rustfmt::skip]
    #[method(name = "queryTransactionBlocks", version <= "1.2.10")]
    #[schemars(with = "Page<IotaTransactionBlockResponse, Base58>")]
    async fn query_transaction_blocks(
        &self,
        /// the transaction query criteria.
        query: IotaTransactionBlockResponseQuery,
        /// An optional paging cursor. If provided, the query will start from the next item after the specified cursor. Default to start from the first item if not specified.
        cursor: Option<TransactionDigest>,
        /// Maximum item returned per page, default to QUERY_MAX_RESULT_LIMIT if not specified.
        limit: Option<usize>,
        /// query result ordering, default to false (ascending order), oldest record first.
        descending_order: Option<bool>,
    ) -> RpcResult<TransactionBlocksPage>;

    /// Return list of transactions for a specified query criteria.
    #[rustfmt::skip]
    #[method(name = "queryTransactionBlocks")]
    #[schemars(with = "Page<IotaTransactionBlockResponse, Base58Schema>")]
    async fn query_transaction_blocks_v2(
        &self,
        /// the transaction query criteria.
        query: IotaTransactionBlockResponseQueryV2,
        /// An optional paging cursor. If provided, the query will start from the next item after the specified cursor. Default to start from the first item if not specified.
        #[schemars(with = "Option<Base58Schema>")]
        cursor: Option<TransactionDigest>,
        /// Maximum item returned per page, default to QUERY_MAX_RESULT_LIMIT if not specified.
        limit: Option<usize>,
        /// query result ordering, default to false (ascending order), oldest record first.
        descending_order: Option<bool>,
    ) -> RpcResult<TransactionBlocksPage>;

    /// Return list of events for a specified query criteria.
    #[rustfmt::skip]
    #[method(name = "queryEvents")]
    #[schemars(with = "Page<IotaEvent, IotaEventID>")]
    async fn query_events(
        &self,
        /// The event query criteria. See [Event filter](https://docs.iota.org/developer/iota-101/using-events#applying-event-filters) documentation for examples.
        query: EventFilter,
        /// optional paging cursor
        #[schemars(with = "Option<IotaEventID>")]
        cursor: Option<EventID>,
        /// maximum number of items per page, default to [QUERY_MAX_RESULT_LIMIT] if not specified.
        limit: Option<usize>,
        /// query result ordering, default to false (ascending order), oldest record first.
        descending_order: Option<bool>,
    ) -> RpcResult<EventPage>;

    /// Return the list of dynamic field objects owned by an object.
    #[rustfmt::skip]
    #[method(name = "getDynamicFields")]
    #[schemars(with = "Page<IotaDynamicFieldInfo, ObjectIdSchema>")]
    async fn get_dynamic_fields(
        &self,
        /// The ID of the parent object
        #[schemars(with = "ObjectIdSchema")]
        parent_object_id: ObjectId,
        /// An optional paging cursor. If provided, the query will start from the next item after the specified cursor. Default to start from the first item if not specified.
        #[schemars(with = "Option<ObjectIdSchema>")]
        cursor: Option<ObjectId>,
        /// Maximum item returned per page, default to [QUERY_MAX_RESULT_LIMIT] if not specified.
        limit: Option<usize>,
    ) -> RpcResult<DynamicFieldPage>;

    /// Return the ids of the `SmartAccount` objects that have the public key with the given
    /// `key_id` attached.
    #[rustfmt::skip]
    #[method(name = "getSmartAccounts")]
    #[schemars(with = "Page<ObjectIdSchema, ObjectIdSchema>")]
    async fn get_smart_accounts(
        &self,
        /// The hash of the public key: blake2b256(scheme flag || raw public key bytes).
        #[schemars(with = "Base58Schema")]
        key_id: Digest,
        /// An optional paging cursor. If provided, the query will start from the next item after the specified cursor. Default to start from the first item if not specified.
        #[schemars(with = "Option<ObjectIdSchema>")]
        cursor: Option<ObjectId>,
        /// Maximum item returned per page, default to [QUERY_MAX_RESULT_LIMIT] if not specified.
        limit: Option<usize>,
    ) -> RpcResult<SmartAccountsPage>;

    /// Return the dynamic field object information for a specified object
    #[rustfmt::skip]
    #[method(name = "getDynamicFieldObject")]
    async fn get_dynamic_field_object(
        &self,
        /// The ID of the queried parent object
        #[schemars(with = "ObjectIdSchema")]
        parent_object_id: ObjectId,
        /// The Name of the dynamic field
        #[schemars(with = "DynamicFieldNameSchema")]
        name: DynamicFieldName,
    ) -> RpcResult<IotaObjectResponse>;

    /// Return the dynamic field object information for a specified object with
    /// content options.
    #[rustfmt::skip]
    #[method(name = "getDynamicFieldObjectV2")]
    async fn get_dynamic_field_object_v2(
        &self,
        /// The ID of the queried parent object
        #[schemars(with = "ObjectIdSchema")]
        parent_object_id: ObjectId,
        /// The Name of the dynamic field
        #[schemars(with = "DynamicFieldNameSchema")]
        name: DynamicFieldName,
        /// Options for specifying the content to be returned
        options: Option<IotaObjectDataOptions>,
    ) -> RpcResult<IotaObjectResponse>;

    /// Return the resolved record for the given name.
    #[method(name = "iotaNamesLookup")]
    async fn iota_names_lookup(
        &self,
        /// The name to resolve
        name: &str,
    ) -> RpcResult<Option<IotaNameRecord>>;

    /// Return the resolved name for the given address.
    #[method(name = "iotaNamesReverseLookup")]
    async fn iota_names_reverse_lookup(
        &self,
        /// The address to resolve.
        #[schemars(with = "AddressSchema")]
        address: Address,
    ) -> RpcResult<Option<String>>;

    /// Find all registration NFTs for the given address.
    #[method(name = "iotaNamesFindAllRegistrationNFTs")]
    #[schemars(with = "Page<IotaObjectResponse, OwnedObjectCursor>")]
    async fn iota_names_find_all_registration_nfts(
        &self,
        #[schemars(with = "AddressSchema")] address: Address,
        cursor: Option<OwnedObjectCursor>,
        limit: Option<usize>,
        options: Option<IotaObjectDataOptions>,
    ) -> RpcResult<ObjectsPage>;
}
