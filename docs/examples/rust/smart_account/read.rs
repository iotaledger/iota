// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Reads a `SmartAccount`: whether an address has one, the authenticator it
//! uses, its public key, and the events of the transaction that created it.
//!
//! Run it against a local network started with
//! `iota-localnet start --force-regenesis --with-faucet`.

use anyhow::{Context, Result, bail};
use docs_examples::smart_account::{
    chain_identifier_and_epoch, create_account_transaction, created_account, fund,
};
use iota_sdk_crypto::{IotaSigner, ed25519::Ed25519PrivateKey, simple::SimpleKeypair};
use iota_sdk_grpc_client::{GrpcClient, read_mask_fields::ObjectField};
use iota_sdk_move_types::iota_framework::{
    account::{AuthenticatorFunctionRefV1Key, MutableAccountCreated},
    authenticator_function::AuthenticatorFunctionRefV1,
    builtin_authenticator_functions::{
        PublicKeyAttached, PublicKeyFieldName, is_builtin_authenticator_function_ref,
    },
    dynamic_field::Field,
    public_key::PublicKey,
    smart_account::SmartAccount,
};
use iota_sdk_types::{Address, ObjectId, SignedTransaction, StructTag};
use serde::{Serialize, de::DeserializeOwned};

#[tokio::main]
async fn main() -> Result<()> {
    let client = GrpcClient::new_localnet()?;
    let key = SimpleKeypair::from(Ed25519PrivateKey::random());
    let account = create_account_and_print_events(&client, &key).await?;

    // An address has a `SmartAccount` if an object of that type has the
    // address as its ID. A plain address has no object at its ID.
    let plain_address = Ed25519PrivateKey::random().public_key().derive_address();
    println!(
        "{plain_address} has a SmartAccount: {}",
        has_smart_account(&client, plain_address).await?
    );
    println!(
        "{account} has a SmartAccount: {}",
        has_smart_account(&client, Address::from(account)).await?
    );

    // The authenticator the account uses.
    let authenticator: AuthenticatorFunctionRefV1<SmartAccount> =
        account_field(&client, account, &AuthenticatorFunctionRefV1Key::default())
            .await?
            .context("every account has an authenticator")?;
    println!(
        "Authenticator: {}::{}::{} (built-in: {})",
        authenticator.package,
        String::try_from(authenticator.module_name.clone())?,
        String::try_from(authenticator.function_name.clone())?,
        is_builtin_authenticator_function_ref(&authenticator)
    );

    // The public key, attached only while the built-in authenticator is set.
    let public_key: Option<PublicKey> =
        account_field(&client, account, &PublicKeyFieldName::default()).await?;
    match public_key {
        Some(public_key) => println!(
            "Public key: scheme flag {}, {} raw bytes",
            public_key.scheme.flag,
            public_key.raw_bytes.len()
        ),
        None => println!("No public key attached"),
    }
    Ok(())
}

/// Returns `true` if the object whose ID is `address` is a `SmartAccount`.
async fn has_smart_account(client: &GrpcClient, address: Address) -> Result<bool> {
    let objects = client
        .objects([ObjectId::from(address)])
        .read_mask(ObjectField::BCS)
        .await?;
    match objects.body().first() {
        Some(Ok(object)) => Ok(object
            .object()?
            .as_opt_struct()
            .is_some_and(|object| object.is_struct_tag(&StructTag::new_smart_account()))),
        Some(Err(error)) if error.is_not_found() => Ok(false),
        Some(Err(error)) => bail!("could not read {address}: {error}"),
        None => bail!("no answer for {address}"),
    }
}

/// Reads the dynamic field `name` of `account`, or `None` if it has none.
async fn account_field<
    Name: Serialize + DeserializeOwned + MoveStructTag,
    Value: DeserializeOwned,
>(
    client: &GrpcClient,
    account: ObjectId,
    name: &Name,
) -> Result<Option<Value>> {
    let field_id =
        account.derive_dynamic_child_id(&Name::struct_tag().into(), &bcs::to_bytes(name)?);
    let objects = client
        .objects([field_id])
        .read_mask(ObjectField::BCS)
        .await?;
    match objects.body().first() {
        Some(Ok(object)) => {
            let object = object.object()?;
            let contents = object
                .as_opt_struct()
                .context("a field is a Move object")?
                .contents();
            let field: Field<Name, Value> = bcs::from_bytes(contents)?;
            Ok(Some(field.value))
        }
        Some(Err(error)) if error.is_not_found() => Ok(None),
        Some(Err(error)) => bail!("could not read field {field_id}: {error}"),
        None => bail!("no answer for field {field_id}"),
    }
}

/// The Move type of a dynamic field name.
trait MoveStructTag {
    fn struct_tag() -> StructTag;
}

impl MoveStructTag for AuthenticatorFunctionRefV1Key {
    fn struct_tag() -> StructTag {
        StructTag::new_authenticator_function_ref_v1_key()
    }
}

impl MoveStructTag for PublicKeyFieldName {
    fn struct_tag() -> StructTag {
        StructTag::new_public_key_field_name()
    }
}

/// Creates a `SmartAccount` for `key`, prints the events of the transaction
/// and returns the account's ID.
async fn create_account_and_print_events(
    client: &GrpcClient,
    key: &SimpleKeypair,
) -> Result<ObjectId> {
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
    let signatures = vec![creator.sign_transaction(&transaction)?];
    let executed = client
        .execute_transaction(SignedTransaction {
            transaction,
            signatures,
        })
        .checkpoint_inclusion_timeout_ms(30_000)
        .await?
        .into_inner();

    // The events a transaction emitted come with its execution result. Each
    // event names its Move type, and its contents are the BCS bytes of it.
    let smart_account_created: StructTag =
        "0x2::account::MutableAccountCreated<0x2::smart_account::SmartAccount>".parse()?;
    for event in executed.events()?.events()?.0 {
        if event.struct_tag == StructTag::new_public_key_attached() {
            let attached: PublicKeyAttached = bcs::from_bytes(&event.contents)?;
            println!(
                "PublicKeyAttached: account {}, scheme flag {}",
                attached.account_id, attached.public_key.scheme.flag
            );
        } else if event.struct_tag == smart_account_created {
            let created: MutableAccountCreated<SmartAccount> = bcs::from_bytes(&event.contents)?;
            println!("MutableAccountCreated: account {}", created.account_id);
        }
    }
    Ok(created_account(&executed.effects()?.effects()?)?.object_id)
}
