// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Sets the gas budget of `SmartAccount` transactions from a simulation:
//! - for a transaction sent by the account, whose authentication the simulation leaves out;
//! - for a transaction with a key proof, which names the gas coin;
//! - for a transaction sent by the account with a key proof, which needs both.
//!
//! Run it against a local network started with
//! `iota-localnet start --force-regenesis --with-faucet`.

use anyhow::{Context, Result, bail};
use docs_examples::smart_account::{
    GAS_BUDGET, account_transaction_builder, builtin_authenticator, chain_identifier_and_epoch,
    create_account, execute, fund, key_proof, mutable_account_input,
};
use iota_sdk_crypto::{IotaSigner, ed25519::Ed25519PrivateKey, simple::SimpleKeypair};
use iota_sdk_grpc_client::{GrpcClient, read_mask_fields::EpochField};
use iota_sdk_transaction_builder::TransactionBuilder;
use iota_sdk_types::{Address, ExecutionStatus, ObjectReference, Transaction, TransactionEffects};

#[tokio::main]
async fn main() -> Result<()> {
    let client = GrpcClient::new_localnet()?;
    let gas_price = client.reference_gas_price().await?.into_inner();

    send_with_budget_from_simulation(&client, gas_price).await?;
    create_with_budget_from_simulation(&client, gas_price).await?;
    rotate_with_budget_from_simulation(&client, gas_price).await?;
    Ok(())
}

/// Sends from a `SmartAccount` with a budget that covers the simulated gas and
/// the most that authentication can use.
async fn send_with_budget_from_simulation(client: &GrpcClient, gas_price: u64) -> Result<()> {
    let key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let account = create_account(client, &key).await?;
    let sender = Address::from(account.object_id);
    let gas = fund(client, sender).await?;
    let transfer = |gas_budget: u64| -> Result<Transaction> {
        let mut builder = TransactionBuilder::new(sender);
        let recipient = Ed25519PrivateKey::random().public_key().derive_address();
        builder
            .gas([gas])
            .gas_budget(gas_budget)
            .gas_price(gas_price)
            .send_iota(recipient, 1_000_000_000u64);
        Ok(builder.finish()?)
    };

    // The simulation runs the commands only: no authenticator runs in it.
    let simulated = simulated_gas_used(client, transfer(GAS_BUDGET)?).await?;
    // `max_auth_gas` is the most gas, in NANOS, that authentication may use.
    let max_auth_gas = protocol_attribute(client, "max_auth_gas").await?;
    let budget = with_margin(simulated) + max_auth_gas;
    let transaction = transfer(budget)?;

    let authenticator =
        builtin_authenticator(client, account.object_id, &key, &transaction).await?;
    let effects = execute(client, transaction, vec![authenticator]).await?;
    println!(
        "Send from the account: simulated {simulated}, budget {budget}, used {}",
        gas_used(&effects)?
    );
    Ok(())
}

/// Creates a `SmartAccount` with a budget from a simulation of the
/// transaction, key proof included.
async fn create_with_budget_from_simulation(client: &GrpcClient, gas_price: u64) -> Result<()> {
    let key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let creator = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sender = creator.public_key().derive_address();
    let gas = fund(client, sender).await?;
    let (chain_identifier, epoch) = chain_identifier_and_epoch(client).await?;
    let valid_until_epoch = epoch + 1;
    let create = |gas_budget: u64, key_proof: Vec<u8>| -> Result<Transaction> {
        create_account_with_budget(
            sender,
            gas,
            gas_price,
            gas_budget,
            &key,
            key_proof,
            valid_until_epoch,
        )
    };

    // The nonce comes from the gas coin, not from the budget: the proof
    // stays valid when the budget changes, as long as the coin stays.
    let nonce = create(GAS_BUDGET, Vec::new())?
        .nonce()
        .context("a transaction with a gas coin has a nonce")?;
    let proof = key_proof(
        &key,
        &chain_identifier,
        sender,
        true,
        &nonce,
        valid_until_epoch,
    )?;

    // Simulate with the coin that the proof names: with another coin, or with
    // none, the simulation reads another nonce and the proof check fails.
    let simulated = simulated_gas_used(client, create(GAS_BUDGET, proof.clone())?).await?;
    // The creator signs with a plain signature: no authenticator runs, so
    // nothing is added for authentication.
    let budget = with_margin(simulated);
    let transaction = create(budget, proof)?;
    let signature = creator.sign_transaction(&transaction)?;
    let effects = execute(client, transaction, vec![signature]).await?;
    println!(
        "Account creation: simulated {simulated}, budget {budget}, used {}",
        gas_used(&effects)?
    );
    Ok(())
}

