// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Sends a transaction from a `SmartAccount`, authenticated by the built-in
//! authenticator, with an Ed25519, a Secp256k1 and a Secp256r1 key.
//!
//! Run it against a local network started with
//! `iota-localnet start --force-regenesis --with-faucet`.

use anyhow::Result;
use docs_examples::smart_account::{
    GAS_BUDGET, builtin_authenticator, create_account, execute, fund, transaction_digest,
};
use iota_sdk_crypto::{
    IotaSigner, ed25519::Ed25519PrivateKey, secp256k1::Secp256k1PrivateKey,
    secp256r1::Secp256r1PrivateKey, simple::SimpleKeypair,
};
use iota_sdk_grpc_client::GrpcClient;
use iota_sdk_transaction_builder::TransactionBuilder;
use iota_sdk_types::{Address, ObjectId};

#[tokio::main]
async fn main() -> Result<()> {
    let client = GrpcClient::new_localnet()?;

    for account_key in [
        SimpleKeypair::from(Ed25519PrivateKey::random()),
        SimpleKeypair::from(Secp256k1PrivateKey::random()),
        SimpleKeypair::from(Secp256r1PrivateKey::random()),
    ] {
        let account = create_account(&client, &account_key).await?;
        send_from_account(&client, account.object_id, &account_key).await?;
    }

    let account_key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let account = create_account(&client, &account_key).await?;
    send_sponsored(&client, account.object_id, &account_key).await?;
    Ok(())
}

/// Sends a transaction from `account` whose gas a sponsor pays.
async fn send_sponsored(
    client: &GrpcClient,
    account: ObjectId,
    account_key: &SimpleKeypair,
) -> Result<()> {
    let sender = Address::from(account);
    let sponsor = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sponsor_address = sponsor.public_key().derive_address();
    let sponsor_gas = fund(client, sponsor_address).await?;
    let gas_price = client.reference_gas_price().await?.into_inner();

    // The transaction moves nothing of the account's here: it only needs the
    // account to be its sender. The sponsor's coin pays the gas.
    let mut builder = TransactionBuilder::new(sender);
    builder
        .gas([sponsor_gas])
        .sponsor(sponsor_address)
        .gas_budget(GAS_BUDGET)
        .gas_price(gas_price)
        .move_call(Address::FRAMEWORK, "tx_context", "sender");
    let transaction = builder.finish()?;

    // The account authenticates as sender, the sponsor signs as gas owner.
    let authenticator = builtin_authenticator(client, account, account_key, &transaction).await?;
    let sponsor_signature = sponsor.sign_transaction(&transaction)?;
    let effects = execute(client, transaction, vec![authenticator, sponsor_signature]).await?;
    println!(
        "Account {sender} sent sponsored transaction {}",
        transaction_digest(&effects)?
    );
    Ok(())
}

/// Sends 1 IOTA from `account` to a new address, signed with `account_key`.
async fn send_from_account(
    client: &GrpcClient,
    account: ObjectId,
    account_key: &SimpleKeypair,
) -> Result<()> {
    // The account is the sender and pays the gas with its own coin.
    let sender = Address::from(account);
    let gas = fund(client, sender).await?;
    let gas_price = client.reference_gas_price().await?.into_inner();
    let recipient = Ed25519PrivateKey::random().public_key().derive_address();

    let mut builder = TransactionBuilder::new(sender);
    builder
        .gas([gas])
        .gas_budget(GAS_BUDGET)
        .gas_price(gas_price)
        .send_iota(recipient, 1_000_000_000u64);
    let transaction = builder.finish()?;

    // The sender's signature is a `MoveAuthenticator` that runs the built-in
    // authenticator with the key's signature over the transaction.
    let authenticator = builtin_authenticator(client, account, account_key, &transaction).await?;
    let effects = execute(client, transaction, vec![authenticator]).await?;
    println!(
        "{:?} account {sender} sent transaction {}",
        account_key.public_key().scheme(),
        transaction_digest(&effects)?
    );
    Ok(())
}
