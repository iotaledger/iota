// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

mod examples;

use iota_json_rpc::{
    IotaRpcModule, coin_api::CoinReadApi, governance_api::GovernanceReadApi, iota_rpc_doc,
    read_api::ReadApi, transaction_builder_api::TransactionBuilderApi,
    transaction_execution_api::TransactionExecutionApi,
};
use iota_json_rpc_api::{ExtendedApiOpenRpc, IndexerApiOpenRpc, MoveUtilsOpenRpc};
use pretty_assertions::assert_str_eq;

use crate::examples::RpcExampleProvider;

/// Read by `ts-packages` and the docs site, so it must stay at this path.
const FILE_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/spec/openrpc.json");

// TODO: This currently always use workspace version, which is not ideal.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Checks the OpenRPC document against the recorded one; with `UPDATE` set,
/// writes it there instead.
#[test]
fn test_json_rpc_spec() {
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

    let content = serde_json::to_string_pretty(&open_rpc).unwrap() + "\n";

    if std::env::var_os("UPDATE").is_some() {
        std::fs::write(FILE_PATH, content)
            .unwrap_or_else(|e| panic!("failed to write {FILE_PATH}: {e}"));
        return;
    }
    let recorded = std::fs::read_to_string(FILE_PATH)
        .unwrap_or_else(|e| panic!("failed to read {FILE_PATH}: {e}"));
    assert_str_eq!(
        recorded,
        content,
        "the JSON-RPC spec changed; if intended, run \
         `UPDATE=1 cargo test -p iota-open-rpc --test generate-spec` to record it"
    );
}
