// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Replaces the public key of a `SmartAccount`. The account keeps its address
//! and its objects; after the rotation only the new key signs for it.
//!
//! Run it against a local network started with
//! `iota-localnet start --force-regenesis --with-faucet`.

use anyhow::{Context, Result};
use docs_examples::smart_account::{
    account_transaction_builder, builtin_authenticator, chain_identifier_and_epoch, create_account,
    execute, expect_rejection, fund, key_proof, mutable_account_input, transaction_digest,
};
use iota_sdk_crypto::{ed25519::Ed25519PrivateKey, simple::SimpleKeypair};
use iota_sdk_grpc_client::GrpcClient;
use iota_sdk_types::{Address, ObjectReference, Transaction};

#[tokio::main]
async fn main() -> Result<()> {
    let client = GrpcClient::new_localnet()?;
    let gas_price = client.reference_gas_price().await?.into_inner();

    let old_key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let new_key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let account = create_account(&client, &old_key).await?;
    let account_address = Address::from(account.object_id);

    // The rotation is a transaction of the account, paid with its coin.
    let gas = fund(&client, account_address).await?;
    let (chain_identifier, epoch) = chain_identifier_and_epoch(&client).await?;
    let valid_until_epoch = epoch + 1;
    let rotation = |key_proof: Vec<u8>| -> Result<Transaction> {
        let mut builder = account_transaction_builder(account, gas, gas_price);
        let account_input = builder.input(mutable_account_input(account));
        let prefixed_new_key = prefixed_public_key(&new_key);
        let new_public_key = builder
            .move_call(Address::FRAMEWORK, "public_key", "from_prefixed_bytes")
            .arguments(vec![prefixed_new_key])
            .result();
        builder
            .move_call(
                Address::FRAMEWORK,
                "smart_account_builtin_authenticator",
                "rotate_public_key",
            )
            .arguments((account_input, new_public_key, key_proof, valid_until_epoch));
        Ok(builder.finish()?)
    };

    // The new key's holder approves the attach with a key proof for this
    // existing account: `new_account` is `false` and the account is named.
    let nonce = rotation(Vec::new())?
        .nonce()
        .context("a transaction with a gas coin has a nonce")?;
    let proof = key_proof(
        &new_key,
        &chain_identifier,
        account_address,
        false,
        &nonce,
        valid_until_epoch,
    )?;
    let transaction = rotation(proof)?;

    // The current key still authenticates the rotation itself.
    let authenticator =
        builtin_authenticator(&client, account.object_id, &old_key, &transaction).await?;
    let effects = execute(&client, transaction, vec![authenticator]).await?;
    println!(
        "Rotated the key in transaction {}",
        transaction_digest(&effects)?
    );

    // The new key signs for the account; the old key no longer does: the
    // built-in authenticator aborts on its signature.
    let gas = fund(&client, account_address).await?;
    send(&client, account, &new_key, gas, gas_price).await?;
    let gas = fund(&client, account_address).await?;
    expect_rejection(
        send(&client, account, &old_key, gas, gas_price).await,
        "builtin_authenticator_functions::builtin_authenticator_v1",
    )?;
    Ok(())
}

/// Sends 1 IOTA from `account`, signed with `key` and paid with `gas`.
async fn send(
    client: &GrpcClient,
    account: ObjectReference,
    key: &SimpleKeypair,
    gas: ObjectReference,
    gas_price: u64,
) -> Result<()> {
    let mut builder = account_transaction_builder(account, gas, gas_price);
    let recipient = Ed25519PrivateKey::random().public_key().derive_address();
    builder.send_iota(recipient, 1_000_000_000u64);
    let transaction = builder.finish()?;
    let authenticator = builtin_authenticator(client, account.object_id, key, &transaction).await?;
    let effects = execute(client, transaction, vec![authenticator]).await?;
    println!(
        "The account sent transaction {}",
        transaction_digest(&effects)?
    );
    Ok(())
}

/// `key`'s public key with its scheme flag in front, as
/// `public_key::from_prefixed_bytes` takes it.
fn prefixed_public_key(key: &SimpleKeypair) -> Vec<u8> {
    let public_key = key.public_key();
    [&[public_key.scheme().to_u8()], public_key.as_ref()].concat()
}