/// Replaces the key of a `SmartAccount`: the transaction is sent by the
/// account and carries the new key's proof, so its simulation must use the
/// coin the proof names, and its budget must cover authentication.
async fn rotate_with_budget_from_simulation(client: &GrpcClient, gas_price: u64) -> Result<()> {
    let key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let new_key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let account = create_account(client, &key).await?;
    let account_address = Address::from(account.object_id);
    let gas = fund(client, account_address).await?;
    let (chain_identifier, epoch) = chain_identifier_and_epoch(client).await?;
    let valid_until_epoch = epoch + 1;
    let new_public_key = new_key.public_key();
    let prefixed_new_key = [&[new_public_key.scheme().to_u8()], new_public_key.as_ref()].concat();
    let rotate = |gas_budget: u64, key_proof: Vec<u8>| -> Result<Transaction> {
        let mut builder = account_transaction_builder(account, gas, gas_price);
        builder.gas_budget(gas_budget);
        let account_input = builder.input(mutable_account_input(account));
        let public_key = builder
            .move_call(Address::FRAMEWORK, "public_key", "from_prefixed_bytes")
            .arguments(vec![prefixed_new_key.clone()])
            .result();
        builder
            .move_call(
                Address::FRAMEWORK,
                "smart_account_builtin_authenticator",
                "rotate_public_key",
            )
            .arguments((account_input, public_key, key_proof, valid_until_epoch));
        Ok(builder.finish()?)
    };
    let nonce = rotate(GAS_BUDGET, Vec::new())?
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

    // Simulate with the coin that the proof names, then add the gas of
    // authentication, as for any transaction sent by the account.
    let simulated = simulated_gas_used(client, rotate(GAS_BUDGET, proof.clone())?).await?;
    let max_auth_gas = protocol_attribute(client, "max_auth_gas").await?;
    let budget = with_margin(simulated) + max_auth_gas;
    let transaction = rotate(budget, proof)?;
    let authenticator =
        builtin_authenticator(client, account.object_id, &key, &transaction).await?;
    let effects = execute(client, transaction, vec![authenticator]).await?;
    println!(
        "Key rotation: simulated {simulated}, budget {budget}, used {}",
        gas_used(&effects)?
    );
    Ok(())
}

/// `simulated` plus a tenth: the state the transaction reads can change
/// between the simulation and the execution, and with it the gas it uses.
fn with_margin(simulated: u64) -> u64 {
    simulated + simulated / 10
}

/// The transaction in which `sender` creates a `SmartAccount` for `key`, with
/// `key_proof` and the given gas budget.
fn create_account_with_budget(
    sender: Address,
    gas: ObjectReference,
    gas_price: u64,
    gas_budget: u64,
    key: &SimpleKeypair,
    key_proof: Vec<u8>,
    valid_until_epoch: u64,
) -> Result<Transaction> {
    let public_key = key.public_key();
    let prefixed_public_key = [&[public_key.scheme().to_u8()], public_key.as_ref()].concat();
    let mut builder = TransactionBuilder::new(sender);
    builder
        .gas([gas])
        .gas_budget(gas_budget)
        .gas_price(gas_price);
    let public_key = builder
        .move_call(Address::FRAMEWORK, "public_key", "from_prefixed_bytes")
        .arguments(vec![prefixed_public_key])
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
}

/// The gas that a simulation of `transaction` uses: computation and storage.
async fn simulated_gas_used(client: &GrpcClient, transaction: Transaction) -> Result<u64> {
    let simulated = client.simulate_transaction(transaction).await?.into_inner();
    let effects = simulated.executed_transaction()?.effects()?.effects()?;
    let TransactionEffects::V1(effects) = &effects else {
        bail!("unknown effects version");
    };
    if let ExecutionStatus::Failure { error, command } = &effects.status {
        bail!("the simulation failed in command {command:?}: {error:?}");
    }
    Ok(effects.gas_cost_summary.gas_used())
}

/// The gas that an executed transaction used: computation and storage.
fn gas_used(effects: &TransactionEffects) -> Result<u64> {
    let TransactionEffects::V1(effects) = effects else {
        bail!("unknown effects version");
    };
    Ok(effects.gas_cost_summary.gas_used())
}

/// Reads the protocol attribute `name` of the current epoch.
async fn protocol_attribute(client: &GrpcClient, name: &str) -> Result<u64> {
    let epoch = client
        .epoch()
        .read_mask(EpochField::attribute(name))
        .await?
        .into_inner();
    epoch
        .protocol_config
        .and_then(|config| config.attributes)
        .and_then(|attributes| attributes.attributes.get(name).cloned())
        .with_context(|| format!("the network does not set {name}"))?
        .parse()
        .with_context(|| format!("{name} is not a number"))
}
