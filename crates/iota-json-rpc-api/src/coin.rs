// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_json_rpc_types::{
    Balance, Coin, CoinPage, IotaCirculatingSupply, IotaCoinMetadata, IotaSupply,
    OwnedObjectCursor, Page, iota_primitives::Address as AddressSchema,
};
use iota_open_rpc_macros::open_rpc;
use iota_sdk_types::Address;
use jsonrpsee::{core::RpcResult, proc_macros::rpc};

/// Provides access to coin-related data such as coins owned by an address,
/// balances, or metadata.
#[open_rpc(namespace = "iotax", tag = "Coin Query API")]
#[rpc(server, client, namespace = "iotax")]
pub trait CoinReadApi {
    /// Return all Coin<`coin_type`> objects owned by an address.
    ///
    /// A full node reads the pages that follow a cursor it returned from the
    /// state of the first page, for a few minutes at most, so they show the
    /// coins as they were then; query again without a cursor to see the
    /// latest state. A full node also reads a limited number of objects per
    /// page, so a page can hold fewer coins than `limit`, even none, while
    /// `hasNextPage` is true: keep fetching pages until `hasNextPage` is
    /// false.
    #[rustfmt::skip]
    #[method(name = "getCoins")]
    #[schemars(with = "Page<Coin, OwnedObjectCursor>")]
    async fn get_coins(
        &self,
        /// the owner's IOTA address
        #[schemars(with = "AddressSchema")]
        owner: Address,
        /// optional type name for the coin (e.g., 0x168da5bf1f48dafc111b0a488fa454aca95e0b5e::usdc::USDC), default to 0x2::iota::IOTA if not specified.
        coin_type: Option<String>,
        /// optional paging cursor
        cursor: Option<OwnedObjectCursor>,
        /// maximum number of items per page
        limit: Option<usize>,
    ) -> RpcResult<CoinPage>;

    /// Return all Coin objects owned by an address.
    ///
    /// A full node reads the pages that follow a cursor it returned from the
    /// state of the first page, for a few minutes at most, so they show the
    /// coins as they were then; query again without a cursor to see the
    /// latest state. A full node also reads a limited number of objects per
    /// page, so a page can hold fewer coins than `limit`, even none, while
    /// `hasNextPage` is true: keep fetching pages until `hasNextPage` is
    /// false.
    #[rustfmt::skip]
    #[method(name = "getAllCoins")]
    #[schemars(with = "Page<Coin, OwnedObjectCursor>")]
    async fn get_all_coins(
        &self,
        /// the owner's IOTA address
        #[schemars(with = "AddressSchema")]
        owner: Address,
        /// optional paging cursor
        cursor: Option<OwnedObjectCursor>,
        /// maximum number of items per page
        limit: Option<usize>,
    ) -> RpcResult<CoinPage>;

    /// Return the total coin balance for one coin type, owned by the address owner.
    #[rustfmt::skip]
    #[method(name = "getBalance")]
    async fn get_balance(
        &self,
        /// the owner's IOTA address
        #[schemars(with = "AddressSchema")]
        owner: Address,
        /// optional type names for the coin (e.g., 0x168da5bf1f48dafc111b0a488fa454aca95e0b5e::usdc::USDC), default to 0x2::iota::IOTA if not specified.
        coin_type: Option<String>,
    ) -> RpcResult<Balance>;

    /// Return the total coin balance for all coin type, owned by the address owner.
    #[rustfmt::skip]
    #[method(name = "getAllBalances")]
    async fn get_all_balances(
        &self,
        /// the owner's IOTA address
        #[schemars(with = "AddressSchema")]
        owner: Address,
    ) -> RpcResult<Vec<Balance>>;

    /// Return metadata (e.g., symbol, decimals) for a coin.
    #[rustfmt::skip]
    #[method(name = "getCoinMetadata")]
    async fn get_coin_metadata(
        &self,
        /// type name for the coin (e.g., 0x168da5bf1f48dafc111b0a488fa454aca95e0b5e::usdc::USDC)
        coin_type: String,
    ) -> RpcResult<Option<IotaCoinMetadata>>;

    /// Return total supply for a coin.
    #[rustfmt::skip]
    #[method(name = "getTotalSupply")]
    async fn get_total_supply(
        &self,
        /// type name for the coin (e.g., 0x168da5bf1f48dafc111b0a488fa454aca95e0b5e::usdc::USDC)
        coin_type: String,
    ) -> RpcResult<IotaSupply>;

    /// Return the circulating supply summary.
    #[method(name = "getCirculatingSupply")]
    async fn get_circulating_supply(&self) -> RpcResult<IotaCirculatingSupply>;
}
