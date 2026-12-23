// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The program of the tutorial "Create and Use a SmartAccount": it creates a
//! `SmartAccount` for a new key, sends a transaction from it, replaces its
//! key and finds it by the new key.
//!
//! It uses only crates published on crates.io, so it can be copied into a
//! project of its own. Run it against a local network started with
//! `iota-localnet start --force-regenesis --with-faucet`.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use iota_sdk_crypto::{IotaSigner, ed25519::Ed25519PrivateKey, simple::SimpleKeypair};
use iota_sdk_grpc_client::{GrpcClient, ResponseExt};
use iota_sdk_transaction_builder::{MoveAuthenticatorBuilder, TransactionBuilder};
use iota_sdk_types::{
    Address, ExecutionStatus, Input, ObjectId, ObjectReference, Owner, PublicKey,
    SharedObjectReference, SignedTransaction, Transaction, TransactionEffects, UserSignature,
    crypto::PersonalMessage, key_proof::key_proof_message_v1,
};
use serde_json::json;

const FAUCET_URL: &str = "http://127.0.0.1:9123/gas";
const GAS_BUDGET: u64 = 50_000_000;

#[tokio::main]
async fn main() -> Result<()> {
    // Connect to the local network.
    let client = GrpcClient::new_localnet()?;
    let gas_price = client.reference_gas_price().await?.into_inner();

    // A key for the account, and an address that pays for creating it.
    let account_key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let payer = SimpleKeypair::from(Ed25519PrivateKey::random());
    let payer_address = payer.public_key().derive_address();
    let payer_coin = fund(&client, payer_address).await?;
    println!("Payer: {payer_address}");

    // Create the account. The key's holder signs a key proof first.
    let account = create_account(&client, &payer, payer_coin, gas_price, &account_key).await?;
    let account_address = Address::from(account.object_id);
    println!("Account: {account_address}");

    // Fund the account, then send 1 IOTA from it, signed with its key.
    let account_coin = fund(&client, account_address).await?;
    let recipient = Ed25519PrivateKey::random().public_key().derive_address();
    let mut builder = TransactionBuilder::new(account_address);
    builder
        .gas([account_coin])
        .gas_budget(GAS_BUDGET)
        .gas_price(gas_price)
        .send_iota(recipient, 1_000_000_000u64);
    let transaction = builder.finish()?;
    let effects = send_from_account(&client, account, &account_key, transaction).await?;
    println!("Sent 1 IOTA to {recipient}");

    // Replace the account's key. The current key authenticates the
    // transaction; the new key's holder signs a key proof for the account.
    let new_key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let account_coin = gas_coin(&effects)?;
    let (chain_identifier, epoch) = chain_identifier_and_epoch(&client).await?;
    let rotation = |key_proof: Vec<u8>| -> Result<Transaction> {
        let mut builder = TransactionBuilder::new(account_address);
        builder
            .gas([account_coin])
            .gas_budget(GAS_BUDGET)
            .gas_price(gas_price);
        let account_input = builder.input(Input::Shared(SharedObjectReference::new(
            account.object_id,
            account.version,
            true,
        )));
        let new_public_key = builder
            .move_call(Address::FRAMEWORK, "public_key", "from_prefixed_bytes")
            .arguments(vec![prefixed(&new_key.public_key())])
            .result();
        builder
            .move_call(
                Address::FRAMEWORK,
                "smart_account_builtin_authenticator",
                "rotate_public_key",
            )
            .arguments((account_input, new_public_key, key_proof, epoch + 1));
        Ok(builder.finish()?)
    };
    let nonce = rotation(Vec::new())?
        .nonce()
        .context("a transaction with a gas coin has a nonce")?;
    let proof = key_proof(
        &new_key,
        &chain_identifier,
        account_address,
        false,
        &nonce,
        epoch + 1,
    )?;
    send_from_account(&client, account, &account_key, rotation(proof)?).await?;
    println!("Replaced the account's key");

    // Find the account by its new key.
    for _ in 0..30 {
        let accounts = client
            .smart_account_ids_by_key(&new_key.public_key())
            .collect(100)
            .await?
            .into_inner();
        if accounts.contains(&account.object_id) {
            println!("The new key controls: {accounts:?}");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    bail!("the node did not return the account for the new key")
}

/// Creates a `SmartAccount` with `account_key` attached, paid by `payer` with
/// `coin`, and returns the account's reference at its initial shared
/// version.
async fn create_account(
    client: &GrpcClient,
    payer: &SimpleKeypair,
    coin: ObjectReference,
    gas_price: u64,
    account_key: &SimpleKeypair,
) -> Result<ObjectReference> {
    let payer_address = payer.public_key().derive_address();
    let (chain_identifier, epoch) = chain_identifier_and_epoch(client).await?;
    let valid_until_epoch = epoch + 1;
    let build = |key_proof: Vec<u8>| -> Result<Transaction> {
        let mut builder = TransactionBuilder::new(payer_address);
        builder
            .gas([coin])
            .gas_budget(GAS_BUDGET)
            .gas_price(gas_price);
        let public_key = builder
            .move_call(Address::FRAMEWORK, "public_key", "from_prefixed_bytes")
            .arguments(vec![prefixed(&account_key.public_key())])
            .result();
        let account_builder = builder
            .move_call(
                Address::FRAMEWORK,
                "smart_account_builtin_authenticator",
                "builder_v1",
            )
            .arguments((public_key, key_proof, valid_until_epoch))
            .result();
        builder
            .move_call(Address::FRAMEWORK, "smart_account", "build_v1")
            .arguments(vec![account_builder]);
        Ok(builder.finish()?)
    };

    // The proof names the transaction's nonce, which comes from the gas coin.
    let nonce = build(Vec::new())?
        .nonce()
        .context("a transaction with a gas coin has a nonce")?;
    let proof = key_proof(
        account_key,
        &chain_identifier,
        payer_address,
        true,
        &nonce,
        valid_until_epoch,
    )?;
    let transaction = build(proof)?;
    let signature = payer.sign_transaction(&transaction)?;
    let effects = execute(client, transaction, vec![signature]).await?;

    let TransactionEffects::V1(effects) = effects else {
        bail!("unknown effects version");
    };
    let account = effects
        .created()
        .into_iter()
        .find(|created| matches!(created.owner(), Owner::Shared(_)))
        .context("the transaction created no shared object")?;
    Ok(*account.reference())
}

/// Signs `transaction`, sent by `account`, with `key`, executes it and returns
/// its effects.
async fn send_from_account(
    client: &GrpcClient,
    account: ObjectReference,
    key: &SimpleKeypair,
    transaction: Transaction,
) -> Result<TransactionEffects> {
    let signature = key.sign_transaction(&transaction)?.to_bytes();
    let authenticator = MoveAuthenticatorBuilder::new(account.object_id)
        .call_args(vec![signature])
        .finish(client)
        .await?;
    execute(
        client,
        transaction,
        vec![UserSignature::MoveAuthenticator(authenticator)],
    )
    .await
}

/// The key proof: `key`'s signature, as a personal message, over the text
/// that approves attaching it to `account`.
fn key_proof(
    key: &SimpleKeypair,
    chain_identifier: &[u8; 32],
    account: Address,
    new_account: bool,
    nonce: &[u8; 32],
    valid_until_epoch: u64,
) -> Result<Vec<u8>> {
    let message = key_proof_message_v1(
        chain_identifier,
        &account,
        new_account,
        nonce,
        valid_until_epoch,
    );
    let signature = key.sign_personal_message(&PersonalMessage(message.as_bytes().into()))?;
    Ok(signature.to_bytes())
}

/// `public_key` with its scheme flag in front.
fn prefixed(public_key: &PublicKey) -> Vec<u8> {
    [&[public_key.scheme().to_u8()], public_key.as_ref()].concat()
}

/// The chain identifier of the network and the current epoch.
async fn chain_identifier_and_epoch(client: &GrpcClient) -> Result<([u8; 32], u64)> {
    let response = client.service_info().await?;
    let chain_identifier = response.chain_id().context("no chain identifier")?;
    let epoch = response.epoch().context("no epoch")?;
    Ok((chain_identifier.into(), epoch))
}

/// Executes `transaction` and returns its effects, once the transaction is
/// in a checkpoint. Fails if its execution fails.
async fn execute(
    client: &GrpcClient,
    transaction: Transaction,
    signatures: Vec<UserSignature>,
) -> Result<TransactionEffects> {
    let executed = client
        .execute_transaction(SignedTransaction {
            transaction,
            signatures,
        })
        .checkpoint_inclusion_timeout_ms(30_000)
        .await?;
    let effects = executed.body().effects()?.effects()?;
    let TransactionEffects::V1(effects_v1) = &effects else {
        bail!("unknown effects version");
    };
    if let ExecutionStatus::Failure { error, command } = &effects_v1.status {
        bail!("the transaction failed in command {command:?}: {error:?}");
    }
    Ok(effects)
}

/// The reference that the gas coin has after `effects`.
fn gas_coin(effects: &TransactionEffects) -> Result<ObjectReference> {
    let TransactionEffects::V1(effects) = effects else {
        bail!("unknown effects version");
    };
    Ok(*effects.gas_object().context("no gas coin")?.reference())
}

/// Requests coins for `address` from the local faucet and returns one of them.
async fn fund(client: &GrpcClient, address: Address) -> Result<ObjectReference> {
    let response: serde_json::Value = reqwest::Client::new()
        .post(FAUCET_URL)
        .json(&json!({ "FixedAmountRequest": { "recipient": address.to_string() } }))
        .send()
        .await?
        .json()
        .await?;
    let coin_id: ObjectId = response
        .pointer("/transferredGasObjects/0/id")
        .and_then(|id| id.as_str())
        .ok_or_else(|| anyhow!("unexpected faucet response: {response}"))?
        .parse()?;
    for _ in 0..30 {
        if let Some(Ok(coin)) = client.objects([coin_id]).await?.body().first() {
            return Ok(coin.object_reference()?);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    bail!("the node does not serve the coin {coin_id}")
}
