// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Steps shared by the `SmartAccount` examples, run against a local network
//! started with `iota-localnet start --force-regenesis --with-faucet`.
//!
//! The pages under
//! `docs/content/developer/account-abstraction/how-tos/smart-account/`
//! embed parts of this file by line number: check them when it changes.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use iota_sdk_crypto::{IotaSigner, ed25519::Ed25519PrivateKey, simple::SimpleKeypair};
use iota_sdk_grpc_client::{GrpcClient, ResponseExt, read_mask_fields::EpochField};
use iota_sdk_transaction_builder::{MoveAuthenticatorBuilder, TransactionBuilder, assigned};
use iota_sdk_types::{
    Address, ClaimAccountTransaction, ExecutionStatus, GasPayment, Input, MovePackageData,
    ObjectId, ObjectReference, Owner, SharedObjectReference, SignedTransaction, SmartAccountClaim,
    StructTag, Transaction, TransactionDigest, TransactionEffects, TransactionExpiration,
    TransactionKind, TransactionV1, UserSignature, Version, crypto::PersonalMessage,
    key_proof::key_proof_message_v1,
};
use serde_json::json;

/// The faucet of a local network.
pub const FAUCET_URL: &str = "http://127.0.0.1:9123/gas";

/// The gas budget of the example transactions, in NANOS.
pub const GAS_BUDGET: u64 = 50_000_000;

