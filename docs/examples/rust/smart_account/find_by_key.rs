// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Finds the `SmartAccount`s a public key is attached to, over gRPC, JSON-RPC
//! and GraphQL.
//!
//! Run it against a local network started with
//! `iota-localnet start --force-regenesis --with-faucet`. The GraphQL step
//! runs only when `GRAPHQL_URL` is set, for example to
//! `http://127.0.0.1:9125/graphql` for a local network started with
//! `--with-graphql`.

use std::time::Duration;

use anyhow::{Result, bail, ensure};
use docs_examples::smart_account::create_account;
use iota_sdk_crypto::{ed25519::Ed25519PrivateKey, simple::SimpleKeypair};
use iota_sdk_grpc_client::GrpcClient;
use iota_sdk_types::{ObjectId, PublicKey, hash::Hasher};
use serde_json::{Value, json};

/// The JSON-RPC endpoint of a local network.
const JSON_RPC_URL: &str = "http://127.0.0.1:9000";

#[tokio::main]
async fn main() -> Result<()> {
    let client = GrpcClient::new_localnet()?;
    let key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let public_key = key.public_key();
    let account = create_account(&client, &key).await?.object_id;
    println!("Created account {account}");

    // gRPC takes the public key itself. The lookup reads an index that the
    // node fills as it processes checkpoints, so a new account shows up
    // shortly after the transaction that created it.
    let mut found = Vec::new();
    for _ in 0..30 {
        found = client
            .smart_account_ids_by_key(&public_key)
            .collect(100)
            .await?
            .into_inner();
        if found.contains(&account) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    ensure!(found.contains(&account), "gRPC did not return {account}");
    println!("gRPC: {found:?}");

    // JSON-RPC and GraphQL take the key ID instead.
    let key_id = key_id(&public_key);
    println!("Key ID: {key_id}");

    let response = json_rpc_smart_accounts(&key_id).await?;
    println!("JSON-RPC: {response}");
    let ids = response["result"]["data"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        ids.iter()
            .any(|id| id.as_str().and_then(|id| id.parse::<ObjectId>().ok()) == Some(account)),
        "JSON-RPC did not return {account}"
    );

    // GraphQL reads the indexer, which follows the chain behind the node.
    if let Ok(graphql_url) = std::env::var("GRAPHQL_URL") {
        let mut found = Vec::new();
        for _ in 0..30 {
            found = graphql_smart_accounts(&graphql_url, &key_id).await?;
            if found.contains(&account) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        ensure!(found.contains(&account), "GraphQL did not return {account}");
        println!("GraphQL: {found:?}");
    }
    Ok(())
}

/// The key ID of `public_key`: Blake2b256 of the scheme flag followed by the
/// raw key bytes, in Base58.
fn key_id(public_key: &PublicKey) -> String {
    let mut hasher = Hasher::new();
    hasher.update([public_key.scheme().to_u8()]);
    hasher.update(public_key.as_ref());
    hasher.finalize().to_base58()
}

/// Calls `iotax_getSmartAccounts` for `key_id`, the first page of at most 50
/// account IDs.
async fn json_rpc_smart_accounts(key_id: &str) -> Result<Value> {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "iotax_getSmartAccounts",
        "params": [key_id, null, 50]
    });
    let response: Value = reqwest::Client::new()
        .post(JSON_RPC_URL)
        .json(&request)
        .send()
        .await?
        .json()
        .await?;
    if let Some(error) = response.get("error") {
        bail!("JSON-RPC error: {error}");
    }
    Ok(response)
}

/// Queries the `smartAccounts` of `key_id` over GraphQL and returns the
/// addresses of the first page of at most 50.
async fn graphql_smart_accounts(graphql_url: &str, key_id: &str) -> Result<Vec<ObjectId>> {
    let query = "query ($keyId: String!) { \
        smartAccounts(first: 50, filter: { keyId: $keyId }) { nodes { address } } }";
    let response: Value = reqwest::Client::new()
        .post(graphql_url)
        .json(&json!({ "query": query, "variables": { "keyId": key_id } }))
        .send()
        .await?
        .json()
        .await?;
    if let Some(errors) = response.get("errors") {
        bail!("GraphQL errors: {errors}");
    }
    let nodes = response["data"]["smartAccounts"]["nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    Ok(nodes
        .iter()
        .filter_map(|node| node["address"].as_str()?.parse().ok())
        .collect())
}
