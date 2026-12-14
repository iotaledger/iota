// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Claims the address of a key with a `ClaimAccount` transaction, so that the
//! address becomes a `SmartAccount` that the same key controls. Covers a claim
//! paid by the address itself, a sponsored claim, a MultiSig claim, and the
//! rejections that follow a claim.
//!
//! Run it against a local network started with
//! `iota-localnet start --force-regenesis --with-faucet`.

use anyhow::Result;
use docs_examples::smart_account::{
    GAS_BUDGET, claim_min_gas_budget, claim_transaction, execute, expect_rejection, fund,
    move_authenticator, transaction_digest,
};
use iota_sdk_crypto::{
    IotaSigner, ed25519::Ed25519PrivateKey, secp256k1::Secp256k1PrivateKey,
    secp256r1::Secp256r1PrivateKey, simple::SimpleKeypair,
};
use iota_sdk_grpc_client::GrpcClient;
use iota_sdk_transaction_builder::TransactionBuilder;
use iota_sdk_types::{
    Address, MultisigAggregatedSignature, MultisigCommittee, MultisigMember, ObjectId,
    SmartAccountClaim, Transaction, UserSignature,
};

#[tokio::main]
async fn main() -> Result<()> {
    let client = GrpcClient::new_localnet()?;
    let gas_price = client.reference_gas_price().await?.into_inner();

    claim_own_address(&client, gas_price).await?;
    claim_with_a_sponsor(&client, gas_price).await?;
    claim_multisig_address(&client, gas_price).await?;
    Ok(())
}

/// Claims the address of an Ed25519 key, paid by the address itself, then
/// shows what changes for that address.
async fn claim_own_address(client: &GrpcClient, gas_price: u64) -> Result<()> {
    // An address that already holds coins, as any address in use does.
    let key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let public_key = key.public_key();
    let address = public_key.derive_address();
    let gas = fund(client, address).await?;

    // The claim names the key; the node checks that the key derives the
    // sender. The budget must reach the claim's minimum budget, which grows
    // with the length of the raw key bytes the claim carries.
    let claim = SmartAccountClaim::new(&public_key);
    let key_length = claim.public_key_raw_bytes.len() as u64;
    let budget = claim_min_gas_budget(client, gas_price, key_length).await?;
    let transaction = claim_transaction(claim.clone(), address, gas, address, gas_price, budget);

    // The key signs the claim with a plain signature, as before the claim.
    let signature = key.sign_transaction(&transaction)?;
    let effects = execute(client, transaction, vec![signature]).await?;
    println!(
        "Claimed {address} in transaction {}",
        transaction_digest(&effects)?
    );

    // From now on the address sends through its `SmartAccount`, whose object
    // ID is the address: the same key's signature becomes the argument of the
    // account's `MoveAuthenticator`.
    let account = ObjectId::from(address);
    let gas = fund(client, address).await?;
    let transaction = transfer(address, gas, gas_price)?;
    let signature = key.sign_transaction(&transaction)?.to_bytes();
    let authenticator = move_authenticator(client, account, signature).await?;
    let effects = execute(client, transaction, vec![authenticator]).await?;
    println!(
        "The account sent transaction {}",
        transaction_digest(&effects)?
    );

    // A plain signature for the address is rejected.
    let gas = fund(client, address).await?;
    let transaction = transfer(address, gas, gas_price)?;
    let signature = key.sign_transaction(&transaction)?;
    expect_rejection(
        execute(client, transaction, vec![signature]).await,
        "must sign with a MoveAuthenticator",
    )?;

    // A second claim of the address is rejected.
    let gas = fund(client, address).await?;
    let transaction = claim_transaction(claim, address, gas, address, gas_price, budget);
    let signature = key.sign_transaction(&transaction)?;
    expect_rejection(
        execute(client, transaction, vec![signature]).await,
        "already explicit",
    )?;
    Ok(())
}