/// Requests coins from the local faucet for `address` and returns the
/// reference of one of them, once the node serves it.
pub async fn fund(client: &GrpcClient, address: Address) -> Result<ObjectReference> {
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

/// Returns the network's chain identifier, the digest of its genesis
/// checkpoint, and the current epoch.
pub async fn chain_identifier_and_epoch(client: &GrpcClient) -> Result<([u8; 32], u64)> {
    let response = client.service_info().await?;
    let chain_identifier = response
        .chain_id()
        .context("the response names no chain identifier")?;
    let epoch = response.epoch().context("the response names no epoch")?;
    Ok((chain_identifier.into(), epoch))
}

/// The key proof: `key`'s signature, as a personal message, over the text
/// that approves attaching it to `account`.
///
/// For a new account, `account` is the sender of the transaction and
/// `new_account` is `true`. `nonce` is the nonce of the transaction that
/// checks the proof.
pub fn key_proof(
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

/// Signs `transaction` with `account`'s key and returns the `MoveAuthenticator`
/// that authenticates it for `account`.
pub async fn builtin_authenticator(
    client: &GrpcClient,
    account: ObjectId,
    key: &SimpleKeypair,
    transaction: &Transaction,
) -> Result<UserSignature> {
    // The key's plain signature over the transaction, in the flag-prefixed
    // format of its scheme, is the authenticator's one argument.
    let signature = key.sign_transaction(transaction)?.to_bytes();
    move_authenticator(client, account, signature).await
}

/// Returns the `MoveAuthenticator` that authenticates a transaction for
/// `account` with the built-in authenticator, given its one argument
/// `signature`: a signature over the transaction by the account's key, in the
/// flag-prefixed format of the key's scheme.
pub async fn move_authenticator(
    client: &GrpcClient,
    account: ObjectId,
    signature: Vec<u8>,
) -> Result<UserSignature> {
    // The builder reads the account for its initial shared version.
    let authenticator = MoveAuthenticatorBuilder::new(account)
        .call_args(vec![signature])
        .finish(client)
        .await?;
    Ok(UserSignature::MoveAuthenticator(authenticator))
}

/// Executes `transaction` with `signatures` and returns its effects. Fails if
/// the transaction is rejected or its execution fails.
pub async fn execute(
    client: &GrpcClient,
    transaction: Transaction,
    signatures: Vec<UserSignature>,
) -> Result<TransactionEffects> {
    // Waiting for the checkpoint makes the transaction's results readable
    // from the node as soon as this returns.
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

/// Creates a `SmartAccount` with `key` attached, paid by a new funded address,
/// and returns the account's reference at its initial shared version.
pub async fn create_account(client: &GrpcClient, key: &SimpleKeypair) -> Result<ObjectReference> {
    let creator = SimpleKeypair::from(Ed25519PrivateKey::random());
    let creator_address = creator.public_key().derive_address();
    let gas = fund(client, creator_address).await?;
    let (chain_identifier, epoch) = chain_identifier_and_epoch(client).await?;
    let gas_price = client.reference_gas_price().await?.into_inner();
    let transaction = create_account_transaction(
        creator_address,
        gas,
        gas_price,
        key,
        &chain_identifier,
        epoch + 1,
    )?;
    let signature = creator.sign_transaction(&transaction)?;
    let effects = execute(client, transaction, vec![signature]).await?;
    created_account(&effects)
}

/// The account as a mutable shared input of a transaction that changes it.
/// `account` holds the account's initial shared version.
pub fn mutable_account_input(account: ObjectReference) -> Input {
    Input::Shared(SharedObjectReference::new(
        account.object_id,
        account.version,
        true,
    ))
}

/// A builder for a transaction sent by `account` and paid with `gas`, a coin
/// of the account.
pub fn account_transaction_builder(
    account: ObjectReference,
    gas: ObjectReference,
    gas_price: u64,
) -> TransactionBuilder {
    let mut builder = TransactionBuilder::new(Address::from(account.object_id));
    builder
        .gas([gas])
        .gas_budget(GAS_BUDGET)
        .gas_price(gas_price);
    builder
}

/// Publishes the Move package at `path`, relative to this crate, and returns
/// its ID and the reference of its package metadata object, which the
/// authenticator function references are created from.
pub async fn publish_package(
    client: &GrpcClient,
    path: &str,
) -> Result<(ObjectId, ObjectReference)> {
    let package_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    let compiled_package = iota_move_build::BuildConfig::new_for_testing().build(&package_path)?;
    let modules = compiled_package
        .get_modules()
        .map(|module| {
            let mut bytes = Vec::new();
            module.serialize(&mut bytes)?;
            Ok(bytes)
        })
        .collect::<Result<Vec<_>>>()?;
    let dependencies = compiled_package.get_dependency_storage_package_ids();

    let publisher = SimpleKeypair::from(Ed25519PrivateKey::random());
    let publisher_address = publisher.public_key().derive_address();
    let gas = fund(client, publisher_address).await?;
    let gas_price = client.reference_gas_price().await?.into_inner();
    let mut builder = TransactionBuilder::new(publisher_address);
    builder
        .gas([gas])
        .gas_budget(GAS_BUDGET)
        .gas_price(gas_price);
    builder
        .publish_package(MovePackageData::new(modules, dependencies))
        .upgrade_cap("upgrade_cap");
    builder.transfer_objects(publisher_address, [assigned("upgrade_cap")]);
    let transaction = builder.finish()?;
    let signature = publisher.sign_transaction(&transaction)?;
    let effects = execute(client, transaction, vec![signature]).await?;

    // The metadata object's ID is derived from the package's ID.
    let TransactionEffects::V1(effects) = effects else {
        bail!("unknown effects version");
    };
    let created = effects.created();
    let package_id = created
        .iter()
        .find(|created| created.reference().version == Version::from_u64(1))
        .map(|created| created.reference().object_id)
        .context("the transaction published no package")?;
    let metadata_id =
        package_id.derive_object_id(&StructTag::new_package_metadata_key().into(), &[0]);
    let metadata = created
        .iter()
        .map(|created| *created.reference())
        .find(|reference| reference.object_id == metadata_id)
        .context("the transaction created no package metadata")?;
    Ok((package_id, metadata))
}

/// Builds a `ClaimAccount` transaction that turns `sender`, the address of
/// the key in `claim`, into a `SmartAccount`, with gas paid by `gas_owner`.
pub fn claim_transaction(
    claim: SmartAccountClaim,
    sender: Address,
    gas: ObjectReference,
    gas_owner: Address,
    gas_price: u64,
    gas_budget: u64,
) -> Transaction {
    Transaction::V1(TransactionV1 {
        kind: TransactionKind::ClaimAccount(ClaimAccountTransaction::new_smart_account(claim)),
        sender,
        gas_payment: GasPayment {
            objects: vec![gas],
            owner: gas_owner,
            price: gas_price,
            budget: gas_budget,
        },
        expiration: TransactionExpiration::None,
    })
}

/// Returns the smallest gas budget a `ClaimAccount` transaction is accepted
/// with, for a raw public key of `key_length` bytes at `gas_price`.
pub async fn claim_min_gas_budget(
    client: &GrpcClient,
    gas_price: u64,
    key_length: u64,
) -> Result<u64> {
    let names = [
        "claim_account_max_computation_units",
        "claim_account_storage_bytes_bound",
        "obj_data_cost_refundable",
        "storage_gas_price",
    ];
    let epoch = client
        .epoch()
        .read_mask(names.map(EpochField::attribute))
        .await?
        .into_inner();
    let attributes = epoch
        .protocol_config
        .and_then(|config| config.attributes)
        .context("the response holds no protocol attributes")?
        .attributes;
    let value = |name: &str| -> Result<u64> {
        attributes
            .get(name)
            .with_context(|| format!("the network does not set {name}"))?
            .parse()
            .with_context(|| format!("{name} is not a number"))
    };
    Ok(value("claim_account_max_computation_units")? * gas_price
        + (value("claim_account_storage_bytes_bound")? + key_length)
            * value("obj_data_cost_refundable")?
            * value("storage_gas_price")?)
}

/// Fails unless `result` is an error whose message contains `expected`.
pub fn expect_rejection<T>(result: Result<T>, expected: &str) -> Result<()> {
    match result {
        Ok(_) => bail!("the transaction was accepted, expected: {expected}"),
        Err(error) => {
            let message = format!("{error:#}");
            ensure!(message.contains(expected), "unexpected error: {message}");
            println!("Rejected as expected: {message}");
            Ok(())
        }
    }
}

/// Returns the digest of the transaction that `effects` belong to.
pub fn transaction_digest(effects: &TransactionEffects) -> Result<TransactionDigest> {
    let TransactionEffects::V1(effects) = effects else {
        bail!("unknown effects version");
    };
    Ok(effects.transaction_digest)
}

/// Returns the reference of the shared object that `effects` created, the
/// account. Its version is the account's initial shared version.
pub fn created_account(effects: &TransactionEffects) -> Result<ObjectReference> {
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

/// Returns the reference that the gas coin has after `effects`.
pub fn gas_coin(effects: &TransactionEffects) -> Result<ObjectReference> {
    let TransactionEffects::V1(effects) = effects else {
        bail!("unknown effects version");
    };
    Ok(*effects
        .gas_object()
        .context("the effects name no gas coin")?
        .reference())
}

/// Builds the transaction in which `sender` creates a `SmartAccount` with
/// `key` attached, paid with `gas`, and returns it with the key proof filled
/// in.
pub fn create_account_transaction(
    sender: Address,
    gas: ObjectReference,
    gas_price: u64,
    key: &SimpleKeypair,
    chain_identifier: &[u8; 32],
    valid_until_epoch: u64,
) -> Result<Transaction> {
    // The key as `public_key::from_prefixed_bytes` takes it: the scheme flag,
    // then the raw key bytes.
    let public_key = key.public_key();
    let prefixed_public_key = [&[public_key.scheme().to_u8()], public_key.as_ref()].concat();
    let build = |key_proof: Vec<u8>| -> Result<Transaction> {
        let mut builder = TransactionBuilder::new(sender);
        builder
            .gas([gas])
            .gas_budget(GAS_BUDGET)
            .gas_price(gas_price);
        let public_key = builder
            .move_call(Address::FRAMEWORK, "public_key", "from_prefixed_bytes")
            .arguments(vec![prefixed_public_key.clone()])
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

    // The nonce comes from the gas payment alone, so the transaction without
    // the proof has the nonce that the proof names.
    let nonce = build(Vec::new())?
        .nonce()
        .context("a transaction with a gas coin has a nonce")?;
    let key_proof = key_proof(
        key,
        chain_identifier,
        sender,
        true,
        &nonce,
        valid_until_epoch,
    )?;
    build(key_proof)
}
