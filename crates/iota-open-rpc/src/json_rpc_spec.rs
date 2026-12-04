// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The OpenRPC document of the JSON-RPC API, shared by the
//! `generate-json-rpc-spec` example and the `generate-spec` test.

// temporarily remove api ref content for indexer methods
// use iota_json_rpc::api::ExtendedApiOpenRpc;
use iota_json_rpc::{
    IotaRpcModule, coin_api::CoinReadApi, governance_api::GovernanceReadApi, iota_rpc_doc,
    read_api::ReadApi, transaction_builder_api::TransactionBuilderApi,
    transaction_execution_api::TransactionExecutionApi,
};
use iota_json_rpc_api::{ExtendedApiOpenRpc, IndexerApiOpenRpc, MoveUtilsOpenRpc};
use pretty_assertions::assert_str_eq;

use crate::examples::RpcExampleProvider;

/// The recorded document that [`spec_json`] must match.
pub const FILE_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/spec/openrpc.json",);

// TODO: This currently always use workspace version, which is not ideal.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Returns the OpenRPC document as pretty-printed JSON.
pub fn spec_json() -> String {
    let mut open_rpc = iota_rpc_doc(VERSION);
    open_rpc.add_module(ReadApi::rpc_doc_module());
    open_rpc.add_module(CoinReadApi::rpc_doc_module());
    open_rpc.add_module(IndexerApiOpenRpc::module_doc());
    open_rpc.add_module(TransactionExecutionApi::rpc_doc_module());
    open_rpc.add_module(TransactionBuilderApi::rpc_doc_module());
    open_rpc.add_module(GovernanceReadApi::rpc_doc_module());
    open_rpc.add_module(ExtendedApiOpenRpc::module_doc());
    open_rpc.add_module(MoveUtilsOpenRpc::module_doc());

    open_rpc.add_examples(RpcExampleProvider::new().examples());

    serde_json::to_string_pretty(&open_rpc).unwrap()
}

/// Panics if `spec` differs from the document recorded at [`FILE_PATH`].
pub fn assert_matches_recorded_spec(spec: &str) {
    let reference = std::fs::read_to_string(FILE_PATH).unwrap();
    assert_str_eq!(&reference, &format!("{spec}\n"));
}