/// Claims the address of a Secp256r1 key that holds no coins, with the gas
/// paid by a sponsor.
async fn claim_with_a_sponsor(client: &GrpcClient, gas_price: u64) -> Result<()> {
    let key = SimpleKeypair::from(Secp256r1PrivateKey::random());
    let public_key = key.public_key();
    let address = public_key.derive_address();

    // The sponsor signs with a plain signature, so it must be an address that
    // was never claimed.
    let sponsor = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sponsor_address = sponsor.public_key().derive_address();
    let gas = fund(client, sponsor_address).await?;

    let claim = SmartAccountClaim::new(&public_key);
    let key_length = claim.public_key_raw_bytes.len() as u64;
    let budget = claim_min_gas_budget(client, gas_price, key_length).await?;
    let transaction = claim_transaction(claim, address, gas, sponsor_address, gas_price, budget);
    // The sender signs first, then the sponsor.
    let signatures = vec![
        key.sign_transaction(&transaction)?,
        sponsor.sign_transaction(&transaction)?,
    ];
    let effects = execute(client, transaction, signatures).await?;
    println!(
        "Claimed {address}, sponsored by {sponsor_address}, in transaction {}",
        transaction_digest(&effects)?
    );
    Ok(())
}

/// Claims the address of a 2-of-3 MultiSig committee and sends from the
/// account with two of its members' signatures.
async fn claim_multisig_address(client: &GrpcClient, gas_price: u64) -> Result<()> {
    let members = [
        SimpleKeypair::from(Secp256k1PrivateKey::random()),
        SimpleKeypair::from(Secp256r1PrivateKey::random()),
        SimpleKeypair::from(Secp256k1PrivateKey::random()),
    ];
    let committee = MultisigCommittee::new(
        members
            .iter()
            .map(|member| MultisigMember::new(member.public_key(), 1))
            .collect(),
        2,
    )?;
    let address = committee.derive_address();
    let gas = fund(client, address).await?;

    let claim = SmartAccountClaim::new_multisig(&committee);
    let key_length = claim.public_key_raw_bytes.len() as u64;
    let budget = claim_min_gas_budget(client, gas_price, key_length).await?;
    let transaction = claim_transaction(claim, address, gas, address, gas_price, budget);
    let signature = multisig_signature(&committee, &members[..2], &transaction)?;
    let effects = execute(client, transaction, vec![signature]).await?;
    println!(
        "Claimed the MultiSig address {address} in transaction {}",
        transaction_digest(&effects)?
    );

    // After the claim, the MultiSig signature goes into the account's
    // `MoveAuthenticator`, as a single key's signature does.
    let gas = fund(client, address).await?;
    let transaction = transfer(address, gas, gas_price)?;
    let signature = multisig_signature(&committee, &members[1..], &transaction)?.to_bytes();
    let authenticator = move_authenticator(client, ObjectId::from(address), signature).await?;
    let effects = execute(client, transaction, vec![authenticator]).await?;
    println!(
        "The MultiSig account sent transaction {}",
        transaction_digest(&effects)?
    );
    Ok(())
}

/// Signs `transaction` with `signers`, members of `committee`, and returns
/// their MultiSig signature.
fn multisig_signature(
    committee: &MultisigCommittee,
    signers: &[SimpleKeypair],
    transaction: &Transaction,
) -> Result<UserSignature> {
    let signatures = signers
        .iter()
        .map(|signer| signer.sign_transaction(transaction))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(UserSignature::Multisig(MultisigAggregatedSignature::new(
        signatures,
        committee.clone(),
    )?))
}

/// A transaction from `sender` that sends 1 IOTA to a new address.
fn transfer(
    sender: Address,
    gas: iota_sdk_types::ObjectReference,
    gas_price: u64,
) -> Result<Transaction> {
    let recipient = Ed25519PrivateKey::random().public_key().derive_address();
    let mut builder = TransactionBuilder::new(sender);
    builder
        .gas([gas])
        .gas_budget(GAS_BUDGET)
        .gas_price(gas_price)
        .send_iota(recipient, 1_000_000_000u64);
    Ok(builder.finish()?)
}
