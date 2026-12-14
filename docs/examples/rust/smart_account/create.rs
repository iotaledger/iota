// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Creates a `SmartAccount` with a public key attached.
//!
//! Run it against a local network started with
//! `iota-localnet start --force-regenesis --with-faucet`.

use anyhow::Result;
use docs_examples::smart_account::{
    chain_identifier_and_epoch, create_account_transaction, created_account, execute, fund,
};
use iota_sdk_crypto::{IotaSigner, ed25519::Ed25519PrivateKey, simple::SimpleKeypair};
use iota_sdk_grpc_client::GrpcClient;

#[tokio::main]
async fn main() -> Result<()> {
    let client = GrpcClient::new_localnet()?;

    // The key that the account will hold, and the address that pays for
    // creating it. Any address can create an account for any key, with the
    // key holder's proof.
    let account_key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let creator = SimpleKeypair::from(Ed25519PrivateKey::random());
    let creator_address = creator.public_key().derive_address();
    let gas = fund(&client, creator_address).await?;

    // The key proof names the network and expires after `valid_until_epoch`.
    let (chain_identifier, epoch) = chain_identifier_and_epoch(&client).await?;
    let valid_until_epoch = epoch + 1;
    let gas_price = client.reference_gas_price().await?.into_inner();

    let transaction = create_account_transaction(
        creator_address,
        gas,
        gas_price,
        &account_key,
        &chain_identifier,
        valid_until_epoch,
    )?;
    let signature = creator.sign_transaction(&transaction)?;
    let effects = execute(&client, transaction, vec![signature]).await?;

    let account = created_account(&effects)?;
    println!("Account address: {}", account.object_id);
    println!("Initial shared version: {}", account.version);
    Ok(())
}
