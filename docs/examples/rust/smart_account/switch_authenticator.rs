// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Switches a `SmartAccount` from the built-in authenticator to a custom one
//! and back. The custom authenticator is `ed25519_authenticator::authenticate`
//! of the Move package in
//! `examples/move/abstract_iota_accounts/smart_account_custom_authenticator`.
//!
//! Run it against a local network started with
//! `iota-localnet start --force-regenesis --with-faucet`.

use anyhow::{Context, Result};
use docs_examples::smart_account::{
    account_transaction_builder, builtin_authenticator, chain_identifier_and_epoch, create_account,
    execute, fund, key_proof, mutable_account_input, publish_package, transaction_digest,
};
use iota_sdk_crypto::{Signer, ed25519::Ed25519PrivateKey, simple::SimpleKeypair};
use iota_sdk_grpc_client::GrpcClient;
use iota_sdk_transaction_builder::MoveAuthenticatorBuilder;
use iota_sdk_types::{
    Address, Ed25519Signature, Input, ObjectReference, StructTag, Transaction, UserSignature,
};

const PACKAGE_PATH: &str =
    "../../../examples/move/abstract_iota_accounts/smart_account_custom_authenticator";

#[tokio::main]
async fn main() -> Result<()> {
    let client = GrpcClient::new_localnet()?;
    let gas_price = client.reference_gas_price().await?.into_inner();

    let builtin_key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let custom_key = Ed25519PrivateKey::random();
    let account = create_account(&client, &builtin_key).await?;
    let (package_id, package_metadata) = publish_package(&client, PACKAGE_PATH).await?;

    // Switch to the custom authenticator. The transaction is still
    // authenticated by the built-in one, with the account's current key.
    let gas = fund(&client, Address::from(account.object_id)).await?;
    let mut builder = account_transaction_builder(account, gas, gas_price);
    let account_input = builder.input(mutable_account_input(account));
    // The custom authenticator reads its key from a field of its own.
    builder
        .move_call(package_id, "ed25519_authenticator", "add_public_key")
        .arguments((account_input, custom_public_key(&custom_key)));
    let metadata_input = builder.input(Input::ImmutableOrOwned(package_metadata));
    let authenticator = builder
        .move_call(
            Address::FRAMEWORK,
            "authenticator_function",
            "create_auth_function_ref_v1",
        )
        .type_tags([StructTag::new_smart_account().into()])
        .arguments((
            metadata_input,
            "ed25519_authenticator".to_owned(),
            "authenticate".to_owned(),
        ))
        .result();
    // Detaches the public key and returns it; the built-in authenticator is
    // gone with it.
    builder
        .move_call(
            Address::FRAMEWORK,
            "smart_account_builtin_authenticator",
            "rotate_to_custom_authenticator_v1",
        )
        .arguments((account_input, authenticator));
    let transaction = builder.finish()?;
    let signature =
        builtin_authenticator(&client, account.object_id, &builtin_key, &transaction).await?;
    let effects = execute(&client, transaction, vec![signature]).await?;
    println!(
        "Switched to the custom authenticator in transaction {}",
        transaction_digest(&effects)?
    );

    // Switch back to the built-in authenticator, with a key for it. This
    // transaction is authenticated by the custom authenticator.
    let gas = fund(&client, Address::from(account.object_id)).await?;
    let (chain_identifier, epoch) = chain_identifier_and_epoch(&client).await?;
    let valid_until_epoch = epoch + 1;
    let switch_back = |key_proof: Vec<u8>| -> Result<Transaction> {
        let mut builder = account_transaction_builder(account, gas, gas_price);
        let account_input = builder.input(mutable_account_input(account));
        let public_key = builtin_key.public_key();
        let prefixed_public_key = [&[public_key.scheme().to_u8()], public_key.as_ref()].concat();
        let public_key = builder
            .move_call(Address::FRAMEWORK, "public_key", "from_prefixed_bytes")
            .arguments(vec![prefixed_public_key])
            .result();
        builder
            .move_call(
                Address::FRAMEWORK,
                "smart_account_builtin_authenticator",
                "rotate_to_builtin_authenticator_v1",
            )
            .arguments((account_input, public_key, key_proof, valid_until_epoch));
        // The custom authenticator's key field is no longer needed.
        builder
            .move_call(package_id, "ed25519_authenticator", "remove_public_key")
            .arguments(vec![account_input]);
        Ok(builder.finish()?)
    };
    let nonce = switch_back(Vec::new())?
        .nonce()
        .context("a transaction with a gas coin has a nonce")?;
    let proof = key_proof(
        &builtin_key,
        &chain_identifier,
        Address::from(account.object_id),
        false,
        &nonce,
        valid_until_epoch,
    )?;
    let transaction = switch_back(proof)?;
    let signature = custom_authenticator(&client, account, &custom_key, &transaction).await?;
    let effects = execute(&client, transaction, vec![signature]).await?;
    println!(
        "Switched back to the built-in authenticator in transaction {}",
        transaction_digest(&effects)?
    );

    // The account's key signs for it again.
    let gas = fund(&client, Address::from(account.object_id)).await?;
    let mut builder = account_transaction_builder(account, gas, gas_price);
    let recipient = Ed25519PrivateKey::random().public_key().derive_address();
    builder.send_iota(recipient, 1_000_000_000u64);
    let transaction = builder.finish()?;
    let signature =
        builtin_authenticator(&client, account.object_id, &builtin_key, &transaction).await?;
    let effects = execute(&client, transaction, vec![signature]).await?;
    println!(
        "The account sent transaction {}",
        transaction_digest(&effects)?
    );
    Ok(())
}

/// The `MoveAuthenticator` of the custom authenticator: `key`'s Ed25519
/// signature over the transaction digest.
async fn custom_authenticator(
    client: &GrpcClient,
    account: ObjectReference,
    key: &Ed25519PrivateKey,
    transaction: &Transaction,
) -> Result<UserSignature> {
    let digest = transaction.digest();
    let signature: Ed25519Signature = key.sign(AsRef::<[u8]>::as_ref(&digest));
    let signature: &[u8] = signature.as_ref();
    let authenticator = MoveAuthenticatorBuilder::new(account.object_id)
        .call_args(vec![signature.to_vec()])
        .finish(client)
        .await?;
    Ok(UserSignature::MoveAuthenticator(authenticator))
}

/// The raw 32-byte public key of `key`, as the custom authenticator stores it.
fn custom_public_key(key: &Ed25519PrivateKey) -> Vec<u8> {
    let public_key = key.public_key();
    let bytes: &[u8] = public_key.as_ref();
    bytes.to_vec()
}
