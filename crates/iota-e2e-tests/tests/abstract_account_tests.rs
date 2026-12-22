// Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Abstract Account tests
//!
//! The tests in this module are meant to test the creation of an abstracted
//! account and sending of a TX through it using a Move-based Ed25519
//! authentication.
//!
//! The tests make use of the `./tests/abstract_account/abstract_account` Move
//! package, which contains a basic implementation of an abstract account
//! inspired by the `examples/move/iotaccount` implementation. This is needed in
//! order to not depend on an external folder and to enable easier changes to
//! the Move code. The built-in authenticator tests publish
//! `./tests/abstract_account/builtin_abstract_account` on top of it, since
//! that package needs framework modules that protocol version 42 brings.
use std::{net::SocketAddr, str::FromStr};

use fastcrypto::{
    ed25519::Ed25519Signature,
    encoding::{Encoding, Hex},
    hash::HashFunction,
    traits::Authenticator,
};
use iota_config::transaction_deny_config::TransactionDenyConfigBuilder;
use iota_core::authority_client::validator::ValidatorAPI;
use iota_json_rpc_api::IndexerApiClient;
use iota_json_rpc_types::{DryRunTransactionBlockResponse, IotaTransactionBlockEffectsAPI};
use iota_keys::keystore::AccountKeystore;
use iota_macros::sim_test;
use iota_protocol_config::{PerObjectCongestionControlMode, ProtocolConfig};
use iota_sdk_crypto::{
    Signer, ed25519::Ed25519PrivateKey, secp256k1::Secp256k1PrivateKey,
    secp256r1::Secp256r1PrivateKey, simple::SimpleKeypair,
};
use iota_sdk_move_types::iota_framework::builtin_authenticator_functions::{
    BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME, BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME,
};
use iota_sdk_types::{
    Address, Argument, ExecutionError, Identifier, MoveAuthenticatorV1, MoveLocation, ObjectId,
    ObjectReference, OwnedObjectReference, Owner, PersonalMessage, ProgrammableTransaction,
    SenderSignedTransaction, SharedObjectReference, SignatureScheme, Transaction,
    TransactionEffects, TypeTag, UserSignature, WriteKind,
    crypto::{
        Intent, IntentMessage, MultisigAggregatedSignature, MultisigCommittee, MultisigMember,
        PasskeyAuthenticator, SimpleSignature,
    },
    key_proof::key_proof_message_v1,
};
use iota_test_transaction_builder::{
    publish_basics_package, publish_package, publish_package_with_unpublished_deps,
};
use iota_types::{
    IOTA_FRAMEWORK_PACKAGE_ID,
    account_abstraction::builtin_authenticator_functions::INVALID_SIGNATURE_ERROR_CODE,
    base_types::AuthorityName,
    crypto::PublicKey,
    effects::{TransactionEffectsAPI, TransactionEffectsExt},
    error::{IotaError, UserInputError},
    messages_grpc::{HandleCertificateRequestV1, HandleTransactionResponse},
    move_package,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    quorum_driver_types::QuorumDriverResponse,
    transaction::{
        CallArg, DEFAULT_VALIDATOR_GAS_PRICE, TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE,
        TransactionAPI, TransactionEnvelope,
    },
};
use move_command_line_common::error_bitset::ErrorBitset;
use p256::pkcs8::DecodePublicKey;
use passkey_authenticator::{Authenticator as PasskeyClient, UserCheck, UserValidationMethod};
use passkey_client::Client as WebAuthnClient;
use passkey_types::{
    Bytes, Passkey,
    ctap2::{Aaguid, Ctap2Error},
    rand::random_vec,
    webauthn::{
        AttestationConveyancePreference, CredentialCreationOptions, CredentialRequestOptions,
        PublicKeyCredentialCreationOptions, PublicKeyCredentialParameters,
        PublicKeyCredentialRequestOptions, PublicKeyCredentialRpEntity, PublicKeyCredentialType,
        PublicKeyCredentialUserEntity, UserVerificationRequirement,
    },
};
use rand::{SeedableRng, rngs::StdRng};
use test_cluster::{TestCluster, TestClusterBuilder, override_pcool_flow};
use url::Url;

const AA_PACKAGE_PATH: &str = "tests/abstract_account/abstract_account";
const AA_MODULE_NAME: &str = "abstract_account";
const AA_ACCOUNT_NAME: &str = "AbstractAccount";
const AA_DELAYED_MODULE_NAME: &str = "delayed_abstract_account";
const AA_DELAYED_ACCOUNT_NAME: &str = "DelayedAbstractAccount";
const AA_CREATE_MODULE_NAME: &str = "abstract_account_keyed";
const AA_CREATE_FN_NAME: &str = "create";
const AA_AUTHENTICATE_MODULE_NAME: &str = "abstract_account_keyed";
const AA_DELAYED_CREATE_MODULE_NAME: &str = "delayed_abstract_account";
const AA_DELAYED_AUTHENTICATE_MODULE_NAME: &str = "delayed_abstract_account_keyed";
const AA_AUTHENTICATE_FN_NAME_ED25519: &str = "authenticate_ed25519";
const AA_AUTHENTICATE_FN_NAME_FREE_ACCESS: &str = "authenticate_free_access";
const AA_AUTHENTICATE_FN_NAME_FREE_ACCESS_GENERIC: &str = "authenticate_free_access_generic";
const AA_AUTHENTICATE_FN_NAME_WITH_SPONSOR_AND_SENDER: &str =
    "authenticate_with_sponsor_and_sender";
const AA_AUTHENTICATE_FN_NAME_ED25519_VIA_SIGNING_DIGEST: &str =
    "authenticate_ed25519_via_signing_digest";
const AA_RECEIVE_OBJECT_FN_NAME: &str = "receive_object";
const AA_RECEIVE_OBJECT_FN_NAME_NO_SENDER_CHECK: &str = "receive_object_without_sender_check";

// The package of the `builtin_keyed_aa` Move module, published together with
// the `abstract_account` package it depends on.
const AA_BUILTIN_PACKAGE_PATH: &str = "tests/abstract_account/builtin_abstract_account";
#[cfg(msim)]
const SMART_ACCOUNT_FREE_ACCESS_PACKAGE_PATH: &str =
    "tests/abstract_account/smart_account_free_access";
#[cfg(msim)]
const SMART_ACCOUNT_FREE_ACCESS_MODULE_NAME: &str = "smart_account_free_access";
#[cfg(msim)]
const SMART_ACCOUNT_FREE_ACCESS_FN_NAME: &str = "authenticate";
#[cfg(msim)]
const LARGE_OBJECT_PACKAGE_PATH: &str = "tests/abstract_account/large_object";
/// The code of `smart_account::ESmartAccountsNotEnabled`.
#[cfg(msim)]
const SMART_ACCOUNTS_NOT_ENABLED_ERROR_CODE: u8 = 1;
/// The last epoch in which the key proofs of the `SmartAccount` tests are
/// valid.
const KEY_PROOF_VALID_UNTIL_EPOCH: u64 = 10;
const AA_BUILTIN_MODULE_NAME: &str = "builtin_keyed_aa";
const AA_BUILTIN_CREATE_FN: &str = "create";

// ------------------------------
// --- Abstract Account tests ---
// ------------------------------

/// Test the creation of an Abstract Account and the issuance of a simple
/// transaction from it using the Move-based Ed25519 signature authenticator.
#[sim_test]
async fn test_abstract_account_creation_and_issue_tx_pre_consensus_flow()
-> Result<(), anyhow::Error> {
    test_abstract_account_creation_and_issue_tx(false).await
}

#[sim_test]
async fn test_abstract_account_creation_and_issue_tx_pcool_flow() -> Result<(), anyhow::Error> {
    test_abstract_account_creation_and_issue_tx(true).await
}

async fn test_abstract_account_creation_and_issue_tx(pcool: bool) -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(pcool);
    telemetry_subscribers::init_for_testing();

    // Build a test environment and create an abstract account
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();

    // Retrieve the sender
    let aa_sender = aa_ref.object_id.into();

    // Request faucet coins for the AbstractAccount
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;

    // Create a simple transaction from the IOTA account
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(
            pt, aa_gas, aa_sender, None, // No sponsor
        )
        .await?;
    let tx_digest = tx_data.digest().into_bytes();

    // Create the MoveAuthenticator for the Ed25519 signature authenticator
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];

    // Create the TX envelope and execute it
    let aa_simple_tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    test_env
        .execute_and_check_tx_correctness(aa_simple_tx)
        .await
}

/// Test that the AuthContext byte fields are correctly populated during
/// authentication and that an ed25519 signature can be verified against
/// `signing_digest`.
///
/// The Move authenticator (`authenticate_ed25519_via_signing_digest`) asserts:
/// 1. `signing_digest` == `blake2b256(intent_tx_data_bytes)` and is 32 bytes
/// 2. ed25519 signature over `signing_digest` is valid
#[sim_test]
async fn test_auth_context_tx_bytes_and_signature() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    // Build a test environment and create an abstract account with the new
    // authenticator
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519_VIA_SIGNING_DIGEST)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender = aa_ref.object_id.into();

    // Fund the AbstractAccount with gas
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;

    // Create a transaction from the AA
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // sign_secure signs blake2b256(intent || bcs(Transaction)), which is
    // exactly what auth_ctx.signing_digest() returns on the Move side.
    let signatures =
        vec![test_env.create_move_authenticator_for_ed25519_via_signing_digest(&tx_data)?];

    // Execute — the Move authenticator asserts all structural invariants
    // and verifies the ed25519 signature against signing_digest.
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    test_env.execute_and_check_tx_correctness(tx).await
}

/// An Abstract Account whose authenticate function is generic sends a
/// transaction whose authenticator type argument names a type from a package
/// published just before. The transaction succeeds, and its effects record the
/// publish as a dependency: the package is an input of the authenticator, so no
/// node runs the transaction before it has executed the publish.
#[sim_test]
async fn test_authenticator_type_arg_package_is_an_authenticator_input_pre_consensus_flow()
-> Result<(), anyhow::Error> {
    test_authenticator_type_arg_package_is_an_authenticator_input(false).await
}

#[sim_test]
async fn test_authenticator_type_arg_package_is_an_authenticator_input_pcool_flow()
-> Result<(), anyhow::Error> {
    test_authenticator_type_arg_package_is_an_authenticator_input(true).await
}

async fn test_authenticator_type_arg_package_is_an_authenticator_input(
    pcool: bool,
) -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(pcool);
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS_GENERIC)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;

    let package_id = publish_basics_package(test_env.test_cluster.wallet())
        .await
        .object_id;
    let publish_digest = test_env
        .test_cluster
        .get_object_from_fullnode_store(&package_id)
        .await
        .unwrap()
        .previous_transaction;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    let authenticator = MoveAuthenticatorV1::new(
        vec![],
        vec![TypeTag::from_str(&format!(
            "{package_id}::object_basics::Object"
        ))?],
        SharedObjectReference::new(aa_ref.object_id, aa_ref.version, false),
    );
    let tx = TransactionEnvelope::from_user_sig_data(
        tx_data,
        vec![UserSignature::MoveAuthenticator(authenticator.into())],
    );

    // `execute_transaction` panics unless execution succeeded on the fullnode.
    let effects = test_env.test_cluster.execute_transaction(tx).await;
    assert!(
        effects.dependencies().contains(&publish_digest),
        "the effects must record the publish of {package_id} as a dependency"
    );

    Ok(())
}

/// Test the issuance of a sponsored transaction from an Abstract Account
/// using the free access authenticator. The sponsor is a regular IOTA account
/// that provides gas for the transaction.
#[sim_test]
async fn test_abstract_account_issues_sponsored_tx() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    // Build a test environment and create an abstract account
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();

    // Retrieve the keystore and derive the address of the first account
    let keystore = test_env.test_cluster.wallet.config().keystore();
    let sponsor = keystore.addresses().first().cloned().unwrap();

    // Request faucet coins for the Sponsor
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), sponsor)
        .await;

    // Create a simple transaction from the IOTA account
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let aa_sender = aa_ref.object_id.into();
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, aa_sender, Some(sponsor))
        .await?;

    // Sponsor signature
    let sponsor_signature = UserSignature::Simple(keystore.sign_secure(
        &sponsor,
        &tx_data,
        Intent::iota_transaction(),
    )?);

    // AA signature
    let aa_signature = test_env.create_move_authenticator_for_free_access()?;

    // Create the TX envelope and execute it
    let aa_sponsored_tx =
        TransactionEnvelope::from_user_sig_data(tx_data, vec![aa_signature, sponsor_signature]);
    test_env
        .execute_and_check_tx_correctness(aa_sponsored_tx)
        .await
}

/// Test predicting the id of an account using a dry run transaction.
#[sim_test]
async fn test_predict_abstract_account_id_dry_run() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    // Build a test environment and dry run the creation of an abstract account
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account_dry_run(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;

    // Create the AA account (after the dry run); it also checks that aa_ref_actual
    // is equal to aa_sender
    test_env.setup_abstract_account_after_dry_run().await?;

    Ok(())
}

/// Test the delayed creation of an Abstract Account and the issuance of a
/// simple transaction from it.
///
/// This test verifies that:
/// 1. A shared object can be created first (not yet an AA account)
/// 2. The shared object can later be converted into an actual AA account
/// 3. The AA account can then issue transactions normally
#[sim_test]
async fn test_abstract_account_delayed_creation() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    // Build a test environment and create a delayed abstract account object
    // (this creates a shared object that is NOT yet an AA account)
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_delayed_abstract_account_object(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let delayed_aa_ref = test_env.aa_ref.unwrap();

    // Now convert the delayed object into an actual AA account
    let effects = test_env.make_delayed_abstract_account().await?;
    assert!(
        effects.status().is_success(),
        "Expected make_delayed_abstract_account to succeed, got: {:?}",
        effects.status()
    );
    // The AA account address is the same as the delayed object ID
    let aa_sender: Address = delayed_aa_ref.object_id.into();

    // Fund the AA account with gas
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    // Create a simple transaction from the AA account
    let pt = test_env.craft_aa_simple_ptb(AA_DELAYED_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Create the MoveAuthenticator (free access - no signature needed)
    let aa_sig = test_env.create_move_authenticator_for_free_access()?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![aa_sig]);

    // Execute and verify the transaction succeeds
    test_env.execute_and_check_tx_correctness(tx).await
}

/// FAIL: receive in the main PT using
/// abstract_account::receive_object<T>(...).
#[sim_test]
async fn test_receive_object_in_main_tx_succeeds() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    // AA with free access (effect-free auth)
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    // Fund AA
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let gas_to_send = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(10_000_000), aa_sender)
        .await;

    // Main PTB: actually receive the Gas into the AA
    let pt = test_env.craft_aa_receive_gas_ptb(
        gas_to_send,
        AA_MODULE_NAME,
        AA_RECEIVE_OBJECT_FN_NAME,
    )?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Authenticator: free-access (no object args)
    let aa_sig = test_env.create_move_authenticator_for_free_access()?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![aa_sig]);

    // Should fail
    let tx_result = test_env
        .test_cluster
        .wallet
        .execute_transaction_may_fail(tx)
        .await
        .unwrap()
        .effects
        .unwrap();

    // Assert received a MoveAbort error
    assert!(
        tx_result.status().is_err(),
        "Expected TX2 certificate creation to fail due to conflict on receiving object"
    );
    let error_string = format!("{:#?}", tx_result.status());
    assert!(
        error_string.contains("abort"),
        "Expected MoveAbort error, got: {error_string}"
    );

    Ok(())
}

/// Test in 3 steps the failure of an Abstract Account transaction
/// post-consensus:
/// 1) Create a TX certificate signed by the validators where the authentication is successful
/// 2) Tamper with the AA shared object state by creating a second TX altering the state by changing
///    the public key that allows the authentication to pass
/// 3) Submit the original certificate which should now fail during post-consensus, even though
///    validators originally run the authenticate and it passed
///
/// With `report_move_authentication_error` enabled (the latest protocol config)
/// the failure surfaces as a distinct `MoveAuthentication` error that wraps the
/// underlying abort and carries no command index.
#[sim_test]
async fn test_abstract_account_post_consensus_failure() -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // Build a test environment and create an abstract account
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    // Retrieve the keystore and setup an account for rotating owner key
    let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
    let new_aa_owner = keystore
        .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
        .expect("ED25519 key generation should not fail")
        .0;
    assert!(new_aa_owner != test_env.owner.unwrap());
    let new_aa_owner_pk = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .get_key(&new_aa_owner)?
        .public();
    let aa_sender = aa_ref.object_id.into();

    // Step 1: create an AA TX and ask the validators to sign it
    // Create a simple transaction from the IOTA account
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(
            pt, aa_gas, aa_sender, None, // No sponsor
        )
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    // Create the MoveAuthenticator for the Ed25519 signature authenticator
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    // Create the TX envelope and send it for validators signing
    let aa_simple_tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    let cert = test_env
        .test_cluster
        .create_certificate(aa_simple_tx, Some(client_ip))
        .await
        .unwrap();

    // Step 2: tamper with the certificate to make it invalid post-consensus; this
    // means creating a second transaction altering the AA shared object state
    let aa_gas2 = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let pt2 = test_env.craft_aa_rotate_owner_key_ptb(&new_aa_owner_pk)?;
    let tx_data2 = test_env
        .craft_tx_from_pt(
            pt2, aa_gas2, aa_sender, None, // No sponsor
        )
        .await?;
    let tx_digest2 = tx_data2.digest().into_bytes();
    // Create the MoveAuthenticator for the Ed25519 signature authenticator
    let signatures2 = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest2)?];
    // Create the TX envelope and send it for validators signing
    let aa_rotate_tx = TransactionEnvelope::from_user_sig_data(tx_data2, signatures2);
    // Should succeed
    test_env
        .execute_and_check_tx_correctness(aa_rotate_tx)
        .await?;
    // Update the test environment with the new owner (this is just for
    // completeness, not needed for this test)
    test_env.owner = Some(new_aa_owner);

    // Step 3: submit the original certificate which should now fail
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(cert).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    let summary = effects_cert.summary_for_debug();

    assert!(
        summary.status.is_failure(),
        "Expected the TX execution to fail"
    );
    assert!(
        summary.gas_cost_summary.gas_used() == 3401600
            && summary.mutated_object_count == 2
            && summary.created_object_count == 0
            && summary.unwrapped_object_count == 0
            && summary.deleted_object_count == 0
            && summary.wrapped_object_count == 0,
        "Expected gas to be used in the failed transaction and that only the gas object was mutated and the TX input object was bumped in version",
    );

    let (error, command) = summary.status.unwrap_err();
    // The authenticator abort is reported as an authentication failure, not as
    // a command of the programmable transaction, so it carries no command index.
    assert!(
        command.is_none(),
        "Expected the authentication failure to carry no command index",
    );
    let ExecutionError::MoveAuthentication { error } = &error else {
        panic!("Expected a MoveAuthentication, got: {error:?}");
    };
    assert!(
        matches!(
            &**error,
            ExecutionError::MoveAbort{location: MoveLocation { module, function_name, .. }, code: abort_code}
            if module.as_str() == "basic_keyed_aa"
            && function_name.as_ref().is_some_and(|f|f.as_str() == "authenticate_ed25519")
            && ErrorBitset::from_u64(*abort_code).unwrap().error_code() == Some(0)
        ),
        "Expected failure to be a MoveAuthentication wrapping a Move abort in basic_keyed_aa::authenticate_ed25519",
    );

    Ok(())
}

/// Test in 3 steps the failure of an Abstract Account transaction
/// post-consensus:
/// 1) Create a TX certificate signed by the validators where the authentication is successful
/// 2) Tamper with the AA shared object state by creating a second TX altering the state by deleting
///    the AA shared object
/// 3) Submit the original certificate which should now fail during post-consensus, even though
///    validators originally run the authenticate and it passed
#[sim_test]
async fn test_abstract_account_post_consensus_deletion_failure() -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // Build a test environment and create an abstract account. Step 2 below
    // reads the response of the transaction that deletes the abstract account,
    // so the fullnode has to keep the deleted object's previous version.
    let mut test_env = TestEnvironment::new_with_unpruned_fullnode().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_sender = aa_ref.object_id.into();

    // Step 1: create an AA TX and ask the validators to sign it
    // Create a simple transaction from the IOTA account
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(
            pt, aa_gas, aa_sender, None, // No sponsor
        )
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    // Create the MoveAuthenticator for the Ed25519 signature authenticator
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    // Create the TX envelope and send it for validators signing
    let aa_simple_tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    let cert = test_env
        .test_cluster
        .create_certificate(aa_simple_tx, Some(client_ip))
        .await
        .unwrap();

    // Step 2: tamper with the AA shared object state by deleting it, so the
    // original certificate becomes invalid post-consensus
    let aa_gas2 = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let pt2 = test_env.craft_aa_delete_object_ptb()?;
    let tx_data2 = test_env
        .craft_tx_from_pt(
            pt2, aa_gas2, aa_sender, None, // No sponsor
        )
        .await?;
    let tx_digest2 = tx_data2.digest().into_bytes();
    // Create the MoveAuthenticator for the Ed25519 signature authenticator
    let signatures2 = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest2)?];
    // Create the TX envelope and send it for validators signing
    let aa_delete_tx = TransactionEnvelope::from_user_sig_data(tx_data2, signatures2);
    // Should succeed
    test_env
        .execute_and_check_tx_correctness(aa_delete_tx)
        .await?;

    // Step 3: submit the original certificate which should now fail
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(cert).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    let summary = effects_cert.summary_for_debug();

    assert!(
        summary.status.is_failure(),
        "Expected the TX execution to fail"
    );
    assert!(
        summary.gas_cost_summary.gas_used() == 1980400
            && summary.mutated_object_count == 1
            && summary.created_object_count == 0
            && summary.unwrapped_object_count == 0
            && summary.deleted_object_count == 0
            && summary.wrapped_object_count == 0,
        "Expected gas to be used in the failed transaction and that only the gas object was mutated",
    );

    let (error, command) = summary.status.unwrap_err();
    assert!(
        command.is_none(),
        "Expected the authentication failure to carry no command index",
    );
    let ExecutionError::InputObjectDeleted = &error else {
        panic!("Expected an InputObjectDeleted error, got: {error:?}");
    };

    Ok(())
}

/// A valid Abstract Account transaction executes successfully. Post-consensus
/// validation checks the authenticator's input objects, which include the
/// account, and keeps the transaction. Resolving the account and running the
/// authenticator are left to execution.
#[sim_test]
async fn test_valid_abstract_account_tx_executes() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender = aa_ref.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await
}

/// The protocol version the upgrade tests start at, with the P-COOL flow off.
#[cfg(msim)]
const PCOOL_FLOW_OFF_VERSION: u64 = PCOOL_FLOW_ON_VERSION - 1;

/// The protocol version the upgrade tests upgrade to, where the P-COOL flow is
/// on.
#[cfg(msim)]
const PCOOL_FLOW_ON_VERSION: u64 = iota_protocol_config::ProtocolVersion::MAX.as_u64();

/// The protocol version that brings the `SmartAccount` modules and the
/// built-in authenticators.
#[cfg(msim)]
const SMART_ACCOUNTS_VERSION: u64 = 42;

/// How long the upgrade tests wait for each condition on the nodes.
#[cfg(msim)]
const UPGRADE_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// The P-COOL flow reaches a network through a protocol upgrade at an epoch
/// boundary. The cluster starts with the flow off, upgrades to a version where
/// it is on, and one validator restarts in the first epoch with it on.
/// Transfers from a Move account and from a key account succeed before the
/// upgrade, after it, after the restart and in the next epoch; a validator
/// whose checkpoints differed from the certified ones would stop the test.
///
/// Simulator only: the protocol config override that turns the flag on is
/// thread-local, and only the simulator runs every node on the test's thread.
#[cfg(msim)]
#[sim_test]
async fn test_pcool_flow_turned_on_at_a_protocol_upgrade() -> Result<(), anyhow::Error> {
    let _guard = turn_on_the_pcool_flow_at_the_upgrade();
    telemetry_subscribers::init_for_testing();
    let test_env = start_before_the_pcool_flow(
        TestClusterBuilder::new()
            .with_num_validators(4)
            .with_epoch_duration_ms(60_000),
    )
    .await?;

    wait_for_the_pcool_flow(&test_env.test_cluster).await;
    transfer_from_move_account_and_key_account(&test_env).await?;

    let restarted = test_env.test_cluster.get_validator_pubkeys()[1];
    test_env.test_cluster.stop_node(&restarted);
    transfer_from_move_account_and_key_account(&test_env).await?;
    test_env.test_cluster.start_node(&restarted).await;
    transfer_from_move_account_and_key_account(&test_env).await?;

    check_the_next_epoch_with_the_pcool_flow(&test_env).await
}

/// A validator that is down when the P-COOL flow turns on starts after the
/// upgrade in the last epoch with it off, catches up that epoch, moves to the
/// first epoch with it on while that epoch's commits are being replayed, and
/// then builds the same checkpoints as the others.
///
/// Simulator only, for the reason given on the test above.
#[cfg(msim)]
#[sim_test]
async fn test_validator_down_when_the_pcool_flow_turns_on_catches_up() -> Result<(), anyhow::Error>
{
    run_with_a_validator_down_across_the_upgrade(0).await
}

/// A validator that is down for the whole first epoch with the P-COOL flow on
/// starts in the second one. It catches up the last epoch with it off, moves to
/// the first epoch with it on after that epoch has already ended, and then
/// builds the same checkpoints as the others.
///
/// Simulator only, for the reason given on the tests above.
#[cfg(msim)]
#[sim_test]
async fn test_validator_down_for_the_first_pcool_flow_epoch_catches_up() -> Result<(), anyhow::Error>
{
    run_with_a_validator_down_across_the_upgrade(1).await
}

/// A validator killed while it reconfigures into the first epoch with the
/// P-COOL flow on, before it saves the new epoch's start configuration,
/// restarts in the last epoch with it off and reconfigures again.
///
/// Simulator only, for the reason given on the tests above and because the
/// kill is a fail point.
#[cfg(msim)]
#[sim_test]
async fn test_crash_before_saving_the_first_pcool_flow_epoch_start() -> Result<(), anyhow::Error> {
    run_with_a_crash_while_reconfiguring_into_the_pcool_flow("reconfig_delay", |crash| {
        iota_macros::register_fail_point_async("reconfig_delay", move || {
            crash();
            async {}
        })
    })
    .await
}

/// A validator killed while it reconfigures into the first epoch with the
/// P-COOL flow on, after it saved the new epoch's start configuration but
/// before it opened the new epoch's store, restarts directly in the new epoch.
///
/// Simulator only, for the reason given on the tests above and because the
/// kill is a fail point.
#[cfg(msim)]
#[sim_test]
async fn test_crash_before_opening_the_first_pcool_flow_epoch_store() -> Result<(), anyhow::Error> {
    run_with_a_crash_while_reconfiguring_into_the_pcool_flow(
        "before-open-new-epoch-store",
        |crash| iota_macros::register_fail_point("before-open-new-epoch-store", move || crash()),
    )
    .await
}

/// A Move-authenticated transaction without an expiration executes while the
/// P-COOL flow is off, and still executes once it is on, whether it was signed
/// before or after the upgrade. One that expires in the epoch before the
/// upgrade is refused as expired by every validator and does not execute, so
/// its coins stay spendable.
///
/// Simulator only, for the reason given on the tests above.
#[cfg(msim)]
#[sim_test]
async fn test_move_authenticated_transaction_without_expiration_after_the_upgrade()
-> Result<(), anyhow::Error> {
    use iota_core::authority_client::validator_v2::ValidatorV2API;
    use iota_types::{base_types::ConciseableName, messages_grpc::TxStatusUpdate};

    let _guard = turn_on_the_pcool_flow_at_the_upgrade();
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);
    let test_env = start_before_the_pcool_flow(
        TestClusterBuilder::new()
            .with_num_validators(4)
            .with_epoch_duration_ms(60_000),
    )
    .await?;
    let test_cluster = &test_env.test_cluster;
    let aa_sender: Address = test_env.aa_ref.unwrap().object_id.into();
    let rgp = test_cluster.get_reference_gas_price().await;
    let fund = async || {
        let gas = test_cluster
            .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
            .await;
        let coin = test_cluster
            .fund_address_and_return_gas(rgp, Some(1_000_000), aa_sender)
            .await;
        (coin, gas)
    };
    let executed_before = fund().await;
    let held_without_expiration = fund().await;
    let held_expiring_before = fund().await;
    let built_after = fund().await;

    let without_expiration = async |(coin, gas): (ObjectReference, ObjectReference)| {
        let pt = test_env.craft_object_transfer(coin, Address::random())?;
        let mut tx_data = test_env.craft_tx_from_pt(pt, gas, aa_sender, None).await?;
        *tx_data.expiration_mut_for_testing() = iota_sdk_types::TransactionExpiration::None;
        let signatures =
            vec![test_env.create_move_authenticator_for_ed25519(&tx_data.digest().into_bytes())?];
        anyhow::Ok(TransactionEnvelope::from_user_sig_data(tx_data, signatures))
    };
    anyhow::ensure!(
        !pcool_flow_on_running_validators(test_cluster)
            .into_iter()
            .any(|on| on),
        "the transactions must be built before the upgrade"
    );
    test_env
        .execute_and_check_tx_correctness(without_expiration(executed_before).await?)
        .await?;
    let held_none = without_expiration(held_without_expiration).await?;
    let epoch_before = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.state().epoch_store_for_testing().epoch());
    let held_expired = {
        let (coin, gas) = held_expiring_before;
        let pt = test_env.craft_object_transfer(coin, Address::random())?;
        let mut tx_data = test_env.craft_tx_from_pt(pt, gas, aa_sender, None).await?;
        *tx_data.expiration_mut_for_testing() =
            iota_sdk_types::TransactionExpiration::Epoch(epoch_before);
        let signatures =
            vec![test_env.create_move_authenticator_for_ed25519(&tx_data.digest().into_bytes())?];
        TransactionEnvelope::from_user_sig_data(tx_data, signatures)
    };

    let upgrade_epoch = wait_for_the_pcool_flow(test_cluster).await;
    anyhow::ensure!(
        upgrade_epoch > epoch_before,
        "the held transactions must be signed before the upgrade"
    );
    test_env.execute_and_check_tx_correctness(held_none).await?;
    test_env
        .execute_and_check_tx_correctness(without_expiration(built_after).await?)
        .await?;

    let aggregator = test_cluster.authority_aggregator();
    for (name, client) in aggregator.authority_clients.iter() {
        let answer = client
            .authority_client()
            .submit_tx(vec![held_expired.clone()], Some(client_ip))
            .await?;
        anyhow::ensure!(
            matches!(
                answer.as_slice(),
                [(
                    _,
                    TxStatusUpdate::Rejected {
                        error: IotaError::TransactionExpired
                    }
                )]
            ),
            "validator {} must refuse a transaction that expired before the upgrade, got \
             {answer:?}",
            name.concise()
        );
    }
    for handle in test_cluster.all_node_handles() {
        anyhow::ensure!(
            handle.with(|node| {
                node.state()
                    .get_transaction_cache_reader()
                    .get_executed_effects(held_expired.digest())
                    .is_none()
            }),
            "a refused transaction must not execute"
        );
    }
    let (coin, gas) = held_expiring_before;
    let pt = test_env.craft_object_transfer(coin, Address::random())?;
    let tx_data = test_env.craft_tx_from_pt(pt, gas, aa_sender, None).await?;
    let signatures =
        vec![test_env.create_move_authenticator_for_ed25519(&tx_data.digest().into_bytes())?];
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await?;
    transfer_from_move_account_and_key_account(&test_env).await?;
    check_the_next_epoch_with_the_pcool_flow(&test_env).await
}

/// A fullnode stopped before the P-COOL flow turns on and started after the
/// upgrade catches up the last epoch with it off, executes the first epoch with
/// it on, including a transfer made while it was down, and takes transactions
/// again. A second fullnode serves the test while the first is down.
///
/// Simulator only, for the reason given on the tests above.
#[cfg(msim)]
#[sim_test]
async fn test_fullnode_restarted_across_the_pcool_flow_upgrade() -> Result<(), anyhow::Error> {
    use test_cluster::FullNodeHandle;

    let _guard = turn_on_the_pcool_flow_at_the_upgrade();
    telemetry_subscribers::init_for_testing();
    let mut test_env = start_before_the_pcool_flow(
        TestClusterBuilder::new()
            .with_num_validators(4)
            .with_epoch_duration_ms(60_000),
    )
    .await?;
    let restarted = test_env
        .test_cluster
        .swarm
        .fullnodes()
        .next()
        .unwrap()
        .name();
    let other_fullnode = test_env.test_cluster.spawn_new_fullnode().await;

    // Coins for the transfer made while the restarted fullnode is down: the
    // faucet is reached through the wallet, which only knows that fullnode.
    let aa_sender: Address = test_env.aa_ref.unwrap().object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(1_000_000), aa_sender)
        .await;
    tokio::time::timeout(UPGRADE_TEST_TIMEOUT, async {
        while other_fullnode.iota_node.with(|node| {
            [gas.object_id, coin.object_id]
                .iter()
                .any(|id| node.state().get_object(id).is_none())
        }) {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the other fullnode must sync the funded coins"))?;

    // The cluster's handle pins the fullnode's store, which a restart could
    // then not open, so the test uses the other fullnode until the restart.
    drop(std::mem::replace(
        &mut test_env.test_cluster.fullnode_handle,
        other_fullnode,
    ));
    test_env.test_cluster.stop_node(&restarted);
    anyhow::ensure!(
        !pcool_flow_on_running_validators(&test_env.test_cluster)
            .into_iter()
            .any(|on| on),
        "the fullnode must stop before the upgrade"
    );

    let upgrade_epoch = wait_for_the_pcool_flow(&test_env.test_cluster).await;
    let pt = test_env.craft_object_transfer(coin, Address::random())?;
    let tx_data = test_env.craft_tx_from_pt(pt, gas, aa_sender, None).await?;
    let signatures =
        vec![test_env.create_move_authenticator_for_ed25519(&tx_data.digest().into_bytes())?];
    let transfer = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    let transferred_while_down = *transfer.digest();
    test_env.execute_and_check_tx_correctness(transfer).await?;

    test_env.test_cluster.start_node(&restarted).await;
    let (restarted_handle, json_rpc_address) = {
        let node = test_env.test_cluster.swarm.node(&restarted).unwrap();
        (node.get_node_handle().unwrap(), node.json_rpc_address())
    };
    test_env.test_cluster.fullnode_handle =
        FullNodeHandle::new(restarted_handle, json_rpc_address).await;
    wait_for_running_nodes_to_reach_epoch(&test_env.test_cluster, upgrade_epoch).await;
    tokio::time::timeout(
        UPGRADE_TEST_TIMEOUT,
        test_env
            .test_cluster
            .fullnode_handle
            .iota_node
            .with_async(|node| async move {
                node.state()
                    .get_transaction_cache_reader()
                    .try_notify_read_executed_effects("", &[transferred_while_down])
                    .await
            }),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!("the restarted fullnode must execute the transfer made while it was down")
    })??;

    transfer_from_move_account_and_key_account(&test_env).await?;
    check_the_next_epoch_with_the_pcool_flow(&test_env).await
}

/// Runs a cluster of seven validators, one of them stopped before the P-COOL
/// flow turns on and started again `epochs_after_the_upgrade` epochs after the
/// first epoch with it on. With seven validators, the other six hold enough
/// stake to pass the upgrade (2f+1 plus half of f with the default buffer);
/// three of four would not.
///
/// Epochs last 30 seconds, so the test passes the epochs it waits for within
/// the test runner's time limit. The fullnode keeps every checkpoint: in the simulator, nodes prune
/// checkpoints older than two epochs, and there is no archive, so without it
/// a validator down for two epochs would find no peer to sync from.
#[cfg(msim)]
async fn run_with_a_validator_down_across_the_upgrade(
    epochs_after_the_upgrade: u64,
) -> Result<(), anyhow::Error> {
    let _guard = turn_on_the_pcool_flow_at_the_upgrade();
    telemetry_subscribers::init_for_testing();
    let test_env = start_before_the_pcool_flow(
        TestClusterBuilder::new()
            .with_num_validators(7)
            .with_epoch_duration_ms(30_000)
            .disable_fullnode_pruning(),
    )
    .await?;
    let test_cluster = &test_env.test_cluster;

    let stopped = test_cluster.get_validator_pubkeys()[1];
    test_cluster.stop_node(&stopped);
    anyhow::ensure!(
        !pcool_flow_on_running_validators(test_cluster)
            .into_iter()
            .any(|on| on),
        "the validator must stop before the upgrade"
    );
    transfer_from_move_account_and_key_account(&test_env).await?;

    let upgrade_epoch = wait_for_the_pcool_flow(test_cluster).await;
    transfer_from_move_account_and_key_account(&test_env).await?;
    let restart_epoch = upgrade_epoch + epochs_after_the_upgrade;
    if restart_epoch > upgrade_epoch {
        test_cluster
            .wait_for_epoch_with_timeout(Some(restart_epoch), UPGRADE_TEST_TIMEOUT)
            .await;
        wait_for_running_nodes_to_reach_epoch(test_cluster, restart_epoch).await;
        transfer_from_move_account_and_key_account(&test_env).await?;
    }

    test_cluster.start_node(&stopped).await;
    wait_for_validator_to_reach_epoch(test_cluster, &stopped, restart_epoch).await;
    transfer_from_move_account_and_key_account(&test_env).await?;
    assert_running_nodes_agree_on_checkpoints(test_cluster).await;
    check_the_next_epoch_with_the_pcool_flow(&test_env).await
}

/// Runs a cluster of four validators where one is killed once at `fail_point`,
/// while it reconfigures into the first epoch with the P-COOL flow on.
/// `register` registers the given kill at that fail point. The killed validator
/// restarts by itself.
#[cfg(msim)]
async fn run_with_a_crash_while_reconfiguring_into_the_pcool_flow(
    fail_point: &'static str,
    register: impl FnOnce(std::sync::Arc<dyn Fn() + Send + Sync>),
) -> Result<(), anyhow::Error> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use iota_types::iota_system_state::IotaSystemStateTrait;

    let _guard = turn_on_the_pcool_flow_at_the_upgrade();
    telemetry_subscribers::init_for_testing();
    let test_env = start_before_the_pcool_flow(
        TestClusterBuilder::new()
            .with_num_validators(4)
            .with_epoch_duration_ms(60_000),
    )
    .await?;
    let test_cluster = &test_env.test_cluster;

    let victim = test_cluster.get_validator_pubkeys()[1];
    // A weak reference, so that the killed validator's store is not pinned
    // and the restart can open it.
    let (victim_sim_id, victim_state) = test_cluster
        .swarm
        .node(&victim)
        .unwrap()
        .get_node_handle()
        .unwrap()
        .with(|node| {
            (
                iota_simulator::current_simnode_id(),
                Arc::downgrade(&node.state()),
            )
        });
    let killed = Arc::new(AtomicBool::new(false));
    {
        let killed = killed.clone();
        register(Arc::new(move || {
            if iota_simulator::current_simnode_id() != victim_sim_id
                || killed.load(Ordering::SeqCst)
            {
                return;
            }
            // The epoch-change transaction has executed, so the system state
            // already carries the next epoch's protocol version.
            let into_the_pcool_flow = victim_state.upgrade().is_some_and(|state| {
                state
                    .get_iota_system_state_object_for_testing()
                    .is_ok_and(|system_state| {
                        system_state.protocol_version() == PCOOL_FLOW_ON_VERSION
                    })
            });
            if into_the_pcool_flow {
                killed.store(true, Ordering::SeqCst);
                iota_simulator::task::kill_current_node(None);
            }
        }));
    }

    let upgrade_epoch = wait_for_the_pcool_flow(test_cluster).await;
    wait_for_validator_to_reach_epoch(test_cluster, &victim, upgrade_epoch).await;
    iota_macros::clear_fail_point(fail_point);
    anyhow::ensure!(
        killed.load(Ordering::SeqCst),
        "the validator must be killed at {fail_point} while it reconfigures"
    );
    transfer_from_move_account_and_key_account(&test_env).await?;
    assert_running_nodes_agree_on_checkpoints(test_cluster).await;
    check_the_next_epoch_with_the_pcool_flow(&test_env).await
}

/// Turns the P-COOL flow off below `PCOOL_FLOW_ON_VERSION` and on from it,
/// until the guard is dropped.
#[cfg(msim)]
fn turn_on_the_pcool_flow_at_the_upgrade() -> iota_protocol_config::OverrideGuard {
    ProtocolConfig::apply_overrides_for_testing(|version, mut config| {
        config.set_enable_pcool_flow_for_testing(version.as_u64() >= PCOOL_FLOW_ON_VERSION);
        config
    })
}

/// Starts a cluster at `PCOOL_FLOW_OFF_VERSION` whose validators upgrade to
/// `PCOOL_FLOW_ON_VERSION` at an epoch change, creates the Move account and
/// checks that transfers succeed before the upgrade. The builder's epochs must
/// be long enough for that to happen in the first one.
#[cfg(msim)]
async fn start_before_the_pcool_flow(
    builder: TestClusterBuilder,
) -> Result<TestEnvironment, anyhow::Error> {
    use iota_types::supported_protocol_versions::SupportedProtocolVersions;

    let mut test_env = TestEnvironment::with_cluster(
        builder
            .with_protocol_version(PCOOL_FLOW_OFF_VERSION.into())
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                PCOOL_FLOW_OFF_VERSION,
                PCOOL_FLOW_ON_VERSION,
            ))
            .build()
            .await,
    );
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    anyhow::ensure!(
        !pcool_flow_on_running_validators(&test_env.test_cluster)
            .into_iter()
            .any(|on| on),
        "the upgrade must come after the first transfers"
    );
    transfer_from_move_account_and_key_account(&test_env).await?;
    Ok(test_env)
}

/// Whether each running validator has the P-COOL flow on in its current epoch.
#[cfg(msim)]
fn pcool_flow_on_running_validators(test_cluster: &TestCluster) -> Vec<bool> {
    test_cluster
        .swarm
        .validator_nodes()
        .filter_map(|node| node.get_node_handle())
        .map(|handle| {
            handle.with(|node| {
                node.state()
                    .epoch_store_for_testing()
                    .protocol_config()
                    .enable_pcool_flow()
            })
        })
        .collect()
}

/// Waits until a running validator is in an epoch with the P-COOL flow on, then
/// until every running node is in that epoch or a later one, and returns that
/// epoch.
#[cfg(msim)]
async fn wait_for_the_pcool_flow(test_cluster: &TestCluster) -> u64 {
    let upgrade_epoch = tokio::time::timeout(UPGRADE_TEST_TIMEOUT, async {
        loop {
            let upgrade_epoch = test_cluster
                .swarm
                .validator_nodes()
                .filter_map(|node| node.get_node_handle())
                .find_map(|handle| {
                    handle.with(|node| {
                        let epoch_store = node.state().epoch_store_for_testing();
                        epoch_store
                            .protocol_config()
                            .enable_pcool_flow()
                            .then(|| epoch_store.epoch())
                    })
                });
            if let Some(upgrade_epoch) = upgrade_epoch {
                return upgrade_epoch;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("a validator must reach an epoch with the P-COOL flow on");
    wait_for_running_nodes_to_reach_epoch(test_cluster, upgrade_epoch).await;
    assert!(
        pcool_flow_on_running_validators(test_cluster)
            .into_iter()
            .all(|on| on),
        "every running validator must have the P-COOL flow on in epoch {upgrade_epoch}"
    );
    upgrade_epoch
}

/// Waits until every running node is in `epoch` or a later one, and every
/// running fullnode's client for the validators is too.
#[cfg(msim)]
async fn wait_for_running_nodes_to_reach_epoch(test_cluster: &TestCluster, epoch: u64) {
    let reached = |handle: &iota_node::IotaNodeHandle| {
        handle.with(|node| {
            node.state().epoch_store_for_testing().epoch() >= epoch
                && node
                    .clone_authority_aggregator()
                    .is_none_or(|aggregator| aggregator.committee.epoch() >= epoch)
        })
    };
    tokio::time::timeout(UPGRADE_TEST_TIMEOUT, async {
        while !test_cluster.all_node_handles().iter().all(&reached) {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("every running node must reach epoch {epoch}"));
}

/// Waits until the validator is running and in `epoch` or a later one.
#[cfg(msim)]
async fn wait_for_validator_to_reach_epoch(
    test_cluster: &TestCluster,
    name: &AuthorityName,
    epoch: u64,
) {
    use iota_types::base_types::ConciseableName;

    tokio::time::timeout(UPGRADE_TEST_TIMEOUT, async {
        while !test_cluster
            .swarm
            .node(name)
            .unwrap()
            .get_node_handle()
            .is_some_and(|handle| {
                handle.with(|node| node.state().epoch_store_for_testing().epoch() >= epoch)
            })
        {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("validator {} must reach epoch {epoch}", name.concise()));
}

/// Waits for the network's next epoch, checks that every running validator has
/// the P-COOL flow on in it, that transfers succeed in it, and that every
/// running node agrees on the checkpoints.
#[cfg(msim)]
async fn check_the_next_epoch_with_the_pcool_flow(
    test_env: &TestEnvironment,
) -> Result<(), anyhow::Error> {
    let test_cluster = &test_env.test_cluster;
    let next_epoch = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.state().epoch_store_for_testing().epoch())
        + 1;
    test_cluster
        .wait_for_epoch_with_timeout(Some(next_epoch), UPGRADE_TEST_TIMEOUT)
        .await;
    wait_for_running_nodes_to_reach_epoch(test_cluster, next_epoch).await;
    anyhow::ensure!(
        pcool_flow_on_running_validators(test_cluster)
            .into_iter()
            .all(|on| on),
        "every running validator must have the P-COOL flow on in epoch {next_epoch}"
    );
    transfer_from_move_account_and_key_account(test_env).await?;
    assert_running_nodes_agree_on_checkpoints(test_cluster).await;
    Ok(())
}

/// Waits until every running node has executed a checkpoint a few past the
/// one the test's fullnode has executed, so the network keeps making
/// checkpoints, and every running validator has built it. Then checks that
/// every running node holds the same certified checkpoint there, and that each
/// validator's own checkpoints match the certified ones where it still holds
/// both. A validator prunes its own checkpoints of earlier epochs, which its
/// fork check covered when it executed them.
#[cfg(msim)]
async fn assert_running_nodes_agree_on_checkpoints(test_cluster: &TestCluster) {
    use iota_types::base_types::ConciseableName;

    let highest_executed = |handle: &iota_node::IotaNodeHandle| {
        handle.with(|node| {
            node.state()
                .get_checkpoint_store()
                .get_highest_executed_checkpoint_seq_number()
                .unwrap()
                .unwrap_or_default()
        })
    };
    let last_built = |handle: &iota_node::IotaNodeHandle| {
        handle.with(|node| {
            node.state()
                .epoch_store_for_testing()
                .last_built_checkpoint_builder_summary()
                .unwrap()
                .map(|summary| summary.summary.sequence_number)
                .unwrap_or_default()
        })
    };
    let target = highest_executed(&test_cluster.fullnode_handle.iota_node) + 5;
    tokio::time::timeout(UPGRADE_TEST_TIMEOUT, async {
        while test_cluster
            .all_node_handles()
            .iter()
            .any(|handle| highest_executed(handle) < target)
            || test_cluster
                .swarm
                .validator_nodes()
                .filter_map(|node| node.get_node_handle())
                .any(|handle| last_built(&handle) < target)
        {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("every running node must execute, and every running validator build, checkpoint {target}")
    });

    let certified_at_target: Vec<_> = test_cluster
        .all_node_handles()
        .iter()
        .map(|handle| {
            handle.with(|node| {
                *node
                    .state()
                    .get_checkpoint_store()
                    .get_checkpoint_by_sequence_number(target)
                    .unwrap()
                    .expect("an executed checkpoint is certified")
                    .digest()
            })
        })
        .collect();
    assert!(
        certified_at_target
            .iter()
            .all(|digest| *digest == certified_at_target[0]),
        "every running node must hold the same checkpoint {target}: {certified_at_target:?}"
    );
    for node in test_cluster.swarm.validator_nodes() {
        let Some(handle) = node.get_node_handle() else {
            continue;
        };
        handle.with(|iota_node| {
            let store = iota_node.state().get_checkpoint_store().clone();
            for sequence_number in 1..=target {
                let local = store
                    .get_locally_computed_checkpoint(sequence_number)
                    .unwrap();
                let certified = store
                    .get_checkpoint_by_sequence_number(sequence_number)
                    .unwrap();
                if let (Some(local), Some(certified)) = (local, certified) {
                    assert_eq!(
                        local.digest(),
                        *certified.digest(),
                        "validator {}'s checkpoint {sequence_number} must match the certified one",
                        node.name().concise(),
                    );
                }
            }
        });
    }
}

/// Executes a transfer of a fresh coin from the environment's Move account,
/// then a transfer from a key account. Panics unless both succeed.
#[cfg(msim)]
async fn transfer_from_move_account_and_key_account(
    test_env: &TestEnvironment,
) -> Result<(), anyhow::Error> {
    let Some(aa_ref) = test_env.aa_ref else {
        anyhow::bail!("Abstract account not created yet");
    };
    let aa_sender: Address = aa_ref.object_id.into();
    let test_cluster = &test_env.test_cluster;
    let rgp = test_cluster.get_reference_gas_price().await;
    let aa_gas = test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let coin = test_cluster
        .fund_address_and_return_gas(rgp, Some(1_000_000), aa_sender)
        .await;
    let pt = test_env.craft_object_transfer(coin, Address::random())?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await?;

    let tx = test_cluster
        .test_transaction_builder_with_sender(test_cluster.get_address_0())
        .await
        .transfer_iota(Some(1_000_000), test_cluster.get_address_1())
        .build();
    test_cluster.sign_and_execute_transaction(&tx).await;
    Ok(())
}

/// Pauses transaction execution on one validator until the returned flag is
/// set to false. Clear the `transaction_execution_delay` fail point afterwards.
#[cfg(msim)]
fn pause_execution_on(
    test_cluster: &TestCluster,
    validator: &AuthorityName,
) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use iota_macros::register_fail_point_async;

    let paused_sim_id = test_cluster
        .swarm
        .node(validator)
        .unwrap()
        .get_node_handle()
        .unwrap()
        .with(|_| iota_simulator::current_simnode_id());
    let paused = Arc::new(AtomicBool::new(true));
    {
        let paused = paused.clone();
        register_fail_point_async("transaction_execution_delay", move || {
            let paused = paused.clone();
            async move {
                if iota_simulator::current_simnode_id() == paused_sim_id {
                    while paused.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        });
    }
    paused
}

/// Waits for the validator to build the checkpoint holding the transaction and
/// asserts that it matches the certified one.
#[cfg(msim)]
async fn assert_validator_built_the_certified_checkpoint(
    test_cluster: &TestCluster,
    validator: &AuthorityName,
    digest: &iota_sdk_types::TransactionDigest,
) {
    use std::time::Duration;

    let node = test_cluster
        .swarm
        .node(validator)
        .unwrap()
        .get_node_handle()
        .unwrap();
    let (local, certified) = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let built = node.with(|node| {
                let state = node.state();
                let seq = state
                    .epoch_store_for_testing()
                    .get_transaction_checkpoint(digest)
                    .unwrap()?;
                let store = state.get_checkpoint_store();
                Some((
                    store.get_locally_computed_checkpoint(seq).unwrap()?,
                    store.get_checkpoint_by_sequence_number(seq).unwrap()?,
                ))
            });
            if let Some(built) = built {
                break built;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the validator must build the transaction's checkpoint within 60s");
    assert_eq!(
        &local,
        certified.data(),
        "the validator's own checkpoint must match the certified one"
    );
}

/// Asserts that the attestation of the transaction `digest` by `attestor` is
/// recorded as `ValidAfterRerun`: the judge's re-run passed at the recorded version
/// and consumed some computation units, which the gas owner pays on top of
/// execution's run. Every validator judged it at execution and stored the same
/// record. The checkpoint certifies it, so the fullnode stores it too, and it
/// reaches the effects of `attestor`.
#[cfg(msim)]
fn assert_attestation_recorded_valid_after_rerun(
    test_cluster: &TestCluster,
    attestor: &AuthorityName,
    digest: &iota_sdk_types::TransactionDigest,
) {
    use iota_types::{
        attestation::{AttestationRecord, AttestationVerdict},
        base_types::ConciseableName,
    };

    // The node's record of the attestation, and the digest of its effects.
    let read = |node: &iota_node::IotaNode| {
        let state = node.state();
        let cache = state.get_transaction_cache_reader();
        let record = cache
            .multi_get_attestation_records_in_epoch(
                state.epoch_store_for_testing().epoch(),
                &[*digest],
            )
            .pop()
            .expect("one result per digest");
        let effects_digest = cache
            .try_get_executed_effects(digest)
            .unwrap()
            .expect("the node executed the transaction")
            .digest();

        (record, effects_digest)
    };
    let (attestor_index, (attestor_record, attestor_effects)) = test_cluster
        .swarm
        .node(attestor)
        .unwrap()
        .get_node_handle()
        .unwrap()
        .with(|node| {
            let index = node
                .state()
                .epoch_store_for_testing()
                .committee()
                .authority_index(attestor)
                .expect("the attestor is in the committee");

            (
                u8::try_from(index).expect("committee indices fit in a u8"),
                read(node),
            )
        });
    let valid_after_rerun = AttestationRecord {
        attestor: attestor_index,
        verdict: match attestor_record.map(|record| record.verdict) {
            Some(AttestationVerdict::ValidAfterRerun { units }) if units > 0 => {
                AttestationVerdict::ValidAfterRerun { units }
            }
            verdict => panic!("expected a ValidAfterRerun record with units, got {verdict:?}"),
        },
    };
    for handle in test_cluster.all_validator_handles() {
        let (name, record) = handle.with(|node| (node.state().name, read(node).0));
        assert_eq!(
            record,
            Some(valid_after_rerun),
            "validator {} must record the attestation as ValidAfterRerun",
            name.concise()
        );
    }

    let (record, effects_digest) = test_cluster.fullnode_handle.iota_node.with(read);
    assert_eq!(
        record,
        Some(valid_after_rerun),
        "the fullnode stores the certified record"
    );
    assert_eq!(
        effects_digest, attestor_effects,
        "the fullnode must reach the effects of the attestor"
    );
}

/// Under P-COOL, a transaction whose authenticator fails at execution produces
/// failure effects on every validator. Such a transaction reaches consensus
/// through an honest validator whose view is behind: before submitting, it runs
/// the authenticator against its own older state, where it passes.
/// Post-consensus validation keeps the transaction without running the
/// authenticator, so validators at different points cannot disagree on it, and
/// execution runs the authenticator at the version consensus assigned, where it
/// fails. The account can spend the gas coin afterwards at its next version.
///
/// Who pays depends on `attestation`, which turns validator attestation on or
/// off. Without attestation, the account pays its own gas but did not
/// authorize the transaction, so nobody is charged. With attestation, the
/// validator attests the transaction at the account version it read. The judge
/// re-runs authentication there, where it passes, so the account pays, also
/// for the re-run.
///
/// Staging: execution on one validator is paused before the owner key rotation
/// executes there, so that validator still admits a transaction signed with
/// the old key. Consensus orders it after the rotation, and every validator
/// fails it at execution.
#[cfg(msim)]
async fn run_stale_transaction_after_key_rotation(attestation: bool) -> Result<(), anyhow::Error> {
    use std::{sync::atomic::Ordering, time::Duration};

    use iota_core::authority_client::validator_v2::ValidatorV2API;
    use iota_macros::clear_fail_point;
    use iota_sdk_types::{ExecutionStatus, GasCostSummary};
    use test_cluster::override_validator_attestation;

    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    let _attestation = override_validator_attestation(attestation);
    let mut test_env = TestEnvironment::with_cluster(
        TestClusterBuilder::new()
            .with_epoch_duration_ms(600_000)
            .build()
            .await,
    );
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    // Both gas coins exist on every validator before any execution is paused.
    let stale_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let rotate_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    // The new owner key the rotation installs.
    let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
    let new_owner = keystore
        .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
        .expect("ED25519 key generation should not fail")
        .0;
    let new_owner_pk = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .get_key(&new_owner)?
        .public();

    // Pause execution on one validator until the stale transaction has been
    // admitted and executed by the others.
    let paused_validator = test_env.test_cluster.get_validator_pubkeys()[0];
    let paused = pause_execution_on(&test_env.test_cluster, &paused_validator);

    // The rotation executes on every validator but the paused one.
    let pt = test_env.craft_aa_rotate_owner_key_ptb(&new_owner_pk)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, rotate_gas, aa_sender, None)
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await?;

    // A transaction signed with the old key, submitted to the paused validator.
    // Its view still has that key, so the authenticator it runs before
    // submitting passes, and it proposes the transaction.
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, stale_gas, aa_sender, None)
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    let stale_tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    let stale_digest = *stale_tx.digest();
    let paused_client = test_env
        .test_cluster
        .authority_aggregator()
        .authority_clients[&paused_validator]
        .clone();
    let submission = tokio::spawn(async move {
        paused_client
            .authority_client()
            .submit_tx(vec![stale_tx], Some(client_ip))
            .await
    });

    // Post-consensus validation keeps it on every validator, since none runs
    // the authenticator there. The others execute it and certify its
    // checkpoint, which the fullnode then executes.
    let effects = tokio::time::timeout(
        Duration::from_secs(60),
        test_env
            .test_cluster
            .fullnode_handle
            .iota_node
            .with_async(|node| async move {
                node.state()
                    .get_transaction_cache_reader()
                    .try_notify_read_executed_effects("", &[stale_digest])
                    .await
            }),
    )
    .await
    .expect("the stale transaction must execute within 60s")?
    .remove(0);

    // Resume the paused validator and let the submission finish, so the fail
    // point is cleared even if an assertion below fails.
    paused.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(60), submission)
        .await
        .expect("the paused validator must finish the submission within 60s")??;
    clear_fail_point("transaction_execution_delay");

    // Kept by every validator and failed at execution: an authentication
    // failure, not a drop.
    let ExecutionStatus::Failure { error, command } = effects.status() else {
        panic!(
            "expected the stale transaction to fail, got {:?}",
            effects.status()
        );
    };
    assert!(
        command.is_none(),
        "the authentication failure must carry no command index"
    );
    let ExecutionError::MoveAuthentication { error } = error else {
        panic!("expected a MoveAuthentication failure, got {error:?}");
    };
    assert!(
        matches!(
            &**error,
            ExecutionError::MoveAbort { location: MoveLocation { module, function_name, .. }, code }
            if module.as_str() == "basic_keyed_aa"
            && function_name.as_ref().is_some_and(|f| f.as_str() == "authenticate_ed25519")
            && ErrorBitset::from_u64(*code).unwrap().error_code() == Some(0)
        ),
        "expected the abort of basic_keyed_aa::authenticate_ed25519 with error code 0, got {error:?}"
    );
    if attestation {
        // The judge's re-run passed, so the account pays, as for a failure it
        // authorized.
        assert!(
            effects.gas_cost_summary().gas_used() > 0,
            "the account must be charged, got {:?}",
            effects.gas_cost_summary()
        );
    } else {
        // The account pays its own gas but did not authorize the transaction,
        // so nobody is charged. Its gas coin moves to its next version with its
        // balance unchanged.
        assert_eq!(
            effects.gas_cost_summary(),
            &GasCostSummary::default(),
            "nobody may be charged for a transaction the gas owner did not authorize"
        );
    }
    let next_gas = effects
        .mutated()
        .into_iter()
        .find(|mutated| mutated.reference().object_id == stale_gas.object_id)
        .map(|mutated| *mutated.reference())
        .expect("the gas coin must move to its next version");

    // The paused validator kept the transaction too. Its effects alone would
    // not show that, since a validator that dropped the transaction still
    // executes it from the certified checkpoint.
    assert_validator_built_the_certified_checkpoint(
        &test_env.test_cluster,
        &paused_validator,
        &stale_digest,
    )
    .await;
    if attestation {
        assert_attestation_recorded_valid_after_rerun(
            &test_env.test_cluster,
            &paused_validator,
            &stale_digest,
        );
    }

    // The account can spend the gas coin at its next version with its new
    // key, here by sending all of it away.
    // Signing the stale transaction again would not do: a digest does not
    // cover signatures, so that would be the stale transaction, which has
    // already executed.
    test_env.owner = Some(new_owner);
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.pay_all_iota(Address::random());
    let tx_data = test_env
        .craft_tx_from_pt(builder.finish(), next_gas, aa_sender, None)
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await?;

    Ok(())
}

/// [`run_stale_transaction_after_key_rotation()`] with validator attestation
/// off: nobody is charged.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn test_stale_abstract_account_tx_fails_with_effects_with_the_pcool_flow()
-> Result<(), anyhow::Error> {
    run_stale_transaction_after_key_rotation(false).await
}

/// [`run_stale_transaction_after_key_rotation()`] with validator attestation
/// on: the attestation is recorded as `ValidAfterRerun` and the account pays, also
/// for the judge's re-run. The checkpoint certifies the record, so the fullnode
/// charges the re-run as well and reaches the same effects.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn attested_stale_abstract_account_tx_charges_account() -> Result<(), anyhow::Error> {
    run_stale_transaction_after_key_rotation(true).await
}

/// Under P-COOL, a transaction from an account that was deleted since the
/// validator that proposed it last saw it executes with failure effects on
/// every validator: the account is read as deleted and the transaction fails
/// with `InputObjectDeleted`. Only the gas coin is mutated.
///
/// Who pays depends on `attestation`, which turns validator attestation on or
/// off. Without attestation, the account's authenticator does not run, so
/// nothing is charged. With attestation, the validator attests the transaction
/// at the account version it read. The deletion superseded that version, so the
/// judge re-runs authentication there, where it passes, so the account pays,
/// also for the re-run.
///
/// Execution on one validator is paused so it still admits a transaction from
/// the account after the deletion. Both reach consensus in that order, with
/// the deletion above the horizon of the stale transaction's commit, which
/// keeps it.
#[cfg(msim)]
async fn run_stale_transaction_after_account_deletion(
    attestation: bool,
) -> Result<(), anyhow::Error> {
    use std::{sync::atomic::Ordering, time::Duration};

    use iota_macros::clear_fail_point;
    use iota_sdk_types::ExecutionStatus;
    use iota_types::messages_grpc::TxStatusUpdate;
    use test_cluster::override_validator_attestation;

    telemetry_subscribers::init_for_testing();

    let _attestation = override_validator_attestation(attestation);
    let mut test_env = TestEnvironment::with_cluster(
        TestClusterBuilder::new()
            .with_epoch_duration_ms(600_000)
            .build()
            .await,
    );
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    let stale_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let delete_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let paused_validator = test_env.test_cluster.get_validator_pubkeys()[0];
    let paused = pause_execution_on(&test_env.test_cluster, &paused_validator);

    let pt = test_env.craft_aa_delete_object_ptb()?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, delete_gas, aa_sender, None)
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    let delete_tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    let delete_digest = *delete_tx.digest();

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, stale_gas, aa_sender, None)
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    let stale_tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    let stale_digest = *stale_tx.digest();

    for tx in [delete_tx, stale_tx] {
        let update = test_env
            .test_cluster
            .submit_tx_to_validator(&paused_validator, tx)
            .await?;
        assert!(
            matches!(update, TxStatusUpdate::Submitted),
            "the paused validator must submit the transaction, got {update:?}"
        );
    }

    // The other validators execute both and certify their checkpoints, which
    // the fullnode then executes.
    let effects = tokio::time::timeout(
        Duration::from_secs(30),
        test_env
            .test_cluster
            .fullnode_handle
            .iota_node
            .with_async(|node| async move {
                node.state()
                    .get_transaction_cache_reader()
                    .try_notify_read_executed_effects("", &[delete_digest, stale_digest])
                    .await
            }),
    )
    .await
    .expect("both transactions must execute within 30s")?;
    let [delete_effects, effects] =
        <[_; 2]>::try_from(effects).expect("one effects per transaction");
    assert!(
        delete_effects.status().is_success(),
        "the deletion must succeed, got {:?}",
        delete_effects.status()
    );

    paused.store(false, Ordering::SeqCst);
    clear_fail_point("transaction_execution_delay");

    let ExecutionStatus::Failure { error, command } = effects.status() else {
        panic!(
            "expected the stale transaction to fail, got {:?}",
            effects.status()
        );
    };
    assert!(command.is_none(), "the failure must carry no command index");
    assert!(
        matches!(error, ExecutionError::InputObjectDeleted),
        "expected InputObjectDeleted, got {error:?}"
    );
    if attestation {
        // The judge's re-run passed, so the account pays, as for a failure it
        // authorized.
        assert!(
            effects.gas_cost_summary().gas_used() > 0,
            "the account must be charged, got {:?}",
            effects.gas_cost_summary()
        );
    } else {
        assert_eq!(
            effects.gas_cost_summary(),
            &Default::default(),
            "nothing may be charged for the failed transaction"
        );
    }
    let mutated: Vec<_> = effects
        .mutated()
        .into_iter()
        .map(|mutated| mutated.reference().object_id)
        .collect();
    assert_eq!(
        mutated,
        vec![stale_gas.object_id],
        "only the gas coin may be mutated"
    );

    assert_validator_built_the_certified_checkpoint(
        &test_env.test_cluster,
        &paused_validator,
        &stale_digest,
    )
    .await;
    if attestation {
        assert_attestation_recorded_valid_after_rerun(
            &test_env.test_cluster,
            &paused_validator,
            &stale_digest,
        );
    }

    Ok(())
}

/// [`run_stale_transaction_after_account_deletion()`] with validator
/// attestation off: nothing is charged.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn test_stale_abstract_account_tx_after_deletion_fails_with_effects_pcool_flow()
-> Result<(), anyhow::Error> {
    run_stale_transaction_after_account_deletion(false).await
}

/// [`run_stale_transaction_after_account_deletion()`] with validator
/// attestation on: the attestation is recorded as `ValidAfterRerun` and the account
/// pays, also for the judge's re-run. The checkpoint certifies the record, so the
/// fullnode charges the re-run as well and reaches the same effects.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn attested_stale_abstract_account_tx_after_deletion_charges_account()
-> Result<(), anyhow::Error> {
    run_stale_transaction_after_account_deletion(true).await
}

/// Under P-COOL, a transaction from an account whose authenticate function
/// lives in a package the deny rules name is dropped at the commit on every
/// validator, even when the validator that submits it skips its admission
/// checks, as a faulty one can. Nobody executes it, so the denied package's
/// authenticate function does not run, and the validators keep building the
/// certified checkpoints, which the fullnode keeps executing. The same
/// transaction from an account whose authenticate function lives in a second
/// copy of the package, which is not denied, executes.
///
/// The deny rules in force under P-COOL are the ones the validators agree on
/// through consensus, from their local deny configs. The package only exists
/// once the cluster runs, so every validator is restarted with a config that
/// denies it, and an epoch change follows, after which the fullnode's authority
/// clients reach the restarted validators again.
///
/// Simulator only, because the admission skip is a fail point.
#[cfg(msim)]
#[sim_test]
async fn test_denied_authenticator_package_is_dropped_at_the_commit() -> Result<(), anyhow::Error> {
    use std::time::Duration;

    use iota_core::authority_client::validator_v2::ValidatorV2API;
    use iota_macros::{clear_fail_point, register_fail_point_if};
    use iota_sdk_types::ExecutionStatus;
    use iota_types::messages_grpc::TxStatusUpdate;
    use test_cluster::override_validator_attestation;

    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // The validator skipping admission submits the transaction unattested,
    // which block verification refuses while attestation is on.
    let _attestation = override_validator_attestation(false);
    let mut test_env = TestEnvironment::with_cluster(
        TestClusterBuilder::new()
            .with_epoch_duration_ms(600_000)
            .build()
            .await,
    );
    for handle in test_env.test_cluster.all_validator_handles() {
        handle.with(|node| {
            let epoch_store = node.state().epoch_store_for_testing();
            let protocol_config = epoch_store.protocol_config();
            assert!(
                protocol_config.enable_pcool_flow()
                    && protocol_config.deny_authenticator_packages(),
                "the P-COOL flow and the authenticator package deny check must be on"
            );
        });
    }

    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let owner = test_env.owner.unwrap();
    let denied_package = test_env.aa_package_id.unwrap();
    let denied_account = test_env.aa_ref.unwrap();
    let (allowed_package, allowed_package_metadata_ref) =
        test_env.publish_account_abstraction_package().await;
    let effects = test_env
        .create_abstract_account_with(
            owner,
            AA_AUTHENTICATE_FN_NAME_ED25519,
            allowed_package,
            allowed_package_metadata_ref,
        )
        .await?;
    let allowed_account = abstract_account_from_all_changed_objects(&effects.all_changed_objects());

    // A gas coin and a coin to transfer for each account.
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let fund = |account: ObjectReference, amount: u64| {
        test_env.test_cluster.fund_address_and_return_gas(
            rgp,
            Some(amount),
            account.object_id.into(),
        )
    };
    let denied_gas = fund(denied_account, 20_000_000_000).await;
    let denied_coin = fund(denied_account, 1_000_000).await;
    let allowed_gas = fund(allowed_account, 20_000_000_000).await;
    let allowed_coin = fund(allowed_account, 1_000_000).await;

    for name in test_env.test_cluster.get_validator_pubkeys() {
        test_env
            .test_cluster
            .update_transaction_deny_config_on(
                &name,
                TransactionDenyConfigBuilder::new()
                    .add_denied_package(denied_package)
                    .build(),
            )
            .await;
    }
    test_env.test_cluster.force_new_epoch().await;
    tokio::time::timeout(Duration::from_secs(60), async {
        while !test_env
            .test_cluster
            .all_validator_handles()
            .iter()
            .all(|handle| {
                handle.with(|node| {
                    node.state()
                        .epoch_store_for_testing()
                        .get_active_transaction_deny_rules()
                        .denied_packages
                        .contains(&denied_package)
                })
            })
        {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("the deny rules must deny the package on every validator within 60s");

    // A plain transfer, so the account's package is named by the authenticator
    // alone.
    let account_tx = |account: ObjectReference, gas: ObjectReference, coin: ObjectReference| {
        let test_env = &test_env;
        async move {
            let pt = test_env.craft_object_transfer(coin, owner)?;
            let tx_data = test_env
                .craft_tx_from_pt(pt, gas, account.object_id.into(), None)
                .await?;
            let tx_digest = tx_data.digest().into_bytes();
            let signatures =
                vec![test_env.create_move_authenticator_for_ed25519_for_ref(account, &tx_digest)?];
            anyhow::Ok(TransactionEnvelope::from_user_sig_data(tx_data, signatures))
        }
    };

    // One validator skips its admission checks and submits both transactions,
    // as a faulty one can.
    let faulty = test_env.test_cluster.get_validator_pubkeys()[0];
    let faulty_sim_id = test_env
        .test_cluster
        .swarm
        .node(&faulty)
        .unwrap()
        .get_node_handle()
        .unwrap()
        .with(|_| iota_simulator::current_simnode_id());
    register_fail_point_if("admit-without-input-checks", move || {
        iota_simulator::current_simnode_id() == faulty_sim_id
    });
    let faulty_client = test_env
        .test_cluster
        .authority_aggregator()
        .authority_clients[&faulty]
        .clone();
    let submit = |tx: TransactionEnvelope| {
        let faulty_client = faulty_client.clone();
        async move {
            let digest = *tx.digest();
            let submitted = tokio::time::timeout(
                Duration::from_secs(60),
                faulty_client
                    .authority_client()
                    .submit_tx(vec![tx], Some(client_ip)),
            )
            .await
            .expect("the submission must be answered within 60s")
            .unwrap();
            assert!(
                matches!(
                    submitted.as_slice(),
                    [(submitted_digest, TxStatusUpdate::Submitted)] if *submitted_digest == digest
                ),
                "the validator skipping its admission checks must submit the transaction, got \
                 {submitted:?}"
            );
            digest
        }
    };

    let allowed_digest =
        submit(account_tx(allowed_account, allowed_gas, allowed_coin).await?).await;
    let denied_digest = submit(account_tx(denied_account, denied_gas, denied_coin).await?).await;
    clear_fail_point("admit-without-input-checks");

    let allowed_effects = tokio::time::timeout(
        Duration::from_secs(60),
        test_env
            .test_cluster
            .fullnode_handle
            .iota_node
            .with_async(|node| async move {
                node.state()
                    .get_transaction_cache_reader()
                    .try_notify_read_executed_effects("", &[allowed_digest])
                    .await
            }),
    )
    .await
    .expect("the transaction from the account of the package not denied must execute within 60s")?
    .remove(0);
    assert_eq!(
        allowed_effects.status(),
        &ExecutionStatus::Success,
        "the transaction from the account of the package not denied must succeed"
    );

    // Every validator drops the transaction from the account of the denied
    // package, with the error the deny check gives at admission.
    for handle in test_env.test_cluster.all_validator_handles() {
        let outcome = tokio::time::timeout(
            Duration::from_secs(60),
            handle.with_async(|node| async move {
                let state = node.state();
                let cache = state.get_transaction_cache_reader();
                let epoch_store = state.epoch_store_for_testing();
                let digests = [denied_digest];
                tokio::select! {
                    error = epoch_store.notify_read_dropped_digests(denied_digest) => Ok(error),
                    effects = cache.try_notify_read_executed_effects("", &digests) => {
                        Err(effects)
                    }
                }
            }),
        )
        .await
        .expect("every validator must drop or execute the transaction within 60s");
        let error = match outcome {
            Ok(error) => error,
            Err(effects) => panic!(
                "a validator executed the transaction from the account of the denied package: \
                 {:?}",
                effects.map(|effects| effects[0].status().clone())
            ),
        };
        let IotaError::UserInput {
            error: UserInputError::TransactionDenied { error },
        } = &error
        else {
            panic!("expected TransactionDenied, got: {error:?}");
        };
        assert!(
            error.contains(&denied_package.to_string()),
            "expected the denied authenticator package to be named, got: {error}"
        );
    }

    // Every validator keeps executing checkpoints well past the horizon
    // distance after the drop, and the ones it builds itself are the certified
    // ones.
    let highest_executed = |handle: &iota_node::IotaNodeHandle| {
        handle.with(|node| {
            node.state()
                .get_checkpoint_store()
                .get_highest_executed_checkpoint_seq_number()
                .unwrap()
                .unwrap_or_default()
        })
    };
    let last_built = |handle: &iota_node::IotaNodeHandle| {
        handle.with(|node| {
            node.state()
                .epoch_store_for_testing()
                .last_built_checkpoint_builder_summary()
                .unwrap()
                .map(|summary| summary.summary.sequence_number)
                .unwrap_or_default()
        })
    };
    let validators = test_env.test_cluster.all_validator_handles();
    let first_compared = validators.iter().map(highest_executed).min().unwrap();
    let target = validators.iter().map(highest_executed).max().unwrap() + 20;
    for handle in &validators {
        tokio::time::timeout(Duration::from_secs(180), async {
            while highest_executed(handle) < target || last_built(handle) < target {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("every validator must execute and build checkpoints past the drop");
        handle.with(|node| {
            let store = node.state().get_checkpoint_store().clone();
            for sequence_number in first_compared..=target {
                let local = store
                    .get_locally_computed_checkpoint(sequence_number)
                    .unwrap();
                let certified = store
                    .get_checkpoint_by_sequence_number(sequence_number)
                    .unwrap();
                if let (Some(local), Some(certified)) = (local, certified) {
                    assert_eq!(
                        local.digest(),
                        *certified.digest(),
                        "a validator's checkpoint {sequence_number} must match the certified one"
                    );
                }
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(60), async {
        while highest_executed(&test_env.test_cluster.fullnode_handle.iota_node) < target {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("the fullnode must keep executing checkpoints past the drop");

    // Nobody executed the dropped transaction, and its gas coin is untouched.
    // The authenticate function runs at admission, which the submitting
    // validator skipped, and at execution, so it ran nowhere.
    for handle in test_env.test_cluster.all_node_handles() {
        let executed = handle.with(|node| {
            node.state()
                .get_transaction_cache_reader()
                .try_get_executed_effects(&denied_digest)
                .unwrap()
        });
        assert!(
            executed.is_none(),
            "no node may execute the transaction from the account of the denied package"
        );
    }
    assert_eq!(
        test_env
            .test_cluster
            .get_latest_object_ref(&denied_gas.object_id)
            .await,
        denied_gas,
        "the dropped transaction's gas coin must keep its version"
    );

    Ok(())
}

/// Under P-COOL, a transaction that names, as an owned input, a version that a
/// receive already used never reaches execution: the validator that submitted
/// it reports it missing, and every validator drops it once resubmitted.
///
/// An object can be received from its parent only while the parent is not an
/// account, but the parent can become one afterwards and then send
/// transactions whose owned inputs are the objects sent to its address. Bob
/// receives a coin from the delayed account object, the object becomes an
/// account, and the account names the coin's received version as an owned
/// input. Admission rejects that transaction on an honest validator, so the
/// test has one validator skip its input checks and submit it to consensus, as
/// a faulty validator can. Post-consensus validation reports the account
/// missing until the horizon reaches the commit that made it one. By then the
/// receive is at or below the horizon too, so a resubmission drops on the
/// received version.
///
/// Simulator only, because the admission bypass is a fail point.
#[cfg(msim)]
#[sim_test]
async fn test_received_version_named_as_owned_input_never_executes() -> Result<(), anyhow::Error> {
    use std::time::Duration;

    use iota_core::authority_client::validator_v2::ValidatorV2API;
    use iota_macros::{clear_fail_point, register_fail_point_if};
    use iota_types::messages_grpc::{GetTxStatusRequest, TxStatusQuery, TxStatusUpdate};
    use test_cluster::override_validator_attestation;

    // Wide enough that the receive, the account creation and the first
    // submission fit within it.
    const HORIZON_DISTANCE: u64 = 50;

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_pcool_deterministic_validation_horizon_distance_for_testing(HORIZON_DISTANCE);
        config
    });
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // The validator skipping its input checks submits the transaction
    // unattested, which block verification refuses while attestation is on.
    let _attestation = override_validator_attestation(false);
    let mut test_env = TestEnvironment::with_cluster(
        TestClusterBuilder::new()
            .with_epoch_duration_ms(600_000)
            .build()
            .await,
    );
    test_env
        .setup_delayed_abstract_account_object(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    let bob = {
        let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
        keystore
            .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
            .expect("ED25519 key generation should not fail")
            .0
    };
    let bob_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), bob)
        .await;
    let received_coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let account_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    // Every input above must be older than the horizon distance, or post-
    // consensus validation reports it missing for that reason instead.
    let stale_validator = test_env.test_cluster.get_validator_pubkeys()[0];
    let stale_node = test_env
        .test_cluster
        .swarm
        .node(&stale_validator)
        .unwrap()
        .get_node_handle()
        .unwrap();
    let flushed_commit = || {
        stale_node.with(|node| {
            node.state()
                .epoch_store_for_testing()
                .tables()
                .unwrap()
                .get_last_consensus_index()
                .unwrap()
                .map(|indices| indices.sub_dag_index)
                .unwrap_or_default()
        })
    };
    let wait_for_commit = |target: u64| async move {
        tokio::time::timeout(Duration::from_secs(300), async {
            while flushed_commit() < target {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("the commits must advance within 300s");
    };
    wait_for_commit(flushed_commit() + HORIZON_DISTANCE + 5).await;

    // Bob receives the coin while the object is not an account yet.
    let pt = test_env.craft_aa_receive_gas_ptb(
        received_coin,
        AA_DELAYED_MODULE_NAME,
        AA_RECEIVE_OBJECT_FN_NAME_NO_SENDER_CHECK,
    )?;
    let tx_data = test_env.craft_tx_from_pt(pt, bob_gas, bob, None).await?;
    let receive_tx = test_env.test_cluster.wallet.sign_transaction(&tx_data);
    let effects = test_env
        .test_cluster
        .wallet
        .execute_transaction_may_fail(receive_tx)
        .await?
        .effects
        .unwrap();
    assert!(
        effects.status().is_ok(),
        "the receive must succeed while the object is not an account, got {:?}",
        effects.status()
    );

    let effects = test_env.make_delayed_abstract_account().await?;
    assert!(
        effects.status().is_success(),
        "making the object an account must succeed, got {:?}",
        effects.status()
    );
    let made_account_commit = flushed_commit();

    // The account names the received version as an owned input.
    let pt = test_env.craft_object_transfer(received_coin, Address::ZERO)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, account_gas, aa_sender, None)
        .await?;
    let signatures = vec![test_env.create_move_authenticator_for_free_access()?];
    let stale_tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    let stale_digest = *stale_tx.digest();

    let stale_sim_id = stale_node.with(|_| iota_simulator::current_simnode_id());
    let authority_clients = test_env
        .test_cluster
        .authority_aggregator()
        .authority_clients
        .clone();
    // Submits the transaction through the validator that skips its input
    // checks, and waits for the rejection on the input that decided: from
    // every validator, with the error for an input not available at the
    // commit, when it drops; from the submitting validator, with the "object
    // not found" error, when the account is missing. A missing verdict is not
    // recorded as the transaction's status, only sent to the queries waiting
    // for it, so the queries start before the submission.
    let submit_and_expect_rejection = |object_id: ObjectId, dropped: bool| {
        let stale_tx = stale_tx.clone();
        let authority_clients = authority_clients.clone();
        async move {
            let queries = authority_clients
                .iter()
                // A missing account is named only by the Move authenticator,
                // so only the validator with its own copy in the commit
                // reports it.
                .filter(|(validator, _)| dropped || **validator == stale_validator)
                .map(|(validator, client)| {
                    let (validator, client) = (*validator, client.clone());
                    tokio::spawn(async move {
                        let statuses = tokio::time::timeout(
                            Duration::from_secs(60),
                            client.authority_client().get_tx_status(
                                GetTxStatusRequest {
                                    queries: vec![TxStatusQuery {
                                        transaction_digest: stale_digest,
                                        include_details: false,
                                    }],
                                },
                                Some(client_ip),
                            ),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            panic!(
                                "validator {validator:?} must decide the stale transaction within \
                                 60s"
                            )
                        })
                        .unwrap();
                        (validator, statuses)
                    })
                })
                .collect::<Vec<_>>();

            register_fail_point_if("admit-without-input-checks", move || {
                iota_simulator::current_simnode_id() == stale_sim_id
            });
            let submitted = tokio::time::timeout(
                Duration::from_secs(60),
                authority_clients[&stale_validator]
                    .authority_client()
                    .submit_tx(vec![stale_tx], Some(client_ip)),
            )
            .await;
            clear_fail_point("admit-without-input-checks");
            let submitted = submitted
                .expect("the submission must be answered within 60s")
                .unwrap();
            assert!(
                matches!(
                    submitted.as_slice(),
                    [(digest, TxStatusUpdate::Submitted)] if *digest == stale_digest
                ),
                "the validator skipping its input checks must submit the stale transaction, \
                 got {submitted:?}"
            );

            for query in queries {
                let (validator, statuses) = query.await.unwrap();
                let [(digest, update)] = <[_; 1]>::try_from(statuses).unwrap_or_else(|statuses| {
                    panic!("validator {validator:?} must report one status, got {statuses:?}")
                });
                assert_eq!(digest, stale_digest);
                assert!(
                    match &update {
                        TxStatusUpdate::Rejected {
                            error: IotaError::UserInput { error },
                        } => match error {
                            UserInputError::ObjectNotFound { object_id: id, .. } => {
                                !dropped && *id == object_id
                            }
                            UserInputError::InputObjectNotAvailableAtCommit {
                                object_id: id,
                                ..
                            } => dropped && *id == object_id,
                            _ => false,
                        },
                        _ => false,
                    },
                    "expected validator {validator:?} to reject the stale transaction on \
                     {object_id}, got {update:?}"
                );
            }
        }
    };

    // Submitted while the account's creation is above the horizon: the
    // submitting validator reports the account missing.
    submit_and_expect_rejection(aa_ref.object_id, false).await;
    assert!(
        flushed_commit() < made_account_commit + HORIZON_DISTANCE,
        "the first submission must be decided before the horizon reaches the account's creation"
    );

    // Resubmitted once the horizon is past the account's creation, and with
    // it past the receive: the received version drops on every validator.
    wait_for_commit(made_account_commit + HORIZON_DISTANCE + 5).await;
    submit_and_expect_rejection(received_coin.object_id, true).await;

    // No validator executed it, and the coin is where the receive left it.
    for validator in test_env.test_cluster.get_validator_pubkeys() {
        let executed = test_env
            .test_cluster
            .swarm
            .node(&validator)
            .unwrap()
            .get_node_handle()
            .unwrap()
            .with(|node| {
                node.state()
                    .get_transaction_cache_reader()
                    .try_get_executed_effects(&stale_digest)
                    .unwrap()
            });
        assert!(
            executed.is_none(),
            "validator {validator:?} executed the stale transaction"
        );
    }
    let coin_now = test_env
        .test_cluster
        .get_latest_object_ref(&received_coin.object_id)
        .await;
    assert!(
        coin_now.version > received_coin.version,
        "the receive must have moved the coin past the version the stale transaction named"
    );

    // The account can use the coin at the version the receive left it at.
    let fresh_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let pt = test_env.craft_object_transfer(coin_now, Address::ZERO)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, fresh_gas, aa_sender, None)
        .await?;
    let signatures = vec![test_env.create_move_authenticator_for_free_access()?];
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await?;

    Ok(())
}

/// Test that a certified Abstract Account transaction is cancelled
/// post-consensus when the (shared) AA object it touches is congested.
///
/// Shared-object congestion control is forced on via protocol-config overrides:
/// with `TotalGasBudget` accounting the transaction's gas budget alone
/// overflows a per-object commit limit of 1, so it is deferred, and with zero
/// allowed deferral rounds the first deferral is turned into a cancellation.
/// Validators originally sign the transaction (authentication runs
/// pre-consensus and passes), but post-consensus the AA object is read as a
/// cancelled shared object and the transaction fails with
/// `ExecutionCancelledDueToSharedObjectCongestionV2`.
#[sim_test]
async fn test_abstract_account_shared_object_congestion_cancellation() -> Result<(), anyhow::Error>
{
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // Force shared-object congestion so any transaction touching a shared object
    // is cancelled on the first deferral.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_per_object_congestion_control_mode_for_testing(
            PerObjectCongestionControlMode::TotalGasBudget,
        );
        config.set_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing(1);
        config.set_max_congestion_limit_overshoot_per_commit_for_testing(0);
        config.set_max_deferral_rounds_for_congestion_control_for_testing(0);
        // Selects the V2 error (carrying `suggested_gas_price`); enabled by
        // default at the max protocol version, set explicitly for robustness.
        config.set_congestion_control_gas_price_feedback_mechanism_for_testing(true);
        config
    });

    // Build a test environment and create an abstract account
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_sender = aa_ref.object_id.into();

    // Create an AA TX that touches the (shared) AA object and ask the validators
    // to sign it. Authentication runs and passes here, pre-consensus.
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(
            pt, aa_gas, aa_sender, None, // No sponsor
        )
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    // Create the MoveAuthenticator for the Ed25519 signature authenticator
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    // Create the TX envelope and send it for validators signing
    let aa_simple_tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    let cert = test_env
        .test_cluster
        .create_certificate(aa_simple_tx, Some(client_ip))
        .await
        .unwrap();

    // Submit the certificate: consensus defers the congested transaction and,
    // with zero deferral rounds allowed, cancels it.
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(cert).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    let summary = effects_cert.summary_for_debug();

    assert!(
        summary.status.is_failure(),
        "Expected the TX execution to fail"
    );

    let (error, command) = summary.status.unwrap_err();
    assert!(
        command.is_none(),
        "Expected the congestion cancellation to carry no command index",
    );
    let ExecutionError::ExecutionCanceledDueToSharedObjectCongestionV2 {
        congested_objects, ..
    } = &error
    else {
        panic!("Expected an ExecutionCancelledDueToSharedObjectCongestionV2 error, got: {error:?}");
    };
    assert!(
        congested_objects.contains(&aa_ref.object_id),
        "Expected the AA shared object to be reported as congested, got: {congested_objects:?}",
    );

    Ok(())
}

/// Under P-COOL, the account object an authenticator reads counts toward
/// congestion, as it does in the certificate flow: a transaction from an
/// account is deferred when the account object is congested and, with no
/// deferral rounds allowed, cancelled. The transaction is kept at the commit
/// and fails at execution with
/// `ExecutionCancelledDueToSharedObjectCongestionV2`, naming the account.
#[sim_test]
async fn test_abstract_account_shared_object_congestion_cancellation_pcool_flow()
-> Result<(), anyhow::Error> {
    use iota_sdk_types::ExecutionStatus;

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_per_object_congestion_control_mode_for_testing(
            PerObjectCongestionControlMode::TotalGasBudget,
        );
        config.set_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing(1);
        config.set_max_congestion_limit_overshoot_per_commit_for_testing(0);
        config.set_max_deferral_rounds_for_congestion_control_for_testing(0);
        config.set_congestion_control_gas_price_feedback_mechanism_for_testing(true);
        // The execution workers share the limit of 1, which no gas budget
        // fits, so they would cancel every transaction of the setup too.
        config.disable_max_concurrent_execution_workers_for_testing();
        config
    });
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_sender = aa_ref.object_id.into();

    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    let (effects, _) = test_env
        .test_cluster
        .execute_transaction_return_raw_effects(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await?;

    let ExecutionStatus::Failure { error, command } = effects.status() else {
        panic!("expected the cancellation, got {:?}", effects.status());
    };
    assert!(
        command.is_none(),
        "the congestion cancellation must carry no command index"
    );
    let ExecutionError::ExecutionCanceledDueToSharedObjectCongestionV2 {
        congested_objects, ..
    } = error
    else {
        panic!("expected an ExecutionCancelledDueToSharedObjectCongestionV2 error, got {error:?}");
    };
    assert!(
        congested_objects.contains(&aa_ref.object_id),
        "expected the account object to be reported as congested, got {congested_objects:?}"
    );

    Ok(())
}

/// Same scenario as [`test_abstract_account_post_consensus_failure`], but with
/// `report_move_authentication_error` disabled: the authenticator abort
/// surfaces as a bare Move abort attributed to the authenticator's own command
/// index 0 -- indistinguishable from a failure of the programmable
/// transaction's first command.
#[sim_test]
async fn test_abstract_account_post_consensus_failure_without_report_flag()
-> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // Disable reporting the authentication failure as a distinct error.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_report_move_authentication_error_for_testing(false);
        config
    });

    // Build a test environment and create an abstract account
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    // Retrieve the keystore and setup an account for rotating owner key
    let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
    let new_aa_owner = keystore
        .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
        .expect("ED25519 key generation should not fail")
        .0;
    assert!(new_aa_owner != test_env.owner.unwrap());
    let new_aa_owner_pk = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .get_key(&new_aa_owner)?
        .public();
    let aa_sender = aa_ref.object_id.into();

    // Step 1: create an AA TX and ask the validators to sign it
    // Create a simple transaction from the IOTA account
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(
            pt, aa_gas, aa_sender, None, // No sponsor
        )
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    // Create the MoveAuthenticator for the Ed25519 signature authenticator
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    // Create the TX envelope and send it for validators signing
    let aa_simple_tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);
    let cert = test_env
        .test_cluster
        .create_certificate(aa_simple_tx, Some(client_ip))
        .await
        .unwrap();

    // Step 2: tamper with the certificate to make it invalid post-consensus; this
    // means creating a second transaction altering the AA shared object state
    let aa_gas2 = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let pt2 = test_env.craft_aa_rotate_owner_key_ptb(&new_aa_owner_pk)?;
    let tx_data2 = test_env
        .craft_tx_from_pt(
            pt2, aa_gas2, aa_sender, None, // No sponsor
        )
        .await?;
    let tx_digest2 = tx_data2.digest().into_bytes();
    // Create the MoveAuthenticator for the Ed25519 signature authenticator
    let signatures2 = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest2)?];
    // Create the TX envelope and send it for validators signing
    let aa_rotate_tx = TransactionEnvelope::from_user_sig_data(tx_data2, signatures2);
    // Should succeed
    test_env
        .execute_and_check_tx_correctness(aa_rotate_tx)
        .await?;
    // Update the test environment with the new owner (this is just for
    // completeness, not needed for this test)
    test_env.owner = Some(new_aa_owner);

    // Step 3: submit the original certificate which should now fail
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(cert).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    let summary = effects_cert.summary_for_debug();

    assert!(
        summary.status.is_failure(),
        "Expected the TX execution to fail"
    );
    assert!(
        summary.gas_cost_summary.gas_used() == 3401600
            && summary.mutated_object_count == 2
            && summary.created_object_count == 0
            && summary.unwrapped_object_count == 0
            && summary.deleted_object_count == 0
            && summary.wrapped_object_count == 0,
        "Expected gas to be used in the failed transaction and that only the gas object was mutated and the TX input object was bumped in version",
    );

    let (error, command) = summary.status.unwrap_err();
    assert_eq!(
        command,
        Some(0),
        "Without the flag, the authenticator abort is reported at command index 0",
    );
    assert!(
        matches!(
            &error,
            ExecutionError::MoveAbort{location: MoveLocation { module, function_name, .. }, code: abort_code}
            if module.as_str() == "basic_keyed_aa"
            && function_name.as_ref().is_some_and(|f|f.as_str() == "authenticate_ed25519")
            && ErrorBitset::from_u64(*abort_code).unwrap().error_code() == Some(0)
        ),
        "Expected failure to be a bare Move abort in basic_keyed_aa::authenticate_ed25519, got: {error:?}",
    );

    Ok(())
}

/// The pre-consensus authentication path (`authenticate_transaction`, run when
/// a validator signs a transaction) reports a failing authenticator the same
/// way as the execution path. With `report_move_authentication_error` enabled,
/// the resulting `MoveAuthenticatorExecutionFailure` reads as a Move
/// authentication failure and carries no command index.
#[sim_test]
async fn test_pre_consensus_authentication_failure() -> Result<(), anyhow::Error> {
    test_authentication_failure_is_rejected(false).await
}

#[sim_test]
async fn test_authentication_failure_pcool_flow() -> Result<(), anyhow::Error> {
    test_authentication_failure_is_rejected(true).await
}

async fn test_authentication_failure_is_rejected(pcool: bool) -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(pcool);
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender = aa_ref.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(
            pt, aa_gas, aa_sender, None, // No sponsor
        )
        .await?;

    // Sign the authenticator over a digest that does not match the transaction,
    // so `authenticate_ed25519` aborts while the validator signs (pre-consensus).
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&[0u8; 32])?];
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);

    let err = test_env.admission_error(pcool, tx).await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!("Expected MoveAuthenticatorExecutionFailure, got: {err:?}");
    };
    assert!(
        error.contains("Move authentication failed"),
        "Expected the failure to be reported as a Move authentication error, got: {error}",
    );
    assert!(
        !error.contains("command index"),
        "Expected an authentication failure to carry no command index, got: {error}",
    );

    Ok(())
}

/// Denying the package that holds the authenticate function must stop the
/// transaction, even though that package is named by neither a command nor a
/// linkage table.
///
/// The second half pins the ordering: with a signature that cannot verify, the
/// deny check has to win over the authenticator execution that would otherwise
/// report the Move abort. Reaching that abort would mean code from a denied
/// package ran before the transaction was turned away.
#[sim_test]
async fn test_authenticator_package_denied() -> Result<(), anyhow::Error> {
    test_authenticator_package_is_denied(false).await
}

#[sim_test]
async fn test_authenticator_package_denied_pcool_flow() -> Result<(), anyhow::Error> {
    test_authenticator_package_is_denied(true).await
}

async fn test_authenticator_package_is_denied(pcool: bool) -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(pcool);
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let validator = test_env.test_cluster.get_validator_pubkeys()[0];
    let aa_sender = aa_ref.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let aa_coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(1000000), aa_sender)
        .await;

    // The package id only exists once the package is published, which is after
    // the cluster was built, so the deny list is installed by restarting. Only
    // the validator this test queries needs it.
    test_env
        .test_cluster
        .update_transaction_deny_config_on(
            &validator,
            TransactionDenyConfigBuilder::new()
                .add_denied_package(test_env.aa_package_id.unwrap())
                .build(),
        )
        .await;

    // A plain transfer, so the account's package is named by the authenticator
    // alone. A transaction that called into that package would be turned away
    // by the command-level check even without the one under test.
    let pt = test_env.craft_object_transfer(aa_coin, test_env.owner.unwrap())?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // A transaction that would otherwise succeed.
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    let tx = TransactionEnvelope::from_user_sig_data(tx_data.clone(), signatures);

    let err = test_env.admission_error_on(&validator, pcool, tx).await;
    let IotaError::UserInput {
        error: UserInputError::TransactionDenied { error },
    } = &err
    else {
        panic!("Expected TransactionDenied, got: {err:?}");
    };
    assert!(
        error.contains(&test_env.aa_package_id.unwrap().to_string()),
        "Expected the denied authenticator package to be named, got: {error}",
    );

    // A signature over the wrong digest, which `authenticate_ed25519` would
    // abort on. The deny check must answer first.
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&[0u8; 32])?];
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);

    let err = test_env.admission_error_on(&validator, pcool, tx).await;
    assert!(
        matches!(
            &err,
            IotaError::UserInput {
                error: UserInputError::TransactionDenied { .. }
            }
        ),
        "Expected the deny check to precede authenticator execution, got: {err:?}",
    );

    Ok(())
}

/// Same scenario as [`test_authenticator_package_denied`] with
/// `deny_authenticator_packages` disabled: the transaction goes through, which
/// is both the pre-37 behaviour and the proof that the other test's rejection
/// comes from the check under test rather than from somewhere else.
#[sim_test]
async fn test_authenticator_package_denied_without_flag() -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_deny_authenticator_packages_for_testing(false);
        config
    });

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let validator = test_env.test_cluster.get_validator_pubkeys()[0];
    let aa_sender = aa_ref.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let aa_coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(1000000), aa_sender)
        .await;

    test_env
        .test_cluster
        .update_transaction_deny_config_on(
            &validator,
            TransactionDenyConfigBuilder::new()
                .add_denied_package(test_env.aa_package_id.unwrap())
                .build(),
        )
        .await;

    let pt = test_env.craft_object_transfer(aa_coin, test_env.owner.unwrap())?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    let tx_digest = tx_data.digest().into_bytes();
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&tx_digest)?];
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);

    test_env.handle_tx_in_process(&validator, tx).await?;

    Ok(())
}

/// Same scenario as [`test_pre_consensus_authentication_failure`], but with
/// `report_move_authentication_error` disabled: the pre-consensus path must
/// still gate on the flag and surface the authenticator's bare Move abort,
/// keeping the (misleading) command index 0.
#[sim_test]
async fn test_pre_consensus_authentication_failure_without_report_flag() -> Result<(), anyhow::Error>
{
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();

    // Disable reporting the authentication failure as a distinct error.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_report_move_authentication_error_for_testing(false);
        config
    });

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender = aa_ref.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), aa_sender)
        .await;
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(
            pt, aa_gas, aa_sender, None, // No sponsor
        )
        .await?;

    // Sign the authenticator over a digest that does not match the transaction,
    // so `authenticate_ed25519` aborts while the validator signs (pre-consensus).
    let signatures = vec![test_env.create_move_authenticator_for_ed25519(&[0u8; 32])?];
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, signatures);

    let err = test_env.handle_tx(tx).await.unwrap_err();
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!("Expected MoveAuthenticatorExecutionFailure, got: {err:?}");
    };
    // The flag gates the pre-consensus path too: the abort is reported bare,
    // keeping the authenticator's internal command index 0 and no wrapping.
    assert!(
        error.contains("command index: 0"),
        "Without the flag, the authenticator abort must keep command index 0, got: {error}",
    );
    assert!(
        !error.contains("Move authentication failed"),
        "Without the flag, the failure must not be wrapped as an authentication error, got: {error}",
    );

    Ok(())
}

/// Test in 3 steps
/// 1) Create a valid TX1 certificate signed by validators where sender is an AA account using a
///    owned Coin as gas
/// 2) Tamper with the AA shared object by creating a second TX2, with sender being a random Bob
///    address, altering the state calling the “receive“ function for the Coin used as gas in TX1
/// 3) Submit the original certificate TX1 which should NOT fail during post-consensus, because
///    validators originally run the authenticate and it passed. What fails is the execution of TX2
///    because of the conflict on the
///   receiving object
#[sim_test]
async fn test_receiving_gas_executing_aa_tx_first() -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // Build a test environment and create an abstract account
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    // AA account address
    let aa_sender: Address = aa_ref.object_id.into();

    // Retrieve the keystore and setup secondary random account (Bob)
    let bob = {
        let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
        keystore
            .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
            .expect("ED25519 key generation should not fail")
            .0
    };
    assert!(bob != aa_sender);

    // Fund AA and Bob with gas; AA account's gas coin is the conflicting one
    let bob_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), bob)
        .await;
    let conflict_coin_ref = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    // Step 1: create TX1 where the sender is the AA using the owned "conflict" Coin
    // as gas
    let pt1 = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx1_data = test_env
        .craft_tx_from_pt(pt1, conflict_coin_ref, aa_sender, None)
        .await?;
    // Create the MoveAuthenticator for the free access authenticator
    let signatures = vec![test_env.create_move_authenticator_for_free_access()?];
    // Create the TX envelope and send it for validators signing
    let tx1 = TransactionEnvelope::from_user_sig_data(tx1_data, signatures);
    let tx1_cert = test_env
        .test_cluster
        .create_certificate(tx1, Some(client_ip))
        .await
        .expect("TX1 certificate creation should succeed");

    // Step 2: create TX2 where the sender is Bob, calling the receiving function on
    // the same "conflict" Coin used by TX1
    let pt2 = test_env.craft_aa_receive_gas_ptb(
        conflict_coin_ref,
        AA_MODULE_NAME,
        AA_RECEIVE_OBJECT_FN_NAME_NO_SENDER_CHECK,
    )?;
    let tx2_data = test_env.craft_tx_from_pt(pt2, bob_gas, bob, None).await?;
    // Create the TX envelope and send it for validators signing
    let tx2 = test_env.test_cluster.wallet.sign_transaction(&tx2_data);
    let tx2_cert = test_env
        .test_cluster
        .create_certificate(tx2, Some(client_ip))
        .await
        .expect("TX2 certificate creation should succeed");
    // Submit the TX2 certificate which should fail during execution because of
    // trying to receive an object owned by an AA account
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(tx2_cert).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    assert!(
        effects_cert.summary_for_debug().status.is_failure(),
        "Expected the TX execution to fail due to receiving an object owned by an AA account"
    );

    // Step 3: submit the original certificate TX1 which should NOT fail during the
    // execution
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(tx1_cert).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    assert!(
        effects_cert.summary_for_debug().status.is_success(),
        "Expected the TX execution to succeed"
    );

    Ok(())
}

/// Test in 4 steps:
/// 1) Create TX1 where Bob calls the receiving function on a coin owned by an AA account.
/// 2) Create TX2 where the AA sender tries to use the conflict coin as input.
/// 3) Submit the original TX1 certificate. This fails with an execution abort.
/// 4) Submit the original TX2 certificate. This should now succeed.
#[sim_test]
async fn test_receiving_gas_executing_aa_tx_later() -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // Build a test environment and create an abstract account
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    // AA account address
    let aa_sender: Address = aa_ref.object_id.into();

    // Retrieve the keystore and setup secondary random account (Bob)
    let bob = {
        let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
        keystore
            .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
            .expect("ED25519 key generation should not fail")
            .0
    };
    assert!(bob != aa_sender);

    // Fund AA and Bob with gas; AA account's gas coin is the conflicting one
    let bob_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), bob)
        .await;
    let conflict_coin_ref = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let second_gas_coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    // Step 1: create TX1 where the sender is Bob, calling the receiving function on
    // a coin owned by the AA account
    let pt1 = test_env.craft_aa_receive_gas_ptb(
        conflict_coin_ref,
        AA_MODULE_NAME,
        AA_RECEIVE_OBJECT_FN_NAME_NO_SENDER_CHECK,
    )?;
    let tx1_data = test_env.craft_tx_from_pt(pt1, bob_gas, bob, None).await?;
    // Create the TX envelope and send it for validators signing
    let tx1 = test_env.test_cluster.wallet.sign_transaction(&tx1_data);
    // This must NOT fail during signing
    let tx1_cert = test_env
        .test_cluster
        .create_certificate(tx1, Some(client_ip))
        .await;
    assert!(
        tx1_cert.is_ok(),
        "Expected TX1 certificate creation to success"
    );

    // Step 2: create a TX2 which uses the conflict Coin owned by the AA account as
    // input
    let pt2 = test_env.craft_object_transfer(conflict_coin_ref, Address::ZERO)?;
    let tx2_data = test_env
        .craft_tx_from_pt(pt2, second_gas_coin, aa_sender, None)
        .await?;
    // Create the MoveAuthenticator for the free access authenticator
    let signatures = vec![test_env.create_move_authenticator_for_free_access()?];
    // Create the TX envelope and send it for validators signing
    let tx2 = TransactionEnvelope::from_user_sig_data(tx2_data, signatures);
    let tx2_cert = test_env
        .test_cluster
        .create_certificate(tx2, Some(client_ip))
        .await;
    assert!(
        tx2_cert.is_ok(),
        "Expected TX2 certificate creation to succeed"
    );

    // Step 3: submit the original certificate TX1 which should fail
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(tx1_cert.unwrap()).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    let summary = effects_cert.summary_for_debug();
    assert!(
        summary.status.is_failure(),
        "Expected the TX1 execution to fail execution"
    );

    // Step 4: Submit the original certificate TX2 which should now succeed
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(tx2_cert.unwrap()).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    let summary = effects_cert.summary_for_debug();
    assert!(
        summary.status.is_success(),
        "Expected the TX2 execution to succeed"
    );

    Ok(())
}

/// Test in 5 steps:
/// 1) Create TX1 where Bob calls the receiving function on a coin owned by the AA object (before
///    the AA account is actually created). The AA object is NOT an account yet (just a shared
///    object).
/// 2) Make the AA become the actual account (delayed AA creation).
/// 3) Create TX2 where the AA sender tries to use the conflict coin as input.
/// 4) Submit the original TX1 certificate. This fails with an execution abort.
/// 5) Submit the original TX2 certificate. This should now succeed.
#[sim_test]
async fn test_failing_receiving_gas_then_create_account() -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // Build a test environment and create a delayed abstract account object (still
    // not account)
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_delayed_abstract_account_object(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    // AA account address
    let aa_sender: Address = aa_ref.object_id.into();

    // Retrieve the keystore and setup secondary random account (Bob)
    let bob = {
        let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
        keystore
            .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
            .expect("ED25519 key generation should not fail")
            .0
    };
    assert!(bob != aa_sender);

    // Fund AA and Bob with gas; AA account's gas coin is the conflicting one
    let bob_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), bob)
        .await;
    let conflict_coin_ref = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let second_gas_coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    // Step 1: create TX1 where the sender is Bob, calling the receiving function on
    // a coin owned by the AA object
    let pt1 = test_env.craft_aa_receive_gas_ptb(
        conflict_coin_ref,
        AA_MODULE_NAME,
        AA_RECEIVE_OBJECT_FN_NAME_NO_SENDER_CHECK,
    )?;
    let tx1_data = test_env.craft_tx_from_pt(pt1, bob_gas, bob, None).await?;
    // Create the TX envelope and send it for validators signing
    let tx1 = test_env.test_cluster.wallet.sign_transaction(&tx1_data);
    // This must NOT fail during signing
    let tx1_cert = test_env
        .test_cluster
        .create_certificate(tx1, Some(client_ip))
        .await;
    assert!(
        tx1_cert.is_ok(),
        "Expected TX1 certificate creation to success"
    );

    // Step 2: create the AA account (from the delayed abstract account object)
    let effects = test_env.make_delayed_abstract_account().await?;
    assert!(
        effects.status().is_success(),
        "Expected make_delayed_abstract_account to succeed, got: {:?}",
        effects.status()
    );

    // Step 3: create a TX2 which uses the conflict Coin owned by the AA as gas
    let pt2 = test_env.craft_object_transfer(conflict_coin_ref, Address::ZERO)?;
    let tx2_data = test_env
        .craft_tx_from_pt(pt2, second_gas_coin, aa_sender, None)
        .await?;
    // Create the MoveAuthenticator for the free access authenticator
    let signatures = vec![test_env.create_move_authenticator_for_free_access()?];
    // Create the TX envelope and send it for validators signing
    let tx2 = TransactionEnvelope::from_user_sig_data(tx2_data, signatures);
    let tx2_cert = test_env
        .test_cluster
        .create_certificate(tx2, Some(client_ip))
        .await;
    assert!(
        tx2_cert.is_ok(),
        "Expected TX2 certificate creation to succeed"
    );

    // Step 4: submit the original certificate TX1 which should fail
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(tx1_cert.unwrap()).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    let summary = effects_cert.summary_for_debug();
    assert!(
        summary.status.is_failure(),
        "Expected the TX1 execution to fail execution"
    );

    // Step 5: Submit the original certificate TX2 which should succeed
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(tx2_cert.unwrap()).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    let summary = effects_cert.summary_for_debug();
    assert!(
        summary.status.is_success(),
        "Expected the TX2 execution to succeed"
    );

    Ok(())
}

/// Test in 4 steps:
/// 1) Create TX1 where Bob calls the receiving function on a coin owned by the AA object (before
///    the AA account is actually created). The AA object is NOT an account yet (just a shared
///    object).
/// 2) Submit the original TX1 certificate. This is successful because the AA is not yet an account.
/// 3) Make the AA become the actual account (delayed AA creation).
/// 4) Create and submit a TX2 where the AA sender tries to use the conflict coin using the latest
///    reference, this should now succeed.
#[sim_test]
async fn test_successful_receiving_gas_then_create_account() -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // Build a test environment and create a delayed abstract account object (still
    // not account)
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_delayed_abstract_account_object(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    // AA account address
    let aa_sender: Address = aa_ref.object_id.into();

    // Retrieve the keystore and setup secondary random account (Bob)
    let bob = {
        let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
        keystore
            .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
            .expect("ED25519 key generation should not fail")
            .0
    };
    assert!(bob != aa_sender);

    // Fund AA and Bob with gas; AA account's gas coin is the conflicting one
    let bob_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), bob)
        .await;
    let conflict_coin_ref = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let second_gas_coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    // Step 1: create TX1 where the sender is Bob, calling the receiving function on
    // a coin owned by the AA object
    let pt1 = test_env.craft_aa_receive_gas_ptb(
        conflict_coin_ref,
        AA_DELAYED_MODULE_NAME,
        AA_RECEIVE_OBJECT_FN_NAME_NO_SENDER_CHECK,
    )?;
    let tx1_data = test_env.craft_tx_from_pt(pt1, bob_gas, bob, None).await?;
    // Create the TX envelope and send it for validators signing
    let tx1 = test_env.test_cluster.wallet.sign_transaction(&tx1_data);
    // This must NOT fail during signing
    let tx1_cert = test_env
        .test_cluster
        .create_certificate(tx1, Some(client_ip))
        .await;
    assert!(
        tx1_cert.is_ok(),
        "Expected TX1 certificate creation to success"
    );

    // Step 2: submit the original certificate TX1 which should succeed because the
    // AA object is not yet an account
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(tx1_cert.unwrap()).with_events(),
            Some(client_ip),
        )
        .await
        .unwrap();
    let summary = effects_cert.summary_for_debug();
    assert!(
        summary.status.is_success(),
        "Expected the TX1 execution to succeed"
    );
    let conflict_coin_ref = *effects_cert
        .all_changed_objects()
        .iter()
        .find(|(changed, _)| changed.reference().object_id == conflict_coin_ref.object_id)
        .expect("Expected to find the updated conflict coin object")
        .0
        .reference();

    // Step 3: create the AA account (from the delayed abstract account object)
    let effects = test_env.make_delayed_abstract_account().await?;
    assert!(
        effects.status().is_success(),
        "Expected make_delayed_abstract_account to succeed, got: {:?}",
        effects.status()
    );

    // Step 4: create a TX2 which uses the conflict Coin owned by the AA as gas
    let pt2 = test_env.craft_object_transfer(conflict_coin_ref, Address::ZERO)?;
    let tx2_data = test_env
        .craft_tx_from_pt(pt2, second_gas_coin, aa_sender, None)
        .await?;
    // Create the MoveAuthenticator for the free access authenticator
    let signatures = vec![test_env.create_move_authenticator_for_free_access()?];
    // Create the TX envelope and send it for validators signing
    let tx2 = TransactionEnvelope::from_user_sig_data(tx2_data, signatures);
    // Submit TX2 for execution and expect success
    test_env.execute_and_check_tx_correctness(tx2).await
}

/// Under P-COOL, receiving a coin that belongs to an account fails at execution
/// and leaves the coin to the account. Bob calls the receive function on a coin
/// owned by the account, which fails, and then the account uses the coin, as
/// gas when `use_as_gas` is set and as an input otherwise.
async fn receiving_a_coin_of_an_account_fails_and_the_account_keeps_it(
    use_as_gas: bool,
) -> Result<(), anyhow::Error> {
    use iota_sdk_types::ExecutionStatus;

    /// `EAccountCannotReceiveObject` of the framework's `transfer` module.
    const E_ACCOUNT_CANNOT_RECEIVE_OBJECT: u64 = 5;

    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_sender: Address = aa_ref.object_id.into();

    let bob = {
        let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
        keystore
            .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
            .expect("ED25519 key generation should not fail")
            .0
    };
    let bob_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), bob)
        .await;
    let conflict_coin_ref = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let second_gas_coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_receive_gas_ptb(
        conflict_coin_ref,
        AA_MODULE_NAME,
        AA_RECEIVE_OBJECT_FN_NAME_NO_SENDER_CHECK,
    )?;
    let tx_data = test_env.craft_tx_from_pt(pt, bob_gas, bob, None).await?;
    let receive_tx = test_env.test_cluster.wallet.sign_transaction(&tx_data);
    let (effects, _) = test_env
        .test_cluster
        .execute_transaction_return_raw_effects(receive_tx)
        .await?;
    let ExecutionStatus::Failure { error, .. } = effects.status() else {
        panic!("expected the receive to fail, got {:?}", effects.status());
    };
    assert!(
        matches!(
            error,
            ExecutionError::MoveAbort {
                location: MoveLocation { package, module, function_name, .. },
                code: E_ACCOUNT_CANNOT_RECEIVE_OBJECT,
            } if *package == ObjectId::FRAMEWORK
                && module.as_str() == "transfer"
                && function_name.as_ref().is_some_and(|name| name.as_str() == "receive_impl")
        ),
        "expected the receive to abort with transfer::EAccountCannotReceiveObject, got {error:?}"
    );

    let (pt, gas_coin) = if use_as_gas {
        (
            test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?,
            conflict_coin_ref,
        )
    } else {
        (
            test_env.craft_object_transfer(conflict_coin_ref, Address::ZERO)?,
            second_gas_coin,
        )
    };
    let tx_data = test_env
        .craft_tx_from_pt(pt, gas_coin, aa_sender, None)
        .await?;
    let signatures = vec![test_env.create_move_authenticator_for_free_access()?];
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await
}

/// P-COOL counterpart of `test_receiving_gas_executing_aa_tx_first`: the coin
/// is the account's gas.
#[sim_test]
async fn test_receiving_gas_executing_aa_tx_first_pcool_flow() -> Result<(), anyhow::Error> {
    receiving_a_coin_of_an_account_fails_and_the_account_keeps_it(true).await
}

/// P-COOL counterpart of `test_receiving_gas_executing_aa_tx_later`: the coin
/// is an input of the account's transaction.
#[sim_test]
async fn test_receiving_gas_executing_aa_tx_later_pcool_flow() -> Result<(), anyhow::Error> {
    receiving_a_coin_of_an_account_fails_and_the_account_keeps_it(false).await
}

/// P-COOL counterpart of `test_failing_receiving_gas_then_create_account`.
/// Bob calls the account's receive function on a coin of an object that is not
/// an account yet, which fails because the object has another type. The object
/// then becomes an account, and the account uses the coin.
#[sim_test]
async fn test_failing_receiving_gas_then_create_account_pcool_flow() -> Result<(), anyhow::Error> {
    use iota_sdk_types::{CommandArgumentError, ExecutionStatus};

    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_delayed_abstract_account_object(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_sender: Address = aa_ref.object_id.into();

    let bob = {
        let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
        keystore
            .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
            .expect("ED25519 key generation should not fail")
            .0
    };
    let bob_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), bob)
        .await;
    let conflict_coin_ref = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let second_gas_coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_receive_gas_ptb(
        conflict_coin_ref,
        AA_MODULE_NAME,
        AA_RECEIVE_OBJECT_FN_NAME_NO_SENDER_CHECK,
    )?;
    let tx_data = test_env.craft_tx_from_pt(pt, bob_gas, bob, None).await?;
    let receive_tx = test_env.test_cluster.wallet.sign_transaction(&tx_data);
    let (effects, _) = test_env
        .test_cluster
        .execute_transaction_return_raw_effects(receive_tx)
        .await?;
    let ExecutionStatus::Failure { error, command } = effects.status() else {
        panic!("expected the receive to fail, got {:?}", effects.status());
    };
    assert_eq!(
        *command,
        Some(0),
        "the receive call must be the failing command"
    );
    assert!(
        matches!(
            error,
            ExecutionError::CommandArgumentError {
                argument: 0,
                kind: CommandArgumentError::TypeMismatch,
            }
        ),
        "expected the object of another type to be rejected as the receive's argument, got {error:?}"
    );

    let effects = test_env.make_delayed_abstract_account().await?;
    assert!(
        effects.status().is_success(),
        "Expected make_delayed_abstract_account to succeed, got: {:?}",
        effects.status()
    );

    let pt = test_env.craft_object_transfer(conflict_coin_ref, Address::ZERO)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, second_gas_coin, aa_sender, None)
        .await?;
    let signatures = vec![test_env.create_move_authenticator_for_free_access()?];
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await
}

/// P-COOL counterpart of `test_successful_receiving_gas_then_create_account`.
/// Bob receives a coin of an object that is not an account yet, which
/// succeeds. The object then becomes an account, and the account transfers
/// the coin at its new version.
#[sim_test]
async fn test_successful_receiving_gas_then_create_account_pcool_flow() -> Result<(), anyhow::Error>
{
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_delayed_abstract_account_object(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_sender: Address = aa_ref.object_id.into();

    let bob = {
        let keystore = test_env.test_cluster.wallet.config_mut().keystore_mut();
        keystore
            .generate_and_add_new_key(SignatureScheme::Ed25519, None, None, None)
            .expect("ED25519 key generation should not fail")
            .0
    };
    let bob_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), bob)
        .await;
    let conflict_coin_ref = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;
    let second_gas_coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_receive_gas_ptb(
        conflict_coin_ref,
        AA_DELAYED_MODULE_NAME,
        AA_RECEIVE_OBJECT_FN_NAME_NO_SENDER_CHECK,
    )?;
    let tx_data = test_env.craft_tx_from_pt(pt, bob_gas, bob, None).await?;
    let receive_tx = test_env.test_cluster.wallet.sign_transaction(&tx_data);
    let (effects, _) = test_env
        .test_cluster
        .execute_transaction_return_raw_effects(receive_tx)
        .await?;
    assert!(
        effects.status().is_success(),
        "expected the receive to succeed, got {:?}",
        effects.status()
    );
    let conflict_coin_ref = *effects
        .mutated()
        .iter()
        .find(|changed| changed.reference().object_id == conflict_coin_ref.object_id)
        .expect("the received coin must be mutated")
        .reference();

    let effects = test_env.make_delayed_abstract_account().await?;
    assert!(
        effects.status().is_success(),
        "Expected make_delayed_abstract_account to succeed, got: {:?}",
        effects.status()
    );

    let pt = test_env.craft_object_transfer(conflict_coin_ref, Address::ZERO)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, second_gas_coin, aa_sender, None)
        .await?;
    let signatures = vec![test_env.create_move_authenticator_for_free_access()?];
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data, signatures,
        ))
        .await
}

// ----------------------------------------------------------
// ----------- Sponsor Move authentication tests ------------
// ----------------------------------------------------------

/// A sponsored TX where both the sender (AA) and the sponsor (AA) carry a
/// MoveAuthenticator must succeed(enable_move_authentication_for_sponsor =
/// true).
#[sim_test]
async fn test_aa_sender_and_aa_sponsor_succeeded_with_enabled_move_auth_for_sponsor_pre_consensus_flow()
-> Result<(), anyhow::Error> {
    test_aa_sender_and_aa_sponsor_succeeded_with_enabled_move_auth_for_sponsor(false).await
}

#[sim_test]
async fn test_aa_sender_and_aa_sponsor_succeeded_with_enabled_move_auth_for_sponsor_pcool_flow()
-> Result<(), anyhow::Error> {
    test_aa_sender_and_aa_sponsor_succeeded_with_enabled_move_auth_for_sponsor(true).await
}

async fn test_aa_sender_and_aa_sponsor_succeeded_with_enabled_move_auth_for_sponsor(
    pcool: bool,
) -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(pcool);
    telemetry_subscribers::init_for_testing();

    // Build the test environment and create the sender AA.
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let sender_aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = sender_aa_ref.object_id.into();

    // Create a second AA that will act as the sponsor.
    let sponsor_aa_ref = test_env.create_extra_abstract_account().await?;
    let sponsor_addr: Address = sponsor_aa_ref.object_id.into();

    // Fund the sponsor AA so it can provide gas.
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor_addr)
        .await;

    // Build a simple sponsored PTB: sender = AA, sponsor = AA.
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, aa_sender, Some(sponsor_addr))
        .await?;
    let tx_digest = tx_data.digest().into_bytes();

    // Both sender and sponsor provide MoveAuthenticators.
    let sender_aa_sig = test_env.create_move_authenticator_for_ed25519(&tx_digest)?;
    let sponsor_aa_sig =
        test_env.create_move_authenticator_for_ed25519_for_ref(sponsor_aa_ref, &tx_digest)?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_aa_sig, sponsor_aa_sig]);

    // The TX must succeed with both AA sender and AA sponsor.
    test_env.execute_and_check_tx_correctness(tx).await
}

/// A sponsored TX where the sender is a regular account but the sponsor carries
/// a MoveAuthenticator must succeed(enable_move_authentication_for_sponsor
/// = true).
#[sim_test]
async fn test_sponsor_only_move_auth_succeeded_with_enabled_move_auth_for_sponsor()
-> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    // Build the test environment; the AA here will be the *sponsor*, not the
    // sender.
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let sponsor_aa_ref = test_env.aa_ref.unwrap();
    let sponsor_addr: Address = sponsor_aa_ref.object_id.into();

    // The sender is a regular IOTA account from the keystore.
    let sender = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .addresses()
        .first()
        .cloned()
        .unwrap();

    // Fund the sponsor AA so it can provide gas.
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor_addr)
        .await;

    // Build a sponsored PTB: sender = regular account, sponsor = AA.
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.transfer_iota(sender, None);
    let pt = builder.finish();
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, sender, Some(sponsor_addr))
        .await?;

    // Sender signs with a regular key; sponsor provides a MoveAuthenticator.
    let sender_sig = UserSignature::Simple(
        test_env
            .test_cluster
            .wallet
            .config()
            .keystore()
            .sign_secure(&sender, &tx_data, Intent::iota_transaction())?,
    );
    let sponsor_aa_sig =
        test_env.create_move_authenticator_for_free_access_for_ref(sponsor_aa_ref)?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_sig, sponsor_aa_sig]);

    // The TX must succeed when the sender is a regular account and AA sponsor.
    test_env.execute_and_check_tx_correctness(tx).await
}

/// A sponsored TX where both the sender (AA) and the sponsor (AA) carry a
/// MoveAuthenticator and use the same shared object must
/// succeed(enable_move_authentication_for_sponsor = true).
#[sim_test]
async fn test_aa_sender_and_aa_sponsor_use_the_same_shared_object_succeeded_with_enabled_move_auth_for_sponsor_pre_consensus_flow()
-> Result<(), anyhow::Error> {
    test_aa_sender_and_aa_sponsor_use_the_same_shared_object_succeeded_with_enabled_move_auth_for_sponsor(false).await
}

#[sim_test]
async fn test_aa_sender_and_aa_sponsor_use_the_same_shared_object_succeeded_with_enabled_move_auth_for_sponsor_pcool_flow()
-> Result<(), anyhow::Error> {
    test_aa_sender_and_aa_sponsor_use_the_same_shared_object_succeeded_with_enabled_move_auth_for_sponsor(true).await
}

async fn test_aa_sender_and_aa_sponsor_use_the_same_shared_object_succeeded_with_enabled_move_auth_for_sponsor(
    pcool: bool,
) -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(pcool);
    telemetry_subscribers::init_for_testing();

    // Build the test environment and create the sender AA.
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let sender_aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = sender_aa_ref.object_id.into();

    // Create a second AA that will act as the sponsor.
    let sponsor_aa_ref = test_env
        .create_extra_abstract_account_with(AA_AUTHENTICATE_FN_NAME_WITH_SPONSOR_AND_SENDER)
        .await?;
    let sponsor_addr: Address = sponsor_aa_ref.object_id.into();

    // Fund the sponsor AA so it can provide gas.
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor_addr)
        .await;

    // Build a simple sponsored PTB.
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, aa_sender, Some(sponsor_addr))
        .await?;
    let tx_digest = tx_data.digest().into_bytes();

    // Both sender and sponsor provide MoveAuthenticators.
    let sender_aa_sig = test_env.create_move_authenticator_for_ed25519(&tx_digest)?;
    // The sender object is used in both MoveAuthenticators.
    let sponsor_aa_sig =
        test_env.create_move_authenticator_with_sponsor_and_sender(sponsor_aa_ref)?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_aa_sig, sponsor_aa_sig]);

    // The TX must succeed with both AA sender and AA sponsor.
    test_env.execute_and_check_tx_correctness(tx).await
}

/// A sponsored TX where both sender (AA) and sponsor (AA) each carry a
/// MoveAuthenticator must be rejected because having more than one
/// MoveAuthenticator is not supported(enable_move_authentication_for_sponsor =
/// false).
#[sim_test]
async fn test_two_move_authenticators_rejected_with_disabled_move_auth_for_sponsor()
-> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();

    // Disable Move authentication for the sponsor.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_move_authentication_for_sponsor_for_testing(false);
        config.set_pre_consensus_sponsor_only_move_authentication_for_testing(false);
        config
    });

    // Build the test environment and create the sender AA.
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let sender_aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = sender_aa_ref.object_id.into();

    // Create a second AA that will act as the sponsor.
    let sponsor_aa_ref = test_env.create_extra_abstract_account().await?;
    let sponsor_addr: Address = sponsor_aa_ref.object_id.into();

    // Fund the sponsor AA so it can provide gas.
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor_addr)
        .await;

    // Build a simple sponsored PTB: sender = AA, sponsor = AA.
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, aa_sender, Some(sponsor_addr))
        .await?;

    // Both sender and sponsor provide MoveAuthenticators.
    let sender_aa_sig = test_env.create_move_authenticator_for_free_access()?;
    let sponsor_aa_sig =
        test_env.create_move_authenticator_for_free_access_for_ref(sponsor_aa_ref)?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_aa_sig, sponsor_aa_sig]);

    // The TX must be rejected: >1 MoveAuthenticator is not allowed.
    let err = test_env.handle_tx(tx).await.unwrap_err();

    assert!(
        matches!(
            &err,
            IotaError::UserInput {
                error: UserInputError::Unsupported(msg)
            } if msg == "SenderSignedTransaction with more than one MoveAuthenticator is not supported"
        ),
        "Expected Unsupported error for >1 MoveAuthenticator, got: {err:?}"
    );

    Ok(())
}

/// A sponsored TX where the sender is a regular account but the sponsor carries
/// a MoveAuthenticator must be rejected because MoveAuthenticator is only
/// allowed for the sender(enable_move_authentication_for_sponsor = false).
#[sim_test]
async fn test_sponsor_only_move_auth_rejected_with_disabled_move_auth_for_sponsor()
-> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();

    // Disable Move authentication for the sponsor.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_move_authentication_for_sponsor_for_testing(false);
        config.set_pre_consensus_sponsor_only_move_authentication_for_testing(false);
        config
    });

    // Build the test environment; the AA here will be the *sponsor*, not the
    // sender.
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let sponsor_aa_ref = test_env.aa_ref.unwrap();
    let sponsor_addr: Address = sponsor_aa_ref.object_id.into();

    // The sender is a regular IOTA account from the keystore.
    let sender = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .addresses()
        .first()
        .cloned()
        .unwrap();

    // Fund the sponsor AA so it can provide gas.
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor_addr)
        .await;

    // Build a sponsored PTB: sender = regular account, sponsor = AA.
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.transfer_iota(sender, None);
    let pt = builder.finish();
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, sender, Some(sponsor_addr))
        .await?;

    // Sender signs with a regular key; sponsor provides a MoveAuthenticator.
    let sender_sig = UserSignature::Simple(
        test_env
            .test_cluster
            .wallet
            .config()
            .keystore()
            .sign_secure(&sender, &tx_data, Intent::iota_transaction())?,
    );
    let sponsor_aa_sig =
        test_env.create_move_authenticator_for_free_access_for_ref(sponsor_aa_ref)?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_sig, sponsor_aa_sig]);

    // The TX must be rejected: the single MoveAuthenticator belongs to the
    // sponsor, not the sender, which is not allowed.
    let err = test_env.handle_tx(tx).await.unwrap_err();

    assert!(
        matches!(
            &err,
            IotaError::UserInput {
                error: UserInputError::Unsupported(msg)
            } if msg == "SenderSignedTransaction can have MoveAuthenticator only for the sender"
        ),
        "Expected Unsupported error for sponsor-only MoveAuthenticator, got: {err:?}"
    );

    Ok(())
}

/// A sponsored TX where one MoveAuthenticator is for a third AA (neither
/// sender nor sponsor) must be rejected(enable_move_authentication_for_sponsor
/// = true).
#[sim_test]
async fn test_wrong_signer_move_auth_rejected_with_enabled_move_auth_for_sponsor()
-> Result<(), anyhow::Error> {
    test_wrong_signer_move_auth_is_rejected(false).await
}

#[sim_test]
async fn test_wrong_signer_move_auth_rejected_pcool_flow() -> Result<(), anyhow::Error> {
    test_wrong_signer_move_auth_is_rejected(true).await
}

async fn test_wrong_signer_move_auth_is_rejected(pcool: bool) -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(pcool);
    telemetry_subscribers::init_for_testing();

    // Build the test environment and create the sender AA.
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let sender_aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = sender_aa_ref.object_id.into();

    // Create a second AA that will act as the sponsor.
    let sponsor_aa_ref = test_env.create_extra_abstract_account().await?;
    let sponsor_addr: Address = sponsor_aa_ref.object_id.into();

    // Create a third AA that is unrelated to this transaction.
    let unrelated_aa_ref = test_env.create_extra_abstract_account().await?;

    // Fund the sponsor AA so it can provide gas.
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor_addr)
        .await;

    // Build a simple sponsored PTB: sender = AA, sponsor = AA.
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, aa_sender, Some(sponsor_addr))
        .await?;

    // Sender provides a valid MoveAuthenticator; sponsor provides one for an
    // unrelated AA instead of its own.
    let sender_aa_sig = test_env.create_move_authenticator_for_free_access()?;
    let unrelated_aa_sig =
        test_env.create_move_authenticator_for_free_access_for_ref(unrelated_aa_ref)?;
    let tx =
        TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_aa_sig, unrelated_aa_sig]);

    // The TX must be rejected: the sponsor's signature is absent.
    let err = test_env.admission_error(pcool, tx).await;

    assert!(
        matches!(&err, IotaError::SignerSignatureAbsent { .. }),
        "Expected SignerSignatureAbsent for wrong signer MoveAuthenticator, got: {err:?}"
    );

    Ok(())
}

/// A sponsored TX where both the sender (AA) and the sponsor (AA) carry a
/// MoveAuthenticator must succeed(enable_move_authentication_for_sponsor =
/// true), but the sponsor authenticator fails.
#[sim_test]
async fn test_aa_sender_and_aa_sponsor_rejected_when_sponsor_aa_fails_with_enabled_move_auth_for_sponsor()
-> Result<(), anyhow::Error> {
    test_sponsor_aa_failure_is_rejected(false).await
}

#[sim_test]
async fn test_aa_sender_and_aa_sponsor_rejected_when_sponsor_aa_fails_pcool_flow()
-> Result<(), anyhow::Error> {
    test_sponsor_aa_failure_is_rejected(true).await
}

async fn test_sponsor_aa_failure_is_rejected(pcool: bool) -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(pcool);
    telemetry_subscribers::init_for_testing();

    // Build the test environment and create the sender AA.
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let sender_aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = sender_aa_ref.object_id.into();

    // Create a second AA that will act as the sponsor.
    let sponsor_aa_ref = test_env.create_extra_abstract_account().await?;
    let sponsor_addr: Address = sponsor_aa_ref.object_id.into();

    // Fund the sponsor AA so it can provide gas.
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor_addr)
        .await;

    // Build a simple sponsored PTB: sender = AA, sponsor = AA.
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, aa_sender, Some(sponsor_addr))
        .await?;
    let tx_digest = tx_data.digest().into_bytes();

    // Both sender and sponsor provide MoveAuthenticators.
    let sender_aa_sig = test_env.create_move_authenticator_for_free_access()?;
    // But the sponsor's signature is for ed25519 authentication, which does not
    // match the sponsor AA's actual free access authenticator.
    let sponsor_aa_sig =
        test_env.create_move_authenticator_for_ed25519_for_ref(sponsor_aa_ref, &tx_digest)?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_aa_sig, sponsor_aa_sig]);

    // The TX must be rejected: the sponsor's signature is incorrect.
    let err = test_env.admission_error(pcool, tx).await;

    assert!(
        matches!(&err, IotaError::MoveAuthenticatorExecutionFailure { .. }),
        "Expected MoveAuthenticatorExecutionFailure for wrong sponsor MoveAuthenticator, got: {err:?}"
    );

    Ok(())
}

// ------------------------------------------------------------------
// --- pre_consensus_sponsor_only_move_authentication flag tests  ---
// ------------------------------------------------------------------

/// With `pre_consensus_sponsor_only_move_authentication` enabled, only the
/// sponsor's MA runs pre-consensus for a sponsored TX. A sender MA signed over
/// the wrong digest is therefore accepted pre-consensus (the sponsor's
/// free-access MA passes) but fails post-consensus when the sender's MA is
/// finally executed and the signature doesn't match.
#[sim_test]
async fn test_sponsored_tx_sender_aa_fails_post_consensus_when_only_sponsor_runs_pre_consensus()
-> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    // Enable the flag so only the sponsor's MA runs pre-consensus.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_pre_consensus_sponsor_only_move_authentication_for_testing(true);
        config
    });

    // Sender is an AA with ED25519 authentication; sponsor is an AA with
    // free-access authentication.
    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let sender_aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = sender_aa_ref.object_id.into();

    let sponsor_aa_ref = test_env
        .create_extra_abstract_account_with(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let sponsor_addr: Address = sponsor_aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor_addr)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, aa_sender, Some(sponsor_addr))
        .await?;

    // Sender's MA is signed over the wrong digest — it will fail post-consensus.
    let wrong_digest = [0u8; 32];
    let sender_aa_sig = test_env.create_move_authenticator_for_ed25519(&wrong_digest)?;
    let sponsor_aa_sig =
        test_env.create_move_authenticator_for_free_access_for_ref(sponsor_aa_ref)?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_aa_sig, sponsor_aa_sig]);

    // Pre-consensus: only the sponsor's MA is executed (free-access → passes).
    // The validator must sign the TX, producing a certificate.
    let cert = test_env
        .test_cluster
        .create_certificate(tx, Some(client_ip))
        .await?;

    // Post-consensus: both MAs are executed → sender's ED25519 MA fails.
    let QuorumDriverResponse { effects_cert, .. } = test_env
        .test_cluster
        .authority_aggregator()
        .process_certificate(
            HandleCertificateRequestV1::new(cert).with_events(),
            Some(client_ip),
        )
        .await?;

    let summary = effects_cert.summary_for_debug();
    assert!(
        summary.status.is_failure(),
        "Expected TX to fail post-consensus due to the sender's MA failure"
    );
    let (error, _) = summary.status.unwrap_err();
    assert!(
        matches!(
            &error,
            ExecutionError::MoveAuthentication { error }
            if matches!(&**error, ExecutionError::MoveAbort { .. })
        ),
        "Expected a Move authentication error wrapping the failed ED25519 authentication's abort, got: {error:?}"
    );

    // Even though the TX failed, the sponsor must have paid gas. Verify that
    // computation was charged and that the correct gas object (the sponsor's coin)
    // was debited.
    assert!(
        summary.gas_cost_summary.computation_cost > 0,
        "Expected computation cost > 0: the sponsor must pay gas even for a post-consensus failure"
    );
    assert_eq!(
        effects_cert.data().gas_object().reference().object_id,
        sponsor_gas.object_id,
        "Expected the sponsor's gas coin to be used for the failed TX"
    );

    Ok(())
}

/// With `pre_consensus_sponsor_only_move_authentication` disabled, both the
/// sender's and the sponsor's MAs run pre-consensus. A sender MA signed over
/// the wrong digest is therefore rejected immediately, before consensus.
#[sim_test]
async fn test_sponsored_tx_sender_aa_rejected_pre_consensus_without_sponsor_only_flag()
-> Result<(), anyhow::Error> {
    test_sponsored_tx_sender_aa_is_rejected_without_sponsor_only_flag(false).await
}

#[sim_test]
async fn test_sponsored_tx_sender_aa_rejected_pcool_flow() -> Result<(), anyhow::Error> {
    test_sponsored_tx_sender_aa_is_rejected_without_sponsor_only_flag(true).await
}

async fn test_sponsored_tx_sender_aa_is_rejected_without_sponsor_only_flag(
    pcool: bool,
) -> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(pcool);
    telemetry_subscribers::init_for_testing();

    // Disable the flag so ALL MAs run pre-consensus.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_pre_consensus_sponsor_only_move_authentication_for_testing(false);
        config
    });

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let sender_aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = sender_aa_ref.object_id.into();

    let sponsor_aa_ref = test_env
        .create_extra_abstract_account_with(AA_AUTHENTICATE_FN_NAME_FREE_ACCESS)
        .await?;
    let sponsor_addr: Address = sponsor_aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor_addr)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, aa_sender, Some(sponsor_addr))
        .await?;

    let wrong_digest = [0u8; 32];
    let sender_aa_sig = test_env.create_move_authenticator_for_ed25519(&wrong_digest)?;
    let sponsor_aa_sig =
        test_env.create_move_authenticator_for_free_access_for_ref(sponsor_aa_ref)?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_aa_sig, sponsor_aa_sig]);

    // Both MAs are executed at admission → sender's MA fails → rejected
    // immediately.
    let err = test_env.admission_error(pcool, tx).await;

    assert!(
        matches!(&err, IotaError::MoveAuthenticatorExecutionFailure { .. }),
        "Expected MoveAuthenticatorExecutionFailure from the sender's MA, got: {err:?}"
    );

    Ok(())
}

/// With `pre_consensus_sponsor_only_move_authentication` enabled, the flag
/// only skips the sender's MA pre-consensus check for *sponsored* transactions.
/// For non-sponsored transactions, the sender's MA still runs pre-consensus, so
/// a bad sender MA is still rejected before consensus.
#[sim_test]
async fn test_non_sponsored_tx_sender_aa_rejected_pre_consensus_with_sponsor_only_flag()
-> Result<(), anyhow::Error> {
    let _pcool_guard = override_pcool_flow(false);
    telemetry_subscribers::init_for_testing();

    // Enable the flag; it must not affect non-sponsored transactions.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_pre_consensus_sponsor_only_move_authentication_for_testing(true);
        config
    });

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    // Non-sponsored TX — sender pays its own gas.
    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Sender's MA is signed over the wrong digest.
    let wrong_digest = [0u8; 32];
    let sender_aa_sig = test_env.create_move_authenticator_for_ed25519(&wrong_digest)?;
    let tx = TransactionEnvelope::from_user_sig_data(tx_data, vec![sender_aa_sig]);

    // Pre-consensus: non-sponsored TX → sender's MA always runs pre-consensus even
    // with the sponsor-only flag → sender's MA fails → rejected immediately.
    let err = test_env.handle_tx(tx).await.unwrap_err();

    assert!(
        matches!(&err, IotaError::MoveAuthenticatorExecutionFailure { .. }),
        "Expected MoveAuthenticatorExecutionFailure for non-sponsored TX, got: {err:?}"
    );

    Ok(())
}

// ---------------------------------------------------
// --- Built-in authenticator tests ------------------
// ---------------------------------------------------

/// Test that the built-in Ed25519 authenticator lets the account's owner key
/// authorize a transaction. The wallet's existing Ed25519 keypair is reused.
#[sim_test]
async fn test_builtin_ed25519_authenticator() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    let owner = test_env.owner.unwrap();
    let kp = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .get_key(&owner)?
        .as_keypair()?
        .clone();
    let pk = kp.public_key();

    test_env
        .setup_builtin_account(pk.scheme(), pk.as_ref().to_vec())
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    let sig = builtin_sig_for_keypair(&kp, &tx_data, aa_ref)?;
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));
    test_env.execute_and_check_tx_correctness(aa_tx).await
}

/// Test that the built-in authenticator charges the cost of an Ed25519
/// signature within `max_auth_gas`: an Ed25519 account is authenticated with
/// `max_auth_gas` buying exactly what its authentication costs, and with one
/// gas unit less runs out of gas inside the signature check.
#[sim_test]
async fn test_builtin_ed25519_authenticator_passes_at_max_auth_gas_and_fails_one_gas_unit_below()
-> Result<(), anyhow::Error> {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    const ED25519_COST_GAS_UNITS: u64 = 500;
    // The Ed25519 signature and 3 gas units for the rest of the
    // authentication, rounded up to a whole gas unit.
    const AUTH_GAS_UNITS: u64 = ED25519_COST_GAS_UNITS + 3;

    telemetry_subscribers::init_for_testing();
    // The protocol config is read again at each epoch, so a new
    // `max_auth_gas` takes effect from the next epoch.
    let max_auth_gas = Arc::new(AtomicU64::new(AUTH_GAS_UNITS * DEFAULT_VALIDATOR_GAS_PRICE));
    let _guard = ProtocolConfig::apply_overrides_for_testing({
        let max_auth_gas = max_auth_gas.clone();
        move |_, mut config| {
            config
                .set_public_key_verify_builtin_authenticator_signature_impl_ed25519_cost_for_testing(
                    // The cost is in internal gas units, a thousand to a gas unit.
                    ED25519_COST_GAS_UNITS * 1000,
                );
            config.set_max_auth_gas_for_testing(max_auth_gas.load(Ordering::SeqCst));
            config
        }
    });

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;
    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    assert_eq!(rgp, DEFAULT_VALIDATOR_GAS_PRICE);

    let owner = test_env.owner.unwrap();
    let key_pair = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .get_key(&owner)?
        .as_keypair()?
        .clone();
    test_env
        .setup_builtin_account(
            key_pair.public_key().scheme(),
            key_pair.public_key().as_ref().to_vec(),
        )
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let mut aa_txs = Vec::new();
    for _ in 0..2 {
        let aa_gas = test_env
            .test_cluster
            .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
            .await;
        let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
        let tx_data = test_env
            .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
            .await?;
        let sig = builtin_sig_for_keypair(&key_pair, &tx_data, aa_ref)?;
        aa_txs.push(TransactionEnvelope::new(SenderSignedTransaction::new(
            tx_data,
            vec![sig],
        )));
    }
    let [passing_tx, failing_tx] = <[_; 2]>::try_from(aa_txs).unwrap();

    // `execute_transaction` panics unless the transaction is executed.
    test_env.test_cluster.execute_transaction(passing_tx).await;

    let smaller_max_auth_gas = (AUTH_GAS_UNITS - 1) * rgp;
    max_auth_gas.store(smaller_max_auth_gas, Ordering::SeqCst);
    test_env.test_cluster.force_new_epoch().await;

    let err = test_env.admission_error(true, failing_tx).await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!("Expected MoveAuthenticatorExecutionFailure, got: {err:?}");
    };
    assert!(
        error.contains(&format!("ran out of max_auth_gas ({smaller_max_auth_gas})"))
            && error.contains("OUT_OF_GAS"),
        "Expected the authentication to run out of max_auth_gas ({smaller_max_auth_gas}), got: {error}"
    );
    assert!(
        error.contains(r#"name: Identifier("public_key")"#),
        "Expected the authentication to run out of gas in the `public_key` native, got: {error}"
    );
    Ok(())
}

/// Test that the built-in authenticator charges the cost of an Ed25519
/// signature from the protocol config.
#[sim_test]
async fn test_builtin_ed25519_authenticator_charges_the_signature_cost() -> Result<(), anyhow::Error>
{
    // Far more than the rest of the transaction costs, so a wrong charge
    // cannot go unnoticed.
    const ED25519_COST_GAS_UNITS: u64 = 500;

    telemetry_subscribers::init_for_testing();
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_public_key_verify_builtin_authenticator_signature_impl_ed25519_cost_for_testing(
            // The cost is in internal gas units, a thousand to a gas unit.
            ED25519_COST_GAS_UNITS * 1000,
        );
        // The computation cost is otherwise rounded up.
        config.set_gas_rounding_step_for_testing(1);
        config
    });

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    let owner = test_env.owner.unwrap();
    let key_pair = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .get_key(&owner)?
        .as_keypair()?
        .clone();
    test_env
        .setup_builtin_account(
            key_pair.public_key().scheme(),
            key_pair.public_key().as_ref().to_vec(),
        )
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    let sig = builtin_sig_for_keypair(&key_pair, &tx_data, aa_ref)?;
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));
    let effects = test_env.test_cluster.execute_transaction(aa_tx).await;

    // The rest of the transaction, authentication included, costs 132 gas
    // units.
    assert_eq!(
        effects.gas_cost_summary().computation_cost,
        (ED25519_COST_GAS_UNITS + 132) * rgp,
    );
    Ok(())
}

/// Test that the built-in authenticator charges a MultiSig signature for the
/// member signatures it carries, not for every member of its committee: a
/// 2-of-3 Ed25519 MultiSig signed by two members pays for two Ed25519
/// signatures.
#[sim_test]
async fn test_builtin_multisig_authenticator_charges_each_member_signature()
-> Result<(), anyhow::Error> {
    // Far more than the rest of the transaction costs, so the computation
    // cost tells how many signatures were charged.
    const ED25519_COST_GAS_UNITS: u64 = 500;

    telemetry_subscribers::init_for_testing();
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_public_key_verify_builtin_authenticator_signature_impl_ed25519_cost_for_testing(
            // The cost is in internal gas units, a thousand to a gas unit.
            ED25519_COST_GAS_UNITS * 1000,
        );
        // Room for a signature of each committee member.
        config
            .set_max_auth_gas_for_testing(4 * ED25519_COST_GAS_UNITS * DEFAULT_VALIDATOR_GAS_PRICE);
        // The computation cost is otherwise rounded up.
        config.set_gas_rounding_step_for_testing(1);
        config
    });

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    let keys =
        [80u8, 81, 82].map(|seed| Ed25519PrivateKey::random_with(StdRng::from_seed([seed; 32])));
    let committee = MultisigCommittee::new(
        keys.iter()
            .map(|key| MultisigMember::new(key.public_key(), 1))
            .collect(),
        2,
    )?;
    test_env
        .setup_builtin_account(SignatureScheme::Multisig, bcs::to_bytes(&committee)?)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    assert_eq!(rgp, DEFAULT_VALIDATOR_GAS_PRICE);
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    let signing_digest =
        IntentMessage::new(Intent::iota_transaction(), tx_data.clone()).signing_digest();
    let member_signatures = keys[..2]
        .iter()
        .map(|key| {
            let signature: SimpleSignature = key.sign(&signing_digest);
            signature.into()
        })
        .collect();
    let multisig = MultisigAggregatedSignature::new(member_signatures, committee)?;
    let wire_bytes = UserSignature::Multisig(multisig).to_bytes();
    let aa_tx = builtin_authenticated_tx(
        &tx_data,
        aa_ref,
        vec![CallArg::Pure(bcs::to_bytes(&wire_bytes)?)],
        vec![],
    );
    let effects = test_env.test_cluster.execute_transaction(aa_tx).await;

    // The rest of the transaction costs less than one signature.
    let computation_cost_gas_units = effects.gas_cost_summary().computation_cost / rgp;
    assert!(
        (2 * ED25519_COST_GAS_UNITS..3 * ED25519_COST_GAS_UNITS)
            .contains(&computation_cost_gas_units),
        "Expected the cost of two Ed25519 signatures and less than one more, got \
         {computation_cost_gas_units} gas units"
    );
    Ok(())
}

/// Test that a signature the built-in authenticator fails to decode pays only
/// the base cost and the cost per byte of the signature, and not the cost of a
/// signature of its scheme.
///
/// `max_auth_gas` is set below the cost of an Ed25519 signature, and the cost
/// per byte to a gas unit. A signature with the Ed25519 flag that does not
/// decode is then refused as invalid while its bytes fit in `max_auth_gas`,
/// and runs out of `max_auth_gas` in the signature check once they do not.
#[sim_test]
async fn test_builtin_authenticator_charges_an_undecodable_signature_only_per_byte()
-> Result<(), anyhow::Error> {
    const ED25519_COST_GAS_UNITS: u64 = 500;
    const MAX_AUTH_GAS_UNITS: u64 = 100;

    telemetry_subscribers::init_for_testing();
    let max_auth_gas = MAX_AUTH_GAS_UNITS * DEFAULT_VALIDATOR_GAS_PRICE;
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
        // The costs are in internal gas units, a thousand to a gas unit.
        config.set_public_key_verify_builtin_authenticator_signature_impl_ed25519_cost_for_testing(
            ED25519_COST_GAS_UNITS * 1000,
        );
        config
            .set_public_key_verify_builtin_authenticator_signature_impl_cost_per_byte_for_testing(
                1000,
            );
        config.set_max_auth_gas_for_testing(max_auth_gas);
        config
    });

    let (test_env, _, tx_data, aa_ref) = setup_builtin_ed25519_tx([83u8; 32]).await?;
    assert_eq!(
        test_env.test_cluster.get_reference_gas_price().await,
        DEFAULT_VALIDATOR_GAS_PRICE
    );
    // The Ed25519 flag followed by zeros: an Ed25519 signature has a fixed
    // length, which neither length below is.
    let undecodable_signature_tx = |len: usize| -> anyhow::Result<TransactionEnvelope> {
        let mut signature = vec![SignatureScheme::Ed25519.to_u8()];
        signature.resize(len, 0);
        Ok(builtin_authenticated_tx(
            &tx_data,
            aa_ref,
            vec![CallArg::Pure(bcs::to_bytes(&signature)?)],
            vec![],
        ))
    };

    let err = test_env
        .admission_error(true, undecodable_signature_tx(10)?)
        .await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!("Expected MoveAuthenticatorExecutionFailure, got: {err:?}");
    };
    assert_move_authentication_abort(
        error,
        BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str(),
        BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME.as_str(),
        INVALID_SIGNATURE_ERROR_CODE,
    );

    let err = test_env
        .admission_error(
            true,
            undecodable_signature_tx(2 * MAX_AUTH_GAS_UNITS as usize)?,
        )
        .await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!("Expected MoveAuthenticatorExecutionFailure, got: {err:?}");
    };
    assert!(
        error.contains(&format!("ran out of max_auth_gas ({max_auth_gas})"))
            && error.contains("OUT_OF_GAS")
            && error.contains(r#"name: Identifier("public_key")"#),
        "Expected the authentication to run out of max_auth_gas ({max_auth_gas}) in the \
         `public_key` native, got: {error}"
    );
    Ok(())
}

/// Test that the built-in Secp256k1 authenticator lets a fresh Secp256k1
/// keypair authorize a transaction.
#[sim_test]
async fn test_builtin_secp256k1_authenticator() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    let kp = SimpleKeypair::from(Secp256k1PrivateKey::random_with(StdRng::from_seed(
        [1u8; 32],
    )));
    let pk = kp.public_key();

    test_env
        .setup_builtin_account(pk.scheme(), pk.as_ref().to_vec())
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    let sig = builtin_sig_for_keypair(&kp, &tx_data, aa_ref)?;
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));
    test_env.execute_and_check_tx_correctness(aa_tx).await
}

/// Test that the built-in Secp256r1 authenticator lets a fresh Secp256r1
/// keypair authorize a transaction.
#[sim_test]
async fn test_builtin_secp256r1_authenticator() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    let kp = SimpleKeypair::from(Secp256r1PrivateKey::random_with(StdRng::from_seed(
        [2u8; 32],
    )));
    let pk = kp.public_key();

    test_env
        .setup_builtin_account(pk.scheme(), pk.as_ref().to_vec())
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    let sig = builtin_sig_for_keypair(&kp, &tx_data, aa_ref)?;
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));
    test_env.execute_and_check_tx_correctness(aa_tx).await
}

/// Test that the built-in MultiSig authenticator accepts a multisig that meets
/// the threshold (2-of-2 Ed25519 keys).
#[sim_test]
async fn test_builtin_multisig_authenticator() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    // Build a 2-of-2 multisig key.
    let kp1 = Ed25519PrivateKey::random_with(StdRng::from_seed([3u8; 32]));
    let kp2 = Ed25519PrivateKey::random_with(StdRng::from_seed([4u8; 32]));
    let multisig_pk = MultisigCommittee::new(
        vec![
            MultisigMember::new(kp1.public_key(), 1),
            MultisigMember::new(kp2.public_key(), 1),
        ],
        2,
    )?;

    test_env
        .setup_builtin_account(SignatureScheme::Multisig, bcs::to_bytes(&multisig_pk)?)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Sign with both keys and combine into a MultiSig.
    let intent_msg = IntentMessage::new(Intent::iota_transaction(), tx_data.clone());
    let msg = intent_msg.signing_digest();
    let sig1: SimpleSignature = kp1.sign(&msg);
    let sig2: SimpleSignature = kp2.sign(&msg);
    let multisig = MultisigAggregatedSignature::new(vec![sig1.into(), sig2.into()], multisig_pk)?;
    let wire_bytes = UserSignature::Multisig(multisig).to_bytes();

    let object_arg = SharedObjectReference::new(aa_ref.object_id, aa_ref.version, false);
    let auth_sig = UserSignature::MoveAuthenticator(
        MoveAuthenticatorV1::new(
            vec![CallArg::Pure(bcs::to_bytes(&wire_bytes)?)],
            vec![],
            object_arg,
        )
        .into(),
    );
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![auth_sig]));
    test_env.execute_and_check_tx_correctness(aa_tx).await
}

/// Test that the built-in Passkey authenticator accepts a WebAuthn credential
/// signature over the transaction intent message.
#[sim_test]
async fn test_builtin_passkey_authenticator() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    // Set up a mock WebAuthn authenticator and register a passkey credential.
    let store: Option<Passkey> = None;
    let my_authenticator = PasskeyClient::new(Aaguid::new_empty(), store, AlwaysApprove);
    let mut my_client = WebAuthnClient::new(my_authenticator);
    let origin = Url::parse("https://www.iota.org").unwrap();

    let creation_opts = CredentialCreationOptions {
        public_key: PublicKeyCredentialCreationOptions {
            rp: PublicKeyCredentialRpEntity {
                id: None,
                name: origin.domain().unwrap().into(),
            },
            user: PublicKeyCredentialUserEntity {
                id: random_vec(32).into(),
                display_name: "Test".into(),
                name: "test@iota.org".into(),
            },
            challenge: random_vec(32).into(),
            pub_key_cred_params: vec![PublicKeyCredentialParameters {
                ty: PublicKeyCredentialType::PublicKey,
                alg: coset::iana::Algorithm::ES256,
            }],
            timeout: None,
            exclude_credentials: None,
            authenticator_selection: None,
            hints: None,
            attestation: AttestationConveyancePreference::None,
            attestation_formats: None,
            extensions: None,
        },
    };
    let credential = my_client
        .register(&origin, creation_opts, None)
        .await
        .expect("passkey registration failed");

    // Derive the compressed Secp256r1 public key from the DER-encoded WebAuthn key.
    let verifying_key = p256::ecdsa::VerifyingKey::from_public_key_der(
        credential.response.public_key.unwrap().as_slice(),
    )?;
    let ep = verifying_key.to_encoded_point(false);
    let prefix = if ep.y().unwrap()[31] % 2 == 0 {
        0x02
    } else {
        0x03
    };
    let mut pk_bytes = vec![prefix];
    pk_bytes.extend_from_slice(ep.x().unwrap());

    test_env
        .setup_builtin_account(SignatureScheme::PasskeyAuthenticator, pk_bytes.clone())
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // The passkey challenge is the blake2b hash of bcs(IntentMessage(tx_data)).
    let intent_msg = IntentMessage::new(Intent::iota_transaction(), tx_data.clone());
    let passkey_challenge: Bytes = intent_msg.signing_digest().to_vec().into();

    let auth_request = CredentialRequestOptions {
        public_key: PublicKeyCredentialRequestOptions {
            challenge: passkey_challenge,
            timeout: None,
            rp_id: Some(origin.domain().unwrap().into()),
            allow_credentials: None,
            user_verification: UserVerificationRequirement::default(),
            attestation: Default::default(),
            attestation_formats: None,
            extensions: None,
            hints: None,
        },
    };
    let auth_cred = my_client
        .authenticate(&origin, auth_request, None)
        .await
        .expect("passkey authentication failed");

    // Build the Secp256r1 signature in wire format (flag || sig || pk).
    let sig_der = auth_cred.response.signature.as_slice();
    let sig = p256::ecdsa::Signature::from_der(sig_der)?;
    let sig_bytes = sig.normalize_s().unwrap_or(sig).to_bytes();
    let mut user_sig_bytes = vec![SignatureScheme::Secp256r1.to_u8()];
    user_sig_bytes.extend_from_slice(&sig_bytes);
    user_sig_bytes.extend_from_slice(&pk_bytes);

    let passkey_auth = PasskeyAuthenticator::new(
        auth_cred.response.authenticator_data.as_slice().to_vec(),
        String::from_utf8_lossy(auth_cred.response.client_data_json.as_slice()).into(),
        SimpleSignature::from_bytes(&user_sig_bytes)?,
    )?;
    let wire_bytes = UserSignature::PasskeyAuthenticator(passkey_auth).to_bytes();

    let object_arg = SharedObjectReference::new(aa_ref.object_id, aa_ref.version, false);
    let auth_sig = UserSignature::MoveAuthenticator(
        MoveAuthenticatorV1::new(
            vec![CallArg::Pure(bcs::to_bytes(&wire_bytes)?)],
            vec![],
            object_arg,
        )
        .into(),
    );
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![auth_sig]));
    test_env.execute_and_check_tx_correctness(aa_tx).await
}

// ---------------------------------------------------
// --- Built-in authenticator failure tests ----------
// ---------------------------------------------------

/// Test that the built-in Ed25519 authenticator rejects a transaction signed
/// by a key that does not match the account's registered public key.
#[sim_test]
async fn test_builtin_ed25519_authenticator_wrong_key() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    // Register the account with kp1.
    let kp1 = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [10u8; 32],
    )));
    test_env
        .setup_builtin_account(
            kp1.public_key().scheme(),
            kp1.public_key().as_ref().to_vec(),
        )
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Sign with kp2 (a different, unrelated Ed25519 key).
    let kp2 = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [11u8; 32],
    )));
    let sig = builtin_sig_for_keypair(&kp2, &tx_data, aa_ref)?;
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));

    let err = test_env.admission_error(true, aa_tx).await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!("Expected MoveAuthenticatorExecutionFailure for wrong Ed25519 key, got: {err:?}");
    };
    assert_move_authentication_abort(
        error,
        BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str(),
        BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME.as_str(),
        INVALID_SIGNATURE_ERROR_CODE,
    );
    Ok(())
}

/// Test that the built-in Secp256k1 authenticator rejects a transaction signed
/// by a key that does not match the account's registered public key.
#[sim_test]
async fn test_builtin_secp256k1_authenticator_wrong_key() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    // Register the account with kp1.
    let kp1 = SimpleKeypair::from(Secp256k1PrivateKey::random_with(StdRng::from_seed(
        [20u8; 32],
    )));
    test_env
        .setup_builtin_account(
            kp1.public_key().scheme(),
            kp1.public_key().as_ref().to_vec(),
        )
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Sign with kp2 (a different, unrelated Secp256k1 key).
    let kp2 = SimpleKeypair::from(Secp256k1PrivateKey::random_with(StdRng::from_seed(
        [21u8; 32],
    )));
    let sig = builtin_sig_for_keypair(&kp2, &tx_data, aa_ref)?;
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));

    let err = test_env.admission_error(true, aa_tx).await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!("Expected MoveAuthenticatorExecutionFailure for wrong Secp256k1 key, got: {err:?}");
    };
    assert_move_authentication_abort(
        error,
        BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str(),
        BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME.as_str(),
        INVALID_SIGNATURE_ERROR_CODE,
    );
    Ok(())
}

/// Test that the built-in Secp256r1 authenticator rejects a transaction signed
/// by a key that does not match the account's registered public key.
#[sim_test]
async fn test_builtin_secp256r1_authenticator_wrong_key() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    // Register the account with kp1.
    let kp1 = SimpleKeypair::from(Secp256r1PrivateKey::random_with(StdRng::from_seed(
        [30u8; 32],
    )));
    test_env
        .setup_builtin_account(
            kp1.public_key().scheme(),
            kp1.public_key().as_ref().to_vec(),
        )
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Sign with kp2 (a different, unrelated Secp256r1 key).
    let kp2 = SimpleKeypair::from(Secp256r1PrivateKey::random_with(StdRng::from_seed(
        [31u8; 32],
    )));
    let sig = builtin_sig_for_keypair(&kp2, &tx_data, aa_ref)?;
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));

    let err = test_env.admission_error(true, aa_tx).await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!("Expected MoveAuthenticatorExecutionFailure for wrong Secp256r1 key, got: {err:?}");
    };
    assert_move_authentication_abort(
        error,
        BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str(),
        BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME.as_str(),
        INVALID_SIGNATURE_ERROR_CODE,
    );
    Ok(())
}

/// Test that the built-in MultiSig authenticator rejects a transaction when the
/// combined signature weight does not meet the required threshold (1 of 2 sigs
/// provided for a 2-of-2 scheme).
#[sim_test]
async fn test_builtin_multisig_authenticator_threshold_not_met() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    // Build a 2-of-2 multisig key.
    let kp1 = Ed25519PrivateKey::random_with(StdRng::from_seed([40u8; 32]));
    let kp2 = Ed25519PrivateKey::random_with(StdRng::from_seed([41u8; 32]));
    let multisig_pk = MultisigCommittee::new(
        vec![
            MultisigMember::new(kp1.public_key(), 1),
            MultisigMember::new(kp2.public_key(), 1),
        ],
        2,
    )?;

    test_env
        .setup_builtin_account(SignatureScheme::Multisig, bcs::to_bytes(&multisig_pk)?)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Only provide kp1's signature — weight 1 is below the required threshold of 2.
    let intent_msg = IntentMessage::new(Intent::iota_transaction(), tx_data.clone());
    let msg = intent_msg.signing_digest();
    let sig1: SimpleSignature = kp1.sign(&msg);
    let multisig = MultisigAggregatedSignature::new(vec![sig1.into()], multisig_pk)?;
    let wire_bytes = UserSignature::Multisig(multisig).to_bytes();

    let object_arg = SharedObjectReference::new(aa_ref.object_id, aa_ref.version, false);
    let auth_sig = UserSignature::MoveAuthenticator(
        MoveAuthenticatorV1::new(
            vec![CallArg::Pure(bcs::to_bytes(&wire_bytes)?)],
            vec![],
            object_arg,
        )
        .into(),
    );
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![auth_sig]));

    let err = test_env.admission_error(true, aa_tx).await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!(
            "Expected MoveAuthenticatorExecutionFailure for insufficient MultiSig weight, got: \
             {err:?}"
        );
    };
    assert_move_authentication_abort(
        error,
        BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str(),
        BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME.as_str(),
        INVALID_SIGNATURE_ERROR_CODE,
    );
    Ok(())
}

/// Test that the built-in Passkey authenticator rejects a transaction signed by
/// a WebAuthn credential whose public key does not match the one registered in
/// the account.
#[sim_test]
async fn test_builtin_passkey_authenticator_wrong_key() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    let origin = Url::parse("https://www.iota.org").unwrap();

    let make_credential_creation_opts = || CredentialCreationOptions {
        public_key: PublicKeyCredentialCreationOptions {
            rp: PublicKeyCredentialRpEntity {
                id: None,
                name: origin.domain().unwrap().into(),
            },
            user: PublicKeyCredentialUserEntity {
                id: random_vec(32).into(),
                display_name: "Test".into(),
                name: "test@iota.org".into(),
            },
            challenge: random_vec(32).into(),
            pub_key_cred_params: vec![PublicKeyCredentialParameters {
                ty: PublicKeyCredentialType::PublicKey,
                alg: coset::iana::Algorithm::ES256,
            }],
            timeout: None,
            exclude_credentials: None,
            authenticator_selection: None,
            hints: None,
            attestation: AttestationConveyancePreference::None,
            attestation_formats: None,
            extensions: None,
        },
    };

    // Register credential A — this key will be stored in the account.
    let store_a: Option<Passkey> = None;
    let authenticator_a = PasskeyClient::new(Aaguid::new_empty(), store_a, AlwaysApprove);
    let mut client_a = WebAuthnClient::new(authenticator_a);
    let credential_a = client_a
        .register(&origin, make_credential_creation_opts(), None)
        .await
        .expect("passkey A registration failed");

    let verifying_key_a = p256::ecdsa::VerifyingKey::from_public_key_der(
        credential_a.response.public_key.unwrap().as_slice(),
    )?;
    let ep_a = verifying_key_a.to_encoded_point(false);
    let prefix_a = if ep_a.y().unwrap()[31] % 2 == 0 {
        0x02
    } else {
        0x03
    };
    let mut pk_bytes_a = vec![prefix_a];
    pk_bytes_a.extend_from_slice(ep_a.x().unwrap());

    test_env
        .setup_builtin_account(SignatureScheme::PasskeyAuthenticator, pk_bytes_a)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Register credential B (a completely different passkey).
    let store_b: Option<Passkey> = None;
    let authenticator_b = PasskeyClient::new(Aaguid::new_empty(), store_b, AlwaysApprove);
    let mut client_b = WebAuthnClient::new(authenticator_b);
    let credential_b = client_b
        .register(&origin, make_credential_creation_opts(), None)
        .await
        .expect("passkey B registration failed");

    // Authenticate with credential B using the correct transaction challenge.
    let intent_msg = IntentMessage::new(Intent::iota_transaction(), tx_data.clone());
    let passkey_challenge: Bytes = intent_msg.signing_digest().to_vec().into();

    let auth_request = CredentialRequestOptions {
        public_key: PublicKeyCredentialRequestOptions {
            challenge: passkey_challenge,
            timeout: None,
            rp_id: Some(origin.domain().unwrap().into()),
            allow_credentials: None,
            user_verification: UserVerificationRequirement::default(),
            attestation: Default::default(),
            attestation_formats: None,
            extensions: None,
            hints: None,
        },
    };
    let auth_cred_b = client_b
        .authenticate(&origin, auth_request, None)
        .await
        .expect("passkey B authentication failed");

    // Derive credential B's compressed Secp256r1 public key.
    let verifying_key_b = p256::ecdsa::VerifyingKey::from_public_key_der(
        credential_b.response.public_key.unwrap().as_slice(),
    )?;
    let ep_b = verifying_key_b.to_encoded_point(false);
    let prefix_b = if ep_b.y().unwrap()[31] % 2 == 0 {
        0x02
    } else {
        0x03
    };
    let mut pk_bytes_b = vec![prefix_b];
    pk_bytes_b.extend_from_slice(ep_b.x().unwrap());

    // Build the Secp256r1 signature in wire format using credential B's key.
    let sig_der = auth_cred_b.response.signature.as_slice();
    let sig = p256::ecdsa::Signature::from_der(sig_der)?;
    let sig_bytes = sig.normalize_s().unwrap_or(sig).to_bytes();
    let mut user_sig_bytes = vec![SignatureScheme::Secp256r1.to_u8()];
    user_sig_bytes.extend_from_slice(&sig_bytes);
    user_sig_bytes.extend_from_slice(&pk_bytes_b);

    let passkey_auth = PasskeyAuthenticator::new(
        auth_cred_b.response.authenticator_data.as_slice().to_vec(),
        String::from_utf8_lossy(auth_cred_b.response.client_data_json.as_slice()).into(),
        SimpleSignature::from_bytes(&user_sig_bytes)?,
    )?;
    let wire_bytes = UserSignature::PasskeyAuthenticator(passkey_auth).to_bytes();

    let object_arg = SharedObjectReference::new(aa_ref.object_id, aa_ref.version, false);
    let auth_sig = UserSignature::MoveAuthenticator(
        MoveAuthenticatorV1::new(
            vec![CallArg::Pure(bcs::to_bytes(&wire_bytes)?)],
            vec![],
            object_arg,
        )
        .into(),
    );
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![auth_sig]));

    let err = test_env.admission_error(true, aa_tx).await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!(
            "Expected MoveAuthenticatorExecutionFailure for wrong Passkey credential, got: {err:?}"
        );
    };
    assert_move_authentication_abort(
        error,
        BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str(),
        BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME.as_str(),
        INVALID_SIGNATURE_ERROR_CODE,
    );
    Ok(())
}

/// Test that the built-in authenticator rejects a transaction signed with a
/// Secp256k1 key for an account whose attached public key is Ed25519: the
/// submitted signature's scheme does not match the attached key's scheme.
#[sim_test]
async fn test_builtin_ed25519_authenticator_signature_scheme_mismatch() -> Result<(), anyhow::Error>
{
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    let owner = test_env.owner.unwrap();
    let ed25519_kp = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .get_key(&owner)?
        .as_keypair()?
        .clone();
    let pk = ed25519_kp.public_key();

    test_env
        .setup_builtin_account(pk.scheme(), pk.as_ref().to_vec())
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Sign with a Secp256k1 key — wrong scheme for the attached Ed25519 key.
    let secp256k1_kp = SimpleKeypair::from(Secp256k1PrivateKey::random_with(StdRng::from_seed(
        [50u8; 32],
    )));
    let sig = builtin_sig_for_keypair(&secp256k1_kp, &tx_data, aa_ref)?;
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));

    let err = test_env.admission_error(true, aa_tx).await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!(
            "Expected MoveAuthenticatorExecutionFailure for Secp256k1 sig on Ed25519 account, \
             got: {err:?}"
        );
    };
    assert_move_authentication_abort(
        error,
        BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str(),
        BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME.as_str(),
        INVALID_SIGNATURE_ERROR_CODE,
    );
    Ok(())
}

/// Test that supplying a built-in-format signature to an account backed by a
/// custom Ed25519 authenticator is rejected.
///
/// The custom `authenticate_ed25519` expects its `signature` arg to be a
/// hex-encoded 64-byte value (it calls `iota::hex::decode` on it).
/// `builtin_sig_for_keypair` instead produces flag-prefixed wire bytes
/// (`0x00 | 64_sig_bytes | 32_pk_bytes`) which are not valid hex, so the
/// Move authenticator aborts.
#[sim_test]
async fn test_builtin_sig_rejected_by_custom_ed25519_authenticator() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::new().await;
    test_env
        .setup_abstract_account(AA_AUTHENTICATE_FN_NAME_ED25519)
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;

    // Use the owner keypair (the one registered in the account) but wrap it in
    // the builtin wire format — incompatible with the custom authenticator.
    let owner = test_env.owner.unwrap();
    let kp = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .get_key(&owner)?
        .as_keypair()?
        .clone();
    let sig = builtin_sig_for_keypair(&kp, &tx_data, aa_ref)?;
    let aa_tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));

    let err = test_env.admission_error(true, aa_tx).await;
    let IotaError::MoveAuthenticatorExecutionFailure { error } = &err else {
        panic!(
            "Expected MoveAuthenticatorExecutionFailure when a builtin-format signature is used \
             with a custom authenticator, got: {err:?}"
        );
    };
    // The custom authenticator calls `iota::hex::decode` on the raw wire bytes.
    // The wire format is 97 bytes (odd), so `hex::decode` aborts immediately with
    // `EInvalidHexLength` (code 0) before any signature verification is attempted.
    assert_move_authentication_abort(error, "hex", "decode", 0);
    Ok(())
}

/// Test that the built-in authenticator rejects a `MoveAuthenticator` that
/// carries a type argument, even with a valid signature: the built-in function
/// takes the account type as its only type argument.
#[sim_test]
async fn test_builtin_authenticator_rejects_type_argument() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let (test_env, kp, tx_data, aa_ref) = setup_builtin_ed25519_tx([70u8; 32]).await?;
    let validator = test_env.test_cluster.get_validator_pubkeys()[0];
    let signature = builtin_signature_arg(&kp, &tx_data)?;

    let err = test_env
        .test_cluster
        .submit_tx_expecting_rejection(
            &validator,
            builtin_authenticated_tx(&tx_data, aa_ref, vec![signature.clone()], vec![TypeTag::U8]),
        )
        .await;
    assert_move_authentication_failure(&err, "NUMBER_OF_TYPE_ARGUMENTS_MISMATCH");

    // The same authenticator without the type argument is accepted.
    test_env
        .execute_and_check_tx_correctness(builtin_authenticated_tx(
            &tx_data,
            aa_ref,
            vec![signature],
            vec![],
        ))
        .await
}

/// Test that the built-in authenticator rejects malformed signature arguments:
/// none, one too many, bytes that are not a BCS `vector<u8>`, and an object in
/// place of the signature bytes.
#[sim_test]
async fn test_builtin_authenticator_rejects_malformed_signature_argument()
-> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let (test_env, kp, tx_data, aa_ref) = setup_builtin_ed25519_tx([71u8; 32]).await?;
    let validator = test_env.test_cluster.get_validator_pubkeys()[0];
    let signature = builtin_signature_arg(&kp, &tx_data)?;

    for (call_args, expected) in [
        (vec![], "Arity mismatch"),
        (vec![signature.clone(), signature.clone()], "Arity mismatch"),
        (
            vec![CallArg::Pure(vec![])],
            "Invalid command argument at 1. The argument cannot be deserialized",
        ),
        (
            vec![CallArg::CLOCK_IMMUTABLE],
            "Invalid command argument at 1",
        ),
    ] {
        let err = test_env
            .test_cluster
            .submit_tx_expecting_rejection(
                &validator,
                builtin_authenticated_tx(&tx_data, aa_ref, call_args, vec![]),
            )
            .await;
        assert_move_authentication_failure(&err, expected);
    }

    // The same transaction with a well-formed signature argument is accepted.
    test_env
        .execute_and_check_tx_correctness(builtin_authenticated_tx(
            &tx_data,
            aa_ref,
            vec![signature],
            vec![],
        ))
        .await
}

/// Test that a built-in account cannot be created when
/// `enable_builtin_move_authenticators` is disabled in the protocol config.
/// Ed25519 is used as a representative scheme.
///
/// `builtin_authenticator_function_ref_v1` calls
/// `check_builtin_authenticators_enabled()` and aborts with
/// `EBuiltinAuthenticatorsNotEnabled` (code 0) before an
/// `AuthenticatorFunctionRefV1` is ever produced, so the account creation
/// transaction itself fails — it never reaches the authentication step.
///
/// Simulator only: the protocol config override reaches the validators only
/// there.
#[cfg(msim)]
#[sim_test]
async fn test_builtin_move_gate_blocks_account_creation() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_builtin_move_authenticators_for_testing(false);
        config
    });

    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    let owner = test_env.owner.unwrap();
    let kp = test_env
        .test_cluster
        .wallet
        .config()
        .keystore()
        .get_key(&owner)?
        .as_keypair()?
        .clone();
    let pk = kp.public_key();

    // With the feature disabled, `builtin_authenticator_function_ref_v1` aborts
    // with EBuiltinAuthenticatorsNotEnabled (code 0) inside account creation.
    let transaction = test_env
        .craft_create_builtin_account(pk.scheme(), pk.as_ref())
        .await?;
    let (effects, _) = test_env
        .test_cluster
        .execute_transaction_return_raw_effects(transaction)
        .await?;

    let status = effects.into_status();
    assert!(
        status.is_failure(),
        "Expected account creation to fail when built-in authenticators are disabled, \
         got: {status:?}"
    );
    assert!(
        matches!(
            status.unwrap_err().0,
            ExecutionError::MoveAbort{location: MoveLocation { module, .. }, code: abort_code}
            if module.as_str() == BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str()
                && ErrorBitset::from_u64(abort_code).unwrap().error_code() == Some(0)
        ),
        "Expected MoveAbort in builtin_authenticator_functions with code 0 \
         (EBuiltinAuthenticatorsNotEnabled)"
    );

    Ok(())
}

// ---------------------------------------------------
// --- SmartAccount tests ----------------------------
// ---------------------------------------------------

/// A `SmartAccount` created by `smart_account_builtin_authenticator::builder_v1` and
/// `smart_account::build_v1` sends a transaction authorized by its key under
/// the P-COOL flow.
#[sim_test]
async fn test_smart_account_sends_a_transaction() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let test_env = TestEnvironment::new().await;
    assert_pcool_flow_on(&test_env.test_cluster);
    let kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [20u8; 32],
    )));
    let account = test_env.create_builtin_smart_account(&kp).await?;

    let (tx_data, _) = test_env.smart_account_transfer(account).await?;
    let sig = builtin_sig_for_keypair(&kp, &tx_data, account)?;
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::new(SenderSignedTransaction::new(
            tx_data,
            vec![sig],
        )))
        .await
}

/// Under the P-COOL flow, every validator refuses a transaction of a
/// `SmartAccount` signed by a key other than the account's when it is
/// submitted, so it never executes and nobody pays for it.
#[sim_test]
async fn test_smart_account_wrong_key_refused_at_submission() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let test_env = TestEnvironment::new().await;
    assert_pcool_flow_on(&test_env.test_cluster);
    let kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [21u8; 32],
    )));
    let account = test_env.create_builtin_smart_account(&kp).await?;

    let (tx_data, gas) = test_env.smart_account_transfer(account).await?;
    let other_kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [22u8; 32],
    )));
    let sig = builtin_sig_for_keypair(&other_kp, &tx_data, account)?;
    let tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));
    assert_refused_for_an_invalid_builtin_signature(&test_env.test_cluster, tx, gas).await
}

/// A sponsored transaction whose sender is a `SmartAccount` and whose sponsor
/// is a key account executes under the P-COOL flow.
#[sim_test]
async fn test_smart_account_sends_a_sponsored_transaction() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let test_env = TestEnvironment::new().await;
    assert_pcool_flow_on(&test_env.test_cluster);
    let kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [23u8; 32],
    )));
    let account = test_env.create_builtin_smart_account(&kp).await?;
    let sender: Address = account.object_id.into();
    let sponsor = test_env.test_cluster.get_address_0();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor)
        .await;
    let coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(1_000_000), sender)
        .await;
    let pt = test_env.craft_object_transfer(coin, Address::random())?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, sender, Some(sponsor))
        .await?;

    let sender_sig = builtin_sig_for_keypair(&kp, &tx_data, account)?;
    let sponsor_sig = UserSignature::Simple(
        test_env
            .test_cluster
            .wallet
            .config()
            .keystore()
            .sign_secure(&sponsor, &tx_data, Intent::iota_transaction())?,
    );
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data,
            vec![sender_sig, sponsor_sig],
        ))
        .await
}

/// A sponsored transaction whose sender is a key account and whose sponsor is
/// a `SmartAccount` executes under the P-COOL flow.
#[sim_test]
async fn test_smart_account_sponsors_a_transaction() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let test_env = TestEnvironment::new().await;
    assert_pcool_flow_on(&test_env.test_cluster);
    let kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [24u8; 32],
    )));
    let account = test_env.create_builtin_smart_account(&kp).await?;
    let sponsor: Address = account.object_id.into();
    let sender = test_env.test_cluster.get_address_0();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let sponsor_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sponsor)
        .await;
    let coin = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(1_000_000), sender)
        .await;
    let pt = test_env.craft_object_transfer(coin, Address::random())?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, sponsor_gas, sender, Some(sponsor))
        .await?;

    let sender_sig = UserSignature::Simple(
        test_env
            .test_cluster
            .wallet
            .config()
            .keystore()
            .sign_secure(&sender, &tx_data, Intent::iota_transaction())?,
    );
    let sponsor_sig = builtin_sig_for_keypair(&kp, &tx_data, account)?;
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::from_user_sig_data(
            tx_data,
            vec![sender_sig, sponsor_sig],
        ))
        .await
}

/// After `smart_account_builtin_authenticator::rotate_public_key`, the new key
/// authorizes the account's transactions and the old key is refused when a
/// transaction is submitted.
#[sim_test]
async fn test_smart_account_key_rotation() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let test_env = TestEnvironment::new().await;
    assert_pcool_flow_on(&test_env.test_cluster);
    let old_kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [25u8; 32],
    )));
    let new_kp = SimpleKeypair::from(Secp256k1PrivateKey::random_with(StdRng::from_seed(
        [26u8; 32],
    )));
    let account = test_env.create_builtin_smart_account(&old_kp).await?;
    let sender: Address = account.object_id.into();
    wait_for_smart_accounts_by_key(
        &test_env.test_cluster,
        &old_kp.public_key(),
        &[account.object_id],
    )
    .await;

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sender)
        .await;
    let tx_data = test_env
        .craft_smart_account_public_key_rotation(account, &new_kp, gas)
        .await?;
    let sig = builtin_sig_for_keypair(&old_kp, &tx_data, account)?;
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::new(SenderSignedTransaction::new(
            tx_data,
            vec![sig],
        )))
        .await?;
    wait_for_smart_accounts_by_key(
        &test_env.test_cluster,
        &new_kp.public_key(),
        &[account.object_id],
    )
    .await;
    wait_for_smart_accounts_by_key(&test_env.test_cluster, &old_kp.public_key(), &[]).await;

    let (tx_data, _) = test_env.smart_account_transfer(account).await?;
    let sig = builtin_sig_for_keypair(&new_kp, &tx_data, account)?;
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::new(SenderSignedTransaction::new(
            tx_data,
            vec![sig],
        )))
        .await?;

    let (tx_data, gas) = test_env.smart_account_transfer(account).await?;
    let sig = builtin_sig_for_keypair(&old_kp, &tx_data, account)?;
    let tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));
    assert_refused_for_an_invalid_builtin_signature(&test_env.test_cluster, tx, gas).await
}

/// How a scenario takes the old key away from a `SmartAccount`.
#[cfg(msim)]
#[derive(Clone, Copy, Debug)]
enum Rotation {
    /// `smart_account_builtin_authenticator::rotate_public_key` replaces the
    /// key. At execution, the built-in authenticator refuses the old key's
    /// signature.
    PublicKey,
    /// `rotate_to_custom_authenticator_v1` sets the free-access authenticator
    /// and deletes the key field. At execution, the free-access authenticator
    /// takes no argument, so the signature the transaction carries for the
    /// built-in one fails it with `ArityMismatch`.
    CustomAuthenticator,
}

/// A transaction signed with a `SmartAccount`'s old key, as
/// [`craft_smart_account_gas_transfer()`] crafts it.
#[cfg(msim)]
#[derive(Clone, Copy, Debug)]
struct StaleTransaction {
    /// The gas coin that pays, by its index among the run's gas coins.
    gas_coin: usize,
    /// The gas price, as a multiple of the reference gas price.
    gas_price_factor: u64,
    /// How many `LargeObject`s, of about 240,000 bytes each, the transaction
    /// takes as inputs it does not use.
    large_inputs: usize,
}

#[cfg(msim)]
impl StaleTransaction {
    /// Paid by the gas coin `gas_coin` at the reference gas price, with no
    /// large inputs.
    fn paid_by(gas_coin: usize) -> Self {
        Self {
            gas_coin,
            gas_price_factor: 1,
            large_inputs: 0,
        }
    }
}

/// What became of a [`StaleTransaction`].
#[cfg(msim)]
#[derive(Debug)]
enum StaleOutcome {
    /// It executed, with these effects on the fullnode.
    Executed(TransactionEffects),
    /// It never executed. The last status the validator it was submitted to
    /// gave for it.
    NotExecuted(iota_types::messages_grpc::TxStatusUpdate),
}

/// What [`run_stale_smart_account_transactions()`] and
/// [`run_stale_smart_account_transactions_recorded_at_the_old_version()`]
/// leave to check.
#[cfg(msim)]
struct StaleRun {
    test_env: TestEnvironment,
    /// The validator the transactions were submitted to.
    validator: AuthorityName,
    rgp: u64,
    /// Each transaction's digest and outcome, in the order they were given.
    outcomes: Vec<(iota_sdk_types::TransactionDigest, StaleOutcome)>,
    /// The protocol config overrides the cluster was built with. Declared
    /// after `test_env`, so they stay in force until the cluster is dropped.
    _protocol_overrides: test_cluster::ProtocolEnvOverride,
}

#[cfg(msim)]
impl StaleRun {
    /// The digest and effects of transaction `index`. Panics unless it
    /// executed.
    fn executed(&self, index: usize) -> (&iota_sdk_types::TransactionDigest, &TransactionEffects) {
        match &self.outcomes[index] {
            (digest, StaleOutcome::Executed(effects)) => (digest, effects),
            (digest, outcome) => {
                panic!("transaction {index} ({digest}) must execute, got {outcome:?}")
            }
        }
    }

    /// Asserts that transaction `index` executed, failed authentication as a
    /// transaction signed with the old key fails after `rotation`, and charged
    /// the account `units` computation units, the judge's re-run included, at
    /// a gas price of `gas_price_factor` times the reference gas price, of
    /// which only the part at the reference gas price is burned. Also asserts
    /// that the validator built the checkpoint holding it, and that its
    /// attestation is recorded as `ValidAfterRerun`.
    async fn assert_account_charged(
        &self,
        index: usize,
        rotation: Rotation,
        gas_price_factor: u64,
        units: u64,
    ) {
        let (digest, effects) = self.executed(index);
        assert_failed_authentication_after(rotation, effects);
        assert_account_paid(effects, units, gas_price_factor, self.rgp);
        assert_validator_built_the_certified_checkpoint(
            &self.test_env.test_cluster,
            &self.validator,
            digest,
        )
        .await;
        assert_attestation_recorded_valid_after_rerun(
            &self.test_env.test_cluster,
            &self.validator,
            digest,
        );
    }
}

/// The `gas_rounding_step` of the protocol config, in gas units: the smallest
/// computation charge.
#[cfg(msim)]
const GAS_ROUNDING_STEP: u64 = 1_000;
/// The budget of a stale transaction, in gas units: 0.1 IOTA at the reference
/// gas price, and half a gas coin at the highest gas price.
#[cfg(msim)]
const STALE_TX_BUDGET_UNITS: u64 = 100_000;
/// The balance of each gas coin a scenario funds the account with.
#[cfg(msim)]
const STALE_GAS_COIN_BALANCE: u64 = 20_000_000_000;
/// The size of each chunk a `LargeObject` holds: a pure argument just under
/// `max_pure_argument_size`.
#[cfg(msim)]
const LARGE_OBJECT_CHUNK_SIZE: usize = 16_000;
/// How many chunks a `LargeObject` holds: 240,000 bytes in all, just under
/// `max_move_object_size`.
#[cfg(msim)]
const LARGE_OBJECT_CHUNKS: u64 = 15;
/// The gas budget of the transaction that freezes the `LargeObject`s. Storing
/// one costs about 1.8 IOTA, so this covers about 20.
#[cfg(msim)]
const FREEZE_LARGE_OBJECTS_GAS_BUDGET: u64 = 40_000_000_000;

/// Under P-COOL, an honest validator whose view is behind admits transactions
/// signed with a `SmartAccount`'s old key after `rotation`, and consensus
/// orders them after it. Runs the transactions `stale` and returns what
/// became of each.
///
/// The validator refuses, before consensus, a transaction whose
/// authentication needs more than `max_auth_gas` buys at its gas price, and
/// one that reuses a gas coin version it already locked.
///
/// Who pays for a transaction that executes depends on `attestation`, which
/// turns validator attestation on or off:
/// - on: the validator attests the transaction at the account version it read, before the rotation.
///   Execution fails it on every validator. The judge re-runs authentication at the recorded
///   version, where the built-in authenticator reads the account's key field as it was then, finds
///   the old key, and passes, also after `rotate_to_custom_authenticator_v1` deleted the field. So
///   the account pays, as for a failure it authorized, and also for the re-run.
/// - off: the account pays its own gas but did not authorize the transaction, so nobody is charged.
///
/// Staging: execution on one validator is paused before the rotation executes
/// there, so that validator still admits transactions signed with the old
/// key. Execution resumes once the fullnode has executed each transaction the
/// validator submitted to consensus. Panics if one does not execute there
/// within 60 seconds.
#[cfg(msim)]
async fn run_stale_smart_account_transactions(
    rotation: Rotation,
    attestation: bool,
    stale: &[StaleTransaction],
) -> anyhow::Result<StaleRun> {
    use std::{sync::atomic::Ordering, time::Duration};

    use iota_core::authority_client::validator_v2::ValidatorV2API;
    use iota_macros::clear_fail_point;
    use iota_types::messages_grpc::TxStatusUpdate;
    use test_cluster::override_validator_attestation;

    telemetry_subscribers::init_for_testing();
    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);

    let protocol_overrides = override_validator_attestation(attestation);
    let mut test_env = TestEnvironment::with_cluster(
        TestClusterBuilder::new()
            .with_epoch_duration_ms(600_000)
            .build()
            .await,
    );
    assert_pcool_flow_on(&test_env.test_cluster);
    let old_kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [28u8; 32],
    )));
    let account = test_env.create_builtin_smart_account(&old_kp).await?;
    let sender: Address = account.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    // Every coin and object the transactions use exists on every validator
    // before any execution is paused, and so does the free-access package.
    let rotate_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sender)
        .await;
    let gas_coin_count = stale.iter().map(|tx| tx.gas_coin + 1).max().unwrap_or(0);
    let mut gas_coins = Vec::with_capacity(gas_coin_count);
    for _ in 0..gas_coin_count {
        gas_coins.push(
            test_env
                .test_cluster
                .fund_address_and_return_gas(rgp, Some(STALE_GAS_COIN_BALANCE), sender)
                .await,
        );
    }
    let large_input_count = stale.iter().map(|tx| tx.large_inputs).max().unwrap_or(0);
    let large_objects = if large_input_count > 0 {
        test_env.freeze_large_objects(large_input_count).await?
    } else {
        vec![]
    };
    let stale_txs = stale
        .iter()
        .map(|tx| {
            craft_smart_account_gas_transfer(
                sender,
                gas_coins[tx.gas_coin],
                tx.gas_price_factor * rgp,
                &large_objects[..tx.large_inputs],
            )
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let rotation = match rotation {
        Rotation::PublicKey => {
            let new_kp = SimpleKeypair::from(Secp256k1PrivateKey::random_with(StdRng::from_seed(
                [29u8; 32],
            )));
            test_env
                .craft_smart_account_public_key_rotation(account, &new_kp, rotate_gas)
                .await?
        }
        Rotation::CustomAuthenticator => {
            let package_id = test_env.publish_smart_account_free_access_package().await;
            test_env
                .craft_smart_account_rotation_to_custom_authenticator(
                    account, package_id, rotate_gas,
                )
                .await?
        }
    };

    // Pause execution on one validator until the transactions signed with the
    // old key have been admitted and executed by the others.
    let paused_validator = test_env.test_cluster.get_validator_pubkeys()[0];
    let paused = pause_execution_on(&test_env.test_cluster, &paused_validator);

    // The rotation, signed with the old key, executes on every validator but
    // the paused one.
    let sig = builtin_sig_for_keypair(&old_kp, &rotation, account)?;
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::new(SenderSignedTransaction::new(
            rotation,
            vec![sig],
        )))
        .await?;

    // The transactions signed with the old key, each submitted to the paused
    // validator. Its view still has the built-in authenticator and the old
    // key, so the authentication it runs before submitting passes, as long as
    // `max_auth_gas` covers it at the transaction's gas price.
    let paused_client = test_env
        .test_cluster
        .authority_aggregator()
        .authority_clients[&paused_validator]
        .clone();
    // The validator answers each submission once it has refused the
    // transaction or submitted it to consensus. The transactions are submitted
    // one at a time, in the order given, so that of two paid by the same gas
    // coin version, the first always takes the lock.
    let mut answers = Vec::with_capacity(stale_txs.len());
    for tx_data in stale_txs {
        let sig = builtin_sig_for_keypair(&old_kp, &tx_data, account)?;
        let tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));
        let digest = *tx.digest();
        let updates = tokio::time::timeout(
            Duration::from_secs(60),
            paused_client
                .authority_client()
                .submit_tx(vec![tx], Some(client_ip)),
        )
        .await
        .expect("the paused validator must answer each submission within 60s")?;
        let Some((_, update)) = updates.into_iter().last() else {
            panic!("the paused validator must answer the submission of {digest}");
        };
        answers.push((digest, update));
    }

    // The others execute a submitted transaction and certify its checkpoint,
    // which the fullnode then executes.
    let executed_on_the_fullnode = |digest: &iota_sdk_types::TransactionDigest| {
        test_env
            .test_cluster
            .fullnode_handle
            .iota_node
            .with(|node| {
                node.state()
                    .get_transaction_cache_reader()
                    .try_get_executed_effects(digest)
                    .unwrap()
                    .is_some()
            })
    };
    let all_executed = tokio::time::timeout(Duration::from_secs(60), async {
        while !answers.iter().all(|(digest, update)| {
            !matches!(
                update,
                TxStatusUpdate::Submitted | TxStatusUpdate::Executed { .. }
            ) || executed_on_the_fullnode(digest)
        }) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;

    paused.store(false, Ordering::SeqCst);
    clear_fail_point("transaction_execution_delay");
    all_executed.expect(
        "the fullnode must execute each transaction the paused validator submitted within 60s",
    );
    let mut outcomes = Vec::with_capacity(answers.len());
    for (digest, update) in answers {
        let outcome = if executed_on_the_fullnode(&digest) {
            StaleOutcome::Executed(wait_for_fullnode_effects(&test_env.test_cluster, digest).await?)
        } else {
            StaleOutcome::NotExecuted(update)
        };
        outcomes.push((digest, outcome));
    }

    Ok(StaleRun {
        test_env,
        validator: paused_validator,
        rgp,
        outcomes,
        _protocol_overrides: protocol_overrides,
    })
}

/// [`run_stale_smart_account_transactions()`] after `rotate_public_key`: the
/// attestation is recorded as `ValidAfterRerun` and the account pays the smallest
/// charge, 1,000 computation units, for execution's run and the judge's re-run
/// together, and nothing for storage: both runs check one Ed25519 signature
/// and cost far less than a rounding step.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn attested_stale_smart_account_tx_after_key_rotation_charges_account()
-> Result<(), anyhow::Error> {
    let run = run_stale_smart_account_transactions(
        Rotation::PublicKey,
        true,
        &[StaleTransaction::paid_by(0)],
    )
    .await?;
    run.assert_account_charged(0, Rotation::PublicKey, 1, GAS_ROUNDING_STEP)
        .await;

    Ok(())
}

/// [`run_stale_smart_account_transactions()`] after
/// `rotate_to_custom_authenticator_v1`: the attestation is recorded as
/// `ValidAfterRerun` and the account pays the smallest charge for both runs
/// together, as after `rotate_public_key`.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn attested_stale_smart_account_tx_after_rotation_to_custom_authenticator_charges_account()
-> Result<(), anyhow::Error> {
    let run = run_stale_smart_account_transactions(
        Rotation::CustomAuthenticator,
        true,
        &[StaleTransaction::paid_by(0)],
    )
    .await?;
    run.assert_account_charged(0, Rotation::CustomAuthenticator, 1, GAS_ROUNDING_STEP)
        .await;

    Ok(())
}

/// [`run_stale_smart_account_transactions()`] with validator attestation off:
/// the transaction executes and fails, and nobody is charged.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn stale_smart_account_tx_without_attestation_charges_nobody() -> Result<(), anyhow::Error> {
    use iota_sdk_types::GasCostSummary;

    let run = run_stale_smart_account_transactions(
        Rotation::PublicKey,
        false,
        &[StaleTransaction::paid_by(0)],
    )
    .await?;
    let (digest, effects) = run.executed(0);
    assert_failed_authentication_after(Rotation::PublicKey, effects);
    assert_eq!(
        effects.gas_cost_summary(),
        &GasCostSummary::default(),
        "nobody may be charged for a transaction the gas owner did not authorize"
    );
    assert_validator_built_the_certified_checkpoint(
        &run.test_env.test_cluster,
        &run.validator,
        digest,
    )
    .await;

    Ok(())
}

/// The gas prices of [`attested_stale_smart_account_txs_across_gas_prices()`],
/// as multiples of the reference gas price, up to `max_gas_price`.
#[cfg(msim)]
const SWEPT_GAS_PRICE_FACTORS: [u64; 7] = [1, 2, 5, 10, 20, 50, 100];

/// [`run_stale_smart_account_transactions()`] after `rotate_public_key`, with
/// one transaction at each of [`SWEPT_GAS_PRICE_FACTORS`], each paid by its
/// own gas coin. `max_auth_gas` buys fewer units the higher the gas price, but
/// even at `max_gas_price` it covers the built-in authenticator's check of an
/// Ed25519 signature, so the validator admits each transaction, and the
/// account pays the smallest charge, 1,000 computation units, for execution's
/// run and the judge's re-run together, at its gas price.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn attested_stale_smart_account_txs_across_gas_prices() -> Result<(), anyhow::Error> {
    let stale = SWEPT_GAS_PRICE_FACTORS
        .iter()
        .enumerate()
        .map(|(gas_coin, &gas_price_factor)| StaleTransaction {
            gas_coin,
            gas_price_factor,
            large_inputs: 0,
        })
        .collect::<Vec<_>>();
    let run = run_stale_smart_account_transactions(Rotation::PublicKey, true, &stale).await?;

    for (index, factor) in SWEPT_GAS_PRICE_FACTORS.into_iter().enumerate() {
        run.assert_account_charged(index, Rotation::PublicKey, factor, GAS_ROUNDING_STEP)
            .await;
    }

    Ok(())
}

/// [`run_stale_smart_account_transactions()`] after `rotate_public_key`, with
/// two transactions paid by the same gas coin version. The validator refuses
/// the second, since the first holds the lock on that version, so the account
/// pays once.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn attested_stale_smart_account_txs_on_one_gas_coin_charge_account_once()
-> Result<(), anyhow::Error> {
    use iota_types::messages_grpc::TxStatusUpdate;

    let run = run_stale_smart_account_transactions(
        Rotation::PublicKey,
        true,
        &[StaleTransaction::paid_by(0), StaleTransaction::paid_by(0)],
    )
    .await?;

    run.assert_account_charged(0, Rotation::PublicKey, 1, GAS_ROUNDING_STEP)
        .await;
    let (first_digest, _) = run.executed(0);
    let (_, outcome) = &run.outcomes[1];
    assert!(
        matches!(
            outcome,
            StaleOutcome::NotExecuted(TxStatusUpdate::Rejected {
                error: IotaError::ObjectLockConflict { pending_transaction, .. },
            }) if pending_transaction == first_digest
        ),
        "the validator must refuse the second transaction on the gas coin version the first \
         holds, got {outcome:?}"
    );

    Ok(())
}

/// How many `LargeObject`s the transaction of
/// [`attested_stale_smart_account_tx_with_large_inputs_charges_their_reads()`]
/// takes as inputs.
#[cfg(msim)]
const LARGE_INPUTS: usize = 10;
/// The computation units execution's run of that transaction costs: reading
/// [`LARGE_INPUTS`] objects of about 240,000 bytes each, at 15 internal units
/// a byte, plus the authentication, rounded up to 1,000 units.
#[cfg(msim)]
const LARGE_INPUTS_COMPUTATION_UNITS: u64 = 37_000;

/// [`run_stale_smart_account_transactions()`] after `rotate_public_key`, with a
/// transaction that also takes [`LARGE_INPUTS`] large immutable objects as
/// inputs. Execution charges reading the input objects after it runs the
/// authentication, also when the authentication fails, and `max_auth_gas` does
/// not cap that, so the account pays [`LARGE_INPUTS_COMPUTATION_UNITS`]. The
/// judge's re-run reads no input, and its few units fit in the same last
/// rounding step.
///
/// Simulator only, because the pause is a fail point.
#[cfg(msim)]
#[sim_test]
async fn attested_stale_smart_account_tx_with_large_inputs_charges_their_reads()
-> Result<(), anyhow::Error> {
    let run = run_stale_smart_account_transactions(
        Rotation::PublicKey,
        true,
        &[StaleTransaction {
            gas_coin: 0,
            gas_price_factor: 1,
            large_inputs: LARGE_INPUTS,
        }],
    )
    .await?;
    run.assert_account_charged(0, Rotation::PublicKey, 1, LARGE_INPUTS_COMPUTATION_UNITS)
        .await;

    Ok(())
}

/// Under P-COOL with validator attestation, a validator can record, for a
/// transaction signed with a `SmartAccount`'s old key, the account version from
/// before `rotate_public_key`, as a faulty validator can. Only
/// `attestation_freshness_window_commits` bounds how old that version may be:
/// within it, the judge re-runs authentication there, finds the old key, and
/// passes, so the account pays, also for the re-run.
/// Outside it, the attestation is refuted and nobody pays.
///
/// Runs `count` transactions signed with the old key one after the other,
/// each paid at the reference gas price by the same gas coin at its next
/// version, and each submitted to the same validator, which records the old
/// account version. The first is submitted `wait` after the rotation.
/// `freshness_window_commits` overrides `attestation_freshness_window_commits`
/// when given. Returns once every validator has executed each transaction.
///
/// Simulator only, because the faulty validator acts through fail points.
#[cfg(msim)]
async fn run_stale_smart_account_transactions_recorded_at_the_old_version(
    count: usize,
    freshness_window_commits: Option<u64>,
    wait: std::time::Duration,
) -> anyhow::Result<StaleRun> {
    use iota_types::messages_grpc::TxStatusUpdate;
    use test_cluster::ProtocolEnvOverride;

    telemetry_subscribers::init_for_testing();

    let window = freshness_window_commits.map(|window| window.to_string());
    let mut overrides = vec![
        ("IOTA_PROTOCOL_CONFIG_OVERRIDE_ENABLE", "1"),
        (
            "IOTA_PROTOCOL_CONFIG_FEATURE_FLAGS_OVERRIDE_ENABLE_VALIDATOR_ATTESTATION",
            "true",
        ),
    ];
    if let Some(window) = &window {
        overrides.push((
            "IOTA_PROTOCOL_CONFIG_OVERRIDE_ATTESTATION_FRESHNESS_WINDOW_COMMITS",
            window,
        ));
    }
    let protocol_overrides = ProtocolEnvOverride::new(&overrides);
    let test_env = TestEnvironment::with_cluster(
        TestClusterBuilder::new()
            .with_epoch_duration_ms(600_000)
            .build()
            .await,
    );
    assert_pcool_flow_on(&test_env.test_cluster);
    let old_kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [30u8; 32],
    )));
    let new_kp = SimpleKeypair::from(Secp256k1PrivateKey::random_with(StdRng::from_seed(
        [31u8; 32],
    )));
    let account = test_env.create_builtin_smart_account(&old_kp).await?;
    let sender: Address = account.object_id.into();
    let rgp = test_env.test_cluster.get_reference_gas_price().await;

    let rotate_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), sender)
        .await;
    let rotation = test_env
        .craft_smart_account_public_key_rotation(account, &new_kp, rotate_gas)
        .await?;
    let sig = builtin_sig_for_keypair(&old_kp, &rotation, account)?;
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::new(SenderSignedTransaction::new(
            rotation,
            vec![sig],
        )))
        .await?;
    tokio::time::sleep(wait).await;

    let attestor = test_env.test_cluster.get_validator_pubkeys()[0];
    let mut gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(STALE_GAS_COIN_BALANCE), sender)
        .await;
    let mut outcomes = Vec::with_capacity(count);
    for _ in 0..count {
        let tx_data = craft_smart_account_gas_transfer(sender, gas, rgp, &[])?;
        let sig = builtin_sig_for_keypair(&old_kp, &tx_data, account)?;
        let tx = TransactionEnvelope::new(SenderSignedTransaction::new(tx_data, vec![sig]));
        let digest = *tx.digest();
        let updates = submit_recording_account_version(
            &test_env.test_cluster,
            &attestor,
            tx,
            account.version,
        )
        .await?;
        assert!(
            matches!(
                updates.last(),
                Some((
                    _,
                    TxStatusUpdate::Submitted | TxStatusUpdate::Executed { .. }
                ))
            ),
            "the validator must attest and submit the transaction, got {updates:?}"
        );
        let effects = wait_for_fullnode_effects(&test_env.test_cluster, digest).await?;
        wait_for_every_validator_to_execute(&test_env.test_cluster, digest).await?;
        gas = *effects.gas_object().reference();
        outcomes.push((digest, StaleOutcome::Executed(effects)));
    }

    Ok(StaleRun {
        test_env,
        validator: attestor,
        rgp,
        outcomes,
        _protocol_overrides: protocol_overrides,
    })
}

/// [`run_stale_smart_account_transactions_recorded_at_the_old_version()`] with
/// three transactions right after the rotation: each attestation is recorded
/// as `ValidAfterRerun`, and the account pays the smallest charge for both runs of
/// each transaction, all with the same gas coin.
///
/// Simulator only, because the faulty validator acts through fail points.
#[cfg(msim)]
#[sim_test]
async fn stale_smart_account_txs_recorded_at_the_old_version_charge_account_each_time()
-> Result<(), anyhow::Error> {
    let run = run_stale_smart_account_transactions_recorded_at_the_old_version(
        3,
        None,
        std::time::Duration::ZERO,
    )
    .await?;
    for index in 0..run.outcomes.len() {
        let (digest, effects) = run.executed(index);
        assert_failed_authentication_after(Rotation::PublicKey, effects);
        assert_account_paid(effects, GAS_ROUNDING_STEP, 1, run.rgp);
        assert_attestation_recorded_valid_after_rerun(
            &run.test_env.test_cluster,
            &run.validator,
            digest,
        );
    }

    Ok(())
}

/// [`run_stale_smart_account_transactions_recorded_at_the_old_version()`] with
/// an `attestation_freshness_window_commits` of 10 and one transaction 10
/// seconds after the rotation, more than 10 commits later: the attestation is
/// recorded refuted, and nobody pays.
///
/// Simulator only, because the faulty validator acts through fail points.
#[cfg(msim)]
#[sim_test]
async fn stale_smart_account_tx_recorded_at_the_old_version_after_the_window_charges_nobody()
-> Result<(), anyhow::Error> {
    use iota_sdk_types::GasCostSummary;

    let run = run_stale_smart_account_transactions_recorded_at_the_old_version(
        1,
        Some(10),
        std::time::Duration::from_secs(10),
    )
    .await?;
    let (digest, effects) = run.executed(0);
    assert_failed_authentication_after(Rotation::PublicKey, effects);
    assert_eq!(
        effects.gas_cost_summary(),
        &GasCostSummary::default(),
        "nobody may be charged for a refuted attestation"
    );
    assert_attestation_recorded_refuted(&run.test_env.test_cluster, digest);

    Ok(())
}

/// Crafts an unsigned transaction, sent by the `SmartAccount` at `sender` and
/// paid with `gas` at `gas_price` with a budget of [`STALE_TX_BUDGET_UNITS`],
/// that transfers one nano of `gas` to a random address and takes
/// `extra_inputs` as inputs it does not use.
#[cfg(msim)]
fn craft_smart_account_gas_transfer(
    sender: Address,
    gas: ObjectReference,
    gas_price: u64,
    extra_inputs: &[ObjectReference],
) -> anyhow::Result<Transaction> {
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.pay_iota(vec![Address::random()], vec![1])?;
    for input in extra_inputs {
        builder.obj(CallArg::ImmutableOrOwned(*input))?;
    }
    Ok(Transaction::new_programmable_allow_sponsor(
        sender,
        vec![gas],
        builder.finish(),
        STALE_TX_BUDGET_UNITS * gas_price,
        gas_price,
        sender,
    ))
}

/// Submits `tx` to `attestor`, which attests it although its Move
/// authentication fails there, as a faulty validator can, and records
/// `account_version` for the account of its Move authenticator in place of
/// the version it read. Returns the validator's answers.
#[cfg(msim)]
async fn submit_recording_account_version(
    test_cluster: &TestCluster,
    attestor: &AuthorityName,
    tx: TransactionEnvelope,
    account_version: iota_sdk_types::Version,
) -> anyhow::Result<
    Vec<(
        iota_sdk_types::TransactionDigest,
        iota_types::messages_grpc::TxStatusUpdate,
    )>,
> {
    use iota_core::authority_client::validator_v2::ValidatorV2API;
    use iota_macros::{clear_fail_point, register_fail_point_arg};
    use iota_types::attestation::SharedInputIndex;

    let attestor_sim_id = test_cluster
        .swarm
        .node(attestor)
        .unwrap()
        .get_node_handle()
        .unwrap()
        .with(|_| iota_simulator::current_simnode_id());
    // The attestor claims every unit the budget pays for, so that the claim
    // does not cut the judge's re-run short.
    let transaction = tx.data().transaction();
    let claimed_units = transaction.gas_budget() / transaction.gas_price();
    register_fail_point_arg("attest-ignore-auth-failure", move || {
        (iota_simulator::current_simnode_id() == attestor_sim_id).then_some(claimed_units)
    });
    let versions = vec![(
        SharedInputIndex::AuthenticatorAccount { authenticator: 0 },
        account_version,
    )];
    register_fail_point_arg("attest-shared-object-versions", move || {
        (iota_simulator::current_simnode_id() == attestor_sim_id).then(|| versions.clone())
    });

    let client = test_cluster.authority_aggregator().authority_clients[attestor].clone();
    let updates = client
        .authority_client()
        .submit_tx(vec![tx], Some(SocketAddr::new([127, 0, 0, 1].into(), 0)))
        .await;
    clear_fail_point("attest-ignore-auth-failure");
    clear_fail_point("attest-shared-object-versions");

    Ok(updates?)
}

/// Waits up to 60 seconds for the fullnode to execute the transaction
/// `digest`, and returns its effects.
#[cfg(msim)]
async fn wait_for_fullnode_effects(
    test_cluster: &TestCluster,
    digest: iota_sdk_types::TransactionDigest,
) -> anyhow::Result<TransactionEffects> {
    let mut effects = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        test_cluster
            .fullnode_handle
            .iota_node
            .with_async(|node| async move {
                node.state()
                    .get_transaction_cache_reader()
                    .try_notify_read_executed_effects("", &[digest])
                    .await
            }),
    )
    .await
    .expect("the fullnode must execute the transaction within 60s")?;

    Ok(effects.remove(0))
}

/// Waits up to 60 seconds for every validator to execute the transaction
/// `digest`.
#[cfg(msim)]
async fn wait_for_every_validator_to_execute(
    test_cluster: &TestCluster,
    digest: iota_sdk_types::TransactionDigest,
) -> anyhow::Result<()> {
    for handle in test_cluster.all_validator_handles() {
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            handle.with_async(|node| async move {
                node.state()
                    .get_transaction_cache_reader()
                    .try_notify_read_executed_effects("", &[digest])
                    .await
            }),
        )
        .await
        .expect("every validator must execute the transaction within 60s")?;
    }

    Ok(())
}

/// Asserts that `effects` are those of a transaction that failed its Move
/// authentication, before any command ran, as a transaction signed with a
/// `SmartAccount`'s old key fails after `rotation`.
#[cfg(msim)]
fn assert_failed_authentication_after(rotation: Rotation, effects: &TransactionEffects) {
    use iota_sdk_types::ExecutionStatus;

    let ExecutionStatus::Failure { error, command } = effects.status() else {
        panic!(
            "expected the transaction to fail, got {:?}",
            effects.status()
        );
    };
    assert!(
        command.is_none(),
        "the authentication failure must carry no command index"
    );
    let ExecutionError::MoveAuthentication { error } = error else {
        panic!("expected a MoveAuthentication failure, got {error:?}");
    };
    match rotation {
        Rotation::PublicKey => assert!(
            matches!(
                &**error,
                ExecutionError::MoveAbort { location: MoveLocation { module, function_name, .. }, code }
                if module.as_str() == BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str()
                && function_name
                    .as_ref()
                    .is_some_and(|f| f == &BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME)
                && ErrorBitset::from_u64(*code)
                    .and_then(|bitset| bitset.error_code())
                    .map(u64::from)
                    == Some(INVALID_SIGNATURE_ERROR_CODE)
            ),
            "expected the built-in authenticator to refuse the signature, got {error:?}"
        ),
        Rotation::CustomAuthenticator => assert!(
            matches!(&**error, ExecutionError::ArityMismatch),
            "expected the free-access authenticator to fail with ArityMismatch, got {error:?}"
        ),
    }
}

/// Asserts that the gas owner paid `units` computation units at
/// `gas_price_factor` times the reference gas price `rgp` for `effects`, of
/// which only the part at `rgp` is burned, and nothing for storage: its gas
/// coin only moves to its next version.
#[cfg(msim)]
fn assert_account_paid(effects: &TransactionEffects, units: u64, gas_price_factor: u64, rgp: u64) {
    let gas_cost = effects.gas_cost_summary();
    let gas_price = gas_price_factor * rgp;
    assert_eq!(
        gas_cost.computation_cost,
        units * gas_price,
        "the account must pay {units} computation units at a gas price of {gas_price}, got \
         {gas_cost:?}"
    );
    assert_eq!(
        gas_cost.computation_cost_burned,
        units * rgp,
        "only the {units} computation units at the reference gas price of {rgp} may be burned, \
         got {gas_cost:?}"
    );
    assert_eq!(
        gas_cost.storage_cost, gas_cost.storage_rebate,
        "the account must pay nothing for storage, got {gas_cost:?}"
    );
}

/// Asserts that every node records the attestation of the transaction
/// `digest` as refuted. The validators judged it at execution, and the
/// checkpoint certifies the record, so the fullnode holds it too.
#[cfg(msim)]
fn assert_attestation_recorded_refuted(
    test_cluster: &TestCluster,
    digest: &iota_sdk_types::TransactionDigest,
) {
    use iota_types::attestation::{AttestationRecord, AttestationVerdict};

    let read = |node: &iota_node::IotaNode| {
        let state = node.state();
        state
            .get_transaction_cache_reader()
            .multi_get_attestation_records_in_epoch(
                state.epoch_store_for_testing().epoch(),
                &[*digest],
            )
            .pop()
            .expect("one result per digest")
    };
    let records = test_cluster
        .all_validator_handles()
        .into_iter()
        .map(|handle| handle.with(read))
        .chain(std::iter::once(
            test_cluster.fullnode_handle.iota_node.with(read),
        ));
    for record in records {
        assert!(
            matches!(
                record,
                Some(AttestationRecord {
                    verdict: AttestationVerdict::Refuted { .. },
                    ..
                })
            ),
            "every node must record the attestation refuted, got {record:?}"
        );
    }
}

/// Where `enable_smart_accounts` is off, as on testnet and mainnet,
/// `smart_account::builder_v1` refuses an account with a custom authenticator
/// too.
///
/// Simulator only: the protocol config override reaches the validators only
/// there.
#[cfg(msim)]
#[sim_test]
async fn test_smart_account_with_custom_authenticator_refused_without_smart_accounts()
-> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_smart_accounts_for_testing(false);
        config
    });

    let mut test_env = TestEnvironment::new().await;
    let package_id = test_env.publish_smart_account_free_access_package().await;
    let transaction = test_env
        .craft_create_custom_authenticator_smart_account(package_id)
        .await?;
    let (effects, _) = test_env
        .test_cluster
        .execute_transaction_return_raw_effects(transaction)
        .await?;

    let status = effects.into_status();
    anyhow::ensure!(
        matches!(
            &status,
            iota_sdk_types::ExecutionStatus::Failure {
                error: ExecutionError::MoveAbort {
                    location: MoveLocation { module, .. },
                    code,
                },
                ..
            } if module.as_str() == "smart_account"
                && ErrorBitset::from_u64(*code).unwrap().error_code()
                    == Some(SMART_ACCOUNTS_NOT_ENABLED_ERROR_CODE)
        ),
        "expected an abort with ESmartAccountsNotEnabled in smart_account, got: \
         {status:?}"
    );
    Ok(())
}

/// The `SmartAccount` modules and the built-in authenticators come with
/// protocol version `SMART_ACCOUNTS_VERSION`. On a network one version below,
/// a `SmartAccount` cannot be created. After the upgrade, an account with the built-in
/// authenticator and one with a custom authenticator are created and send
/// transactions under the P-COOL flow.
///
/// Simulator only: every node must run the new framework from the upgrade on,
/// and only the simulator gives the test that control over the nodes.
#[cfg(msim)]
#[sim_test]
async fn test_smart_account_created_after_the_protocol_upgrade() -> Result<(), anyhow::Error> {
    use iota_types::{
        iota_system_state::IotaSystemStateTrait,
        supported_protocol_versions::SupportedProtocolVersions,
    };

    telemetry_subscribers::init_for_testing();

    let mut test_env = TestEnvironment::with_cluster(
        TestClusterBuilder::new()
            .with_num_validators(4)
            .with_epoch_duration_ms(30_000)
            .with_protocol_version((SMART_ACCOUNTS_VERSION - 1).into())
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                SMART_ACCOUNTS_VERSION - 1,
                SMART_ACCOUNTS_VERSION,
            ))
            .build()
            .await,
    );
    let kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(
        [27u8; 32],
    )));

    let before = test_env.craft_create_builtin_smart_account(&kp).await?;
    match test_env
        .test_cluster
        .wallet
        .execute_transaction_may_fail(before)
        .await
    {
        Err(_) => {}
        Ok(response) => anyhow::ensure!(
            response
                .effects
                .as_ref()
                .is_some_and(|effects| effects.status().is_err()),
            "a SmartAccount must not be created before the upgrade, got: {response:?}"
        ),
    }

    let system_state = test_env
        .test_cluster
        .wait_for_protocol_version_with_timeout(SMART_ACCOUNTS_VERSION.into(), UPGRADE_TEST_TIMEOUT)
        .await;
    wait_for_running_nodes_to_reach_epoch(&test_env.test_cluster, system_state.epoch()).await;
    assert_pcool_flow_on(&test_env.test_cluster);

    let account = test_env.create_builtin_smart_account(&kp).await?;
    let (tx_data, _) = test_env.smart_account_transfer(account).await?;
    let sig = builtin_sig_for_keypair(&kp, &tx_data, account)?;
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::new(SenderSignedTransaction::new(
            tx_data,
            vec![sig],
        )))
        .await?;

    let package_id = test_env.publish_smart_account_free_access_package().await;
    let transaction = test_env
        .craft_create_custom_authenticator_smart_account(package_id)
        .await?;
    let (effects, _) = test_env
        .test_cluster
        .execute_transaction_return_raw_effects(transaction)
        .await?;
    let custom_account = abstract_account_from_all_changed_objects(&effects.all_changed_objects());
    let (tx_data, _) = test_env.smart_account_transfer(custom_account).await?;
    let sig = test_env.create_move_authenticator_for_free_access_for_ref(custom_account)?;
    test_env
        .execute_and_check_tx_correctness(TransactionEnvelope::new(SenderSignedTransaction::new(
            tx_data,
            vec![sig],
        )))
        .await
}

// ---------------------------------------------------
// --- Test Environment for Abstract Account tests ---
// ---------------------------------------------------

/// Test environment for Abstract Account tests
struct TestEnvironment {
    test_cluster: TestCluster,
    owner: Option<Address>,
    authenticate_fn_name: Option<String>,
    aa_package_id: Option<ObjectId>,
    aa_package_metadata_ref: Option<ObjectReference>,
    aa_ref: Option<ObjectReference>,
    aa_create_transaction: Option<TransactionEnvelope>,
}

impl TestEnvironment {
    async fn new() -> Self {
        Self::with_cluster(TestClusterBuilder::new().build().await)
    }

    /// Builds the environment on a cluster whose fullnode keeps every object
    /// version.
    ///
    /// Reading a transaction response that carries balance or object changes
    /// resolves the transaction's input objects at their previous version, and
    /// the fullnode prunes those versions once their checkpoint is executed.
    async fn new_with_unpruned_fullnode() -> Self {
        Self::with_cluster(
            TestClusterBuilder::new()
                .disable_fullnode_pruning()
                .build()
                .await,
        )
    }

    fn with_cluster(test_cluster: TestCluster) -> Self {
        Self {
            test_cluster,
            owner: None,
            authenticate_fn_name: None,
            aa_package_id: None,
            aa_package_metadata_ref: None,
            aa_ref: None,
            aa_create_transaction: None,
        }
    }

    // -----------------------------------------------
    // --- Setup methods -----------------------------
    // -----------------------------------------------

    /// Common initialization for AA tests:
    /// - store authenticate fn name
    /// - derive owner from keystore
    /// - publish AA package and store its ID
    async fn init_abstract_account_state(&mut self, authenticate_fn_name: &str) {
        self.init_account_state(authenticate_fn_name, false).await;
    }

    /// The initialization for the tests that create their account with the
    /// built-in authenticator: publishes the `builtin_abstract_account`
    /// package together with the `abstract_account` package it depends on, as
    /// one package.
    async fn init_builtin_abstract_account_state(&mut self) {
        self.init_account_state("", true).await;
    }

    async fn init_account_state(&mut self, authenticate_fn_name: &str, builtin: bool) {
        // Store the authenticate function name
        self.authenticate_fn_name = Some(authenticate_fn_name.to_string());

        // Retrieve the keystore and derive the address of the first account
        self.owner = Some(
            self.test_cluster
                .wallet
                .config()
                .keystore()
                .addresses()
                .first()
                .cloned()
                .unwrap(),
        );

        // Publish the Move Account Abstraction package
        let (aa_package_id, aa_package_metadata_ref) = if builtin {
            (
                self.publish_builtin_account_abstraction_package().await,
                None,
            )
        } else {
            let (aa_package_id, aa_package_metadata_ref) =
                self.publish_account_abstraction_package().await;
            (aa_package_id, Some(aa_package_metadata_ref))
        };
        self.aa_package_id = Some(aa_package_id);
        self.aa_package_metadata_ref = aa_package_metadata_ref;
    }

    /// Setup an Abstract Account that must be created successfully. This method
    /// is the one to be used for most tests.
    async fn setup_abstract_account(
        &mut self,
        authenticate_fn_name: &str,
    ) -> Result<(), anyhow::Error> {
        // Common initialization
        self.init_abstract_account_state(authenticate_fn_name).await;

        // Create an AbstractAccount (must succeed in this variant)
        let effects = self.create_abstract_account().await?;
        self.aa_ref = Some(abstract_account_from_all_changed_objects(
            &effects.all_changed_objects(),
        ));

        Ok(())
    }

    /// Setup an Abstract Account via dry run that must be created successfully.
    /// It updates the stored AA object reference and saves the transaction for
    /// later use, but it does not alter the ledger.
    async fn setup_abstract_account_dry_run(
        &mut self,
        authenticate_fn_name: &str,
    ) -> Result<(), anyhow::Error> {
        // Common initialization
        self.init_abstract_account_state(authenticate_fn_name).await;

        // Create an AbstractAccount (must succeed in this variant)
        let (dry_run_res, transaction) = self.create_abstract_account_dry_run().await?;
        self.aa_ref = Some(abstract_account_from_all_changed_objects(
            &dry_run_res
                .effects
                .all_changed_objects()
                .iter()
                .map(|(changed, kind)| {
                    (
                        OwnedObjectReference::new(changed.reference, changed.owner),
                        *kind,
                    )
                })
                .collect::<Vec<_>>(),
        ));
        self.aa_create_transaction = Some(transaction);

        Ok(())
    }

    /// Setup an Abstract Account after a dry run. This method uses the stored
    /// transaction from the dry run to actually create the AA on the ledger,
    /// and checks that the created AA object reference matches the one from
    /// the dry run. See `setup_abstract_account_dry_run`.
    async fn setup_abstract_account_after_dry_run(&mut self) -> Result<(), anyhow::Error> {
        if self.aa_create_transaction.is_none() {
            anyhow::bail!("No AA create transaction stored from dry run");
        };

        // Create an AbstractAccount (must succeed in this variant)
        let effects = self.create_abstract_account().await?;
        let actual_aa_ref =
            abstract_account_from_all_changed_objects(&effects.all_changed_objects());

        assert!(
            actual_aa_ref == self.aa_ref.unwrap(),
            "AA object ref from actual creation does not match the one from dry run"
        );

        Ok(())
    }

    /// Setup a delayed Abstract Account that must be created successfully. This
    /// method first creates the delayed AA object, which is still not an
    /// account. The actual creation of the AA account must be done later by
    /// calling `make_delayed_abstract_account`.
    async fn setup_delayed_abstract_account_object(
        &mut self,
        authenticate_fn_name: &str,
    ) -> Result<(), anyhow::Error> {
        // Common initialization
        self.init_abstract_account_state(authenticate_fn_name).await;

        // Create an AbstractAccount (must succeed in this variant)
        let effects = self.create_delayed_abstract_account_object().await?;
        self.aa_ref = Some(abstract_account_from_all_changed_objects(
            &effects.all_changed_objects(),
        ));

        Ok(())
    }

    // -----------------------------------------------
    // --- Create/Publish Account methods ------------
    // -----------------------------------------------

    /// Publish the Account Abstraction Move package and return its ID and
    /// metadata object reference.
    async fn publish_account_abstraction_package(&mut self) -> (ObjectId, ObjectReference) {
        let path = [env!("CARGO_MANIFEST_DIR"), AA_PACKAGE_PATH]
            .iter()
            .collect();
        let aa_package_id = publish_package(self.test_cluster.wallet(), path)
            .await
            .object_id;

        let aa_package_metadata_id = move_package::derive_package_metadata_id(aa_package_id);
        let aa_package_metadata_ref = self
            .test_cluster
            .get_latest_object_ref(&aa_package_metadata_id)
            .await;

        (aa_package_id, aa_package_metadata_ref)
    }

    /// Publishes the `builtin_abstract_account` package with the
    /// `abstract_account` package it depends on bundled into it. A bundled
    /// publish ships the dependency modules without their runtime metadata,
    /// so the package has no metadata object; the built-in authenticator
    /// tests authenticate through the framework and do not need it.
    async fn publish_builtin_account_abstraction_package(&mut self) -> ObjectId {
        let path = [env!("CARGO_MANIFEST_DIR"), AA_BUILTIN_PACKAGE_PATH]
            .iter()
            .collect();
        publish_package_with_unpublished_deps(self.test_cluster.wallet(), path)
            .await
            .object_id
    }

    /// Main method to create an Abstract Account on the ledger. Can be invoked
    /// for a normal account setup or after a dry run.
    async fn create_abstract_account(&self) -> anyhow::Result<TransactionEffects> {
        let (
            Some(owner),
            Some(authenticate_fn_name),
            Some(aa_package_id),
            Some(aa_package_metadata_ref),
        ) = (
            self.owner,
            &self.authenticate_fn_name,
            self.aa_package_id,
            self.aa_package_metadata_ref,
        )
        else {
            anyhow::bail!("Owner or authenticate function name or package id not set");
        };

        self.create_abstract_account_with(
            owner,
            authenticate_fn_name,
            aa_package_id,
            aa_package_metadata_ref,
        )
        .await
    }

    /// Create the delayed abstract account object, which is not yet an account.
    async fn create_delayed_abstract_account_object(&self) -> anyhow::Result<TransactionEffects> {
        let Some(aa_package_id) = self.aa_package_id else {
            anyhow::bail!("Owner or authenticate function name or package id not set");
        };

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();

            // Create the delayed abstract account object.
            builder.programmable_move_call(
                aa_package_id,
                Identifier::from_static(AA_DELAYED_CREATE_MODULE_NAME),
                Identifier::from_static("create"),
                vec![],
                vec![],
            );

            builder.finish()
        };

        let tx_data = self
            .test_cluster
            .test_transaction_builder()
            .await
            .programmable(pt)
            .build();

        let transaction = self.test_cluster.wallet.sign_transaction(&tx_data);
        let (effects, _) = self
            .test_cluster
            .execute_transaction_return_raw_effects(transaction)
            .await?;

        Ok(effects)
    }

    /// Make the delayed abstract account object become an actual Abstract
    /// Account on the ledger. To be invoked after
    /// `create_delayed_abstract_account_object`.
    async fn make_delayed_abstract_account(&self) -> anyhow::Result<TransactionEffects> {
        let (
            Some(delayed_aa_ref),
            Some(owner),
            Some(authenticate_fn_name),
            Some(aa_package_id),
            Some(aa_package_metadata_ref),
        ) = (
            self.aa_ref,
            self.owner,
            &self.authenticate_fn_name,
            self.aa_package_id,
            self.aa_package_metadata_ref,
        )
        else {
            anyhow::bail!("Owner or authenticate function name or package id not set");
        };

        let aa_owner_pk = self
            .test_cluster
            .wallet
            .config()
            .keystore()
            .get_key(&owner)?
            .public();

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();

            // create auth function ref
            let arguments = vec![
                builder.obj(CallArg::ImmutableOrOwned(aa_package_metadata_ref))?,
                builder.pure(AA_DELAYED_AUTHENTICATE_MODULE_NAME)?,
                builder.pure(authenticate_fn_name)?,
            ];
            if let Argument::Result(authenticator_function_ref_v1) = builder.programmable_move_call(
                IOTA_FRAMEWORK_PACKAGE_ID,
                Identifier::from_static("authenticator_function"),
                Identifier::from_static("create_auth_function_ref_v1"),
                vec![delayed_abstract_account_type_tag(&aa_package_id)],
                arguments,
            ) {
                // Create the delayed abstract account.
                let arguments = vec![
                    builder.obj(CallArg::Shared(SharedObjectReference::new(
                        delayed_aa_ref.object_id,
                        delayed_aa_ref.version,
                        true,
                    )))?,
                    builder.pure(aa_owner_pk.as_ref())?,
                    Argument::Result(authenticator_function_ref_v1),
                ];
                builder.programmable_move_call(
                    aa_package_id,
                    Identifier::from_static(AA_DELAYED_AUTHENTICATE_MODULE_NAME),
                    Identifier::from_static("create"),
                    vec![],
                    arguments,
                );
            }
            builder.finish()
        };

        let tx_data = self
            .test_cluster
            .test_transaction_builder_with_sender(owner)
            .await
            .programmable(pt)
            .build();

        let transaction = self.test_cluster.wallet.sign_transaction(&tx_data);
        let (effects, _) = self
            .test_cluster
            .execute_transaction_return_raw_effects(transaction)
            .await?;

        Ok(effects)
    }

    /// This method only performs a dry run of the Abstract Account creation,
    /// it does not alter the ledger.
    async fn create_abstract_account_dry_run(
        &self,
    ) -> anyhow::Result<(DryRunTransactionBlockResponse, TransactionEnvelope)> {
        let (
            Some(owner),
            Some(authenticate_fn_name),
            Some(aa_package_id),
            Some(aa_package_metadata_ref),
        ) = (
            self.owner,
            &self.authenticate_fn_name,
            self.aa_package_id,
            self.aa_package_metadata_ref,
        )
        else {
            anyhow::bail!("Owner or authenticate function name or package id not set");
        };

        let transaction = self
            .craft_create_abstract_account(
                owner,
                authenticate_fn_name,
                AA_CREATE_FN_NAME,
                aa_package_id,
                aa_package_metadata_ref,
            )
            .await?;

        let dry_run_res = self
            .test_cluster
            .iota_client()
            .read_api()
            .dry_run_transaction_block(transaction.transaction().clone())
            .await?;

        Ok((dry_run_res, transaction))
    }

    // -----------------------------------------------
    // --- Authenticators methods --------------------
    // -----------------------------------------------

    // Create the MoveAuthenticator for the Ed25519 signature authenticator:
    // public fun authenticate_ed25519(
    //    self: &AbstractAccount,
    //    signature: vector<u8>,
    //    _: &AuthContext,
    //    ctx: &TxContext,
    fn create_move_authenticator_for_ed25519(
        &self,
        tx_digest: &[u8; 32],
    ) -> anyhow::Result<UserSignature> {
        let Some(aa_ref) = self.aa_ref else {
            anyhow::bail!("Abstract account not created yet");
        };

        self.create_move_authenticator_for_ed25519_for_ref(aa_ref, tx_digest)
    }

    // Create the MoveAuthenticator for the free access authenticator:
    // public fun authenticate_free_access(
    //    self: &AbstractAccount,
    //    _: &AuthContext,
    //    ctx: &TxContext,
    fn create_move_authenticator_for_free_access(&self) -> anyhow::Result<UserSignature> {
        let Some(aa_ref) = self.aa_ref else {
            anyhow::bail!("Abstract account not created yet");
        };

        self.create_move_authenticator_for_free_access_for_ref(aa_ref)
    }

    fn create_move_authenticator_with_sponsor_and_sender(
        &self,
        aa_sponsor_ref: ObjectReference,
    ) -> anyhow::Result<UserSignature> {
        let Some(aa_ref) = self.aa_ref else {
            anyhow::bail!("Abstract account not created yet");
        };
        let self_call_arg = CallArg::Shared(SharedObjectReference::new(
            aa_ref.object_id,
            aa_ref.version,
            false,
        ));

        Ok(UserSignature::MoveAuthenticator(
            MoveAuthenticatorV1::new(
                vec![self_call_arg],
                vec![],
                SharedObjectReference::new(aa_sponsor_ref.object_id, aa_sponsor_ref.version, false),
            )
            .into(),
        ))
    }

    // -----------------------------------------------
    // --- PTB crafting methods ----------------------
    // -----------------------------------------------

    fn craft_aa_simple_ptb(&self, module_name: &str) -> anyhow::Result<ProgrammableTransaction> {
        let (Some(aa_ref), Some(aa_package_id)) = (self.aa_ref, self.aa_package_id) else {
            anyhow::bail!("Abstract account not created yet");
        };
        let mut builder = ProgrammableTransactionBuilder::new();

        // Random IOTA account command.
        let arguments = vec![
            builder.obj(CallArg::Shared(SharedObjectReference::new(
                aa_ref.object_id,
                aa_ref.version,
                true,
            )))?,
            builder.pure(1_u8)?,
            builder.pure(2_u8)?,
        ];
        builder.programmable_move_call(
            aa_package_id,
            Identifier::new(module_name)?,
            Identifier::from_static("add_field"),
            vec![TypeTag::U8, TypeTag::U8],
            arguments,
        );
        Ok(builder.finish())
    }

    fn craft_object_transfer(
        &self,
        object_ref: ObjectReference,
        recipient: Address,
    ) -> anyhow::Result<ProgrammableTransaction> {
        let mut builder = ProgrammableTransactionBuilder::new();

        // Transfer command.
        builder.transfer_object(recipient, object_ref)?;
        Ok(builder.finish())
    }

    fn craft_aa_rotate_owner_key_ptb(
        &mut self,
        new_aa_owner_pk: &PublicKey,
    ) -> anyhow::Result<ProgrammableTransaction> {
        let (
            Some(aa_ref),
            Some(aa_package_id),
            Some(aa_package_metadata_ref),
            Some(authenticate_fn_name),
        ) = (
            self.aa_ref,
            self.aa_package_id,
            self.aa_package_metadata_ref,
            &self.authenticate_fn_name,
        )
        else {
            anyhow::bail!("Abstract account not created yet");
        };
        assert!(
            authenticate_fn_name == AA_AUTHENTICATE_FN_NAME_ED25519,
            "Key rotation is only supported for Ed25519 authentication"
        );

        let mut builder = ProgrammableTransactionBuilder::new();

        // create auth function ref
        let arguments = vec![
            builder.obj(CallArg::ImmutableOrOwned(aa_package_metadata_ref))?,
            builder.pure(AA_AUTHENTICATE_MODULE_NAME)?,
            builder.pure(authenticate_fn_name)?,
        ];
        if let Argument::Result(authenticator_function_ref_v1) = builder.programmable_move_call(
            IOTA_FRAMEWORK_PACKAGE_ID,
            Identifier::from_static("authenticator_function"),
            Identifier::from_static("create_auth_function_ref_v1"),
            vec![abstract_account_type_tag(&aa_package_id)],
            arguments,
        ) {
            // rotate the key in the abstract account.
            let arguments = vec![
                builder.obj(CallArg::Shared(SharedObjectReference::new(
                    aa_ref.object_id,
                    aa_ref.version,
                    true,
                )))?,
                builder.pure(new_aa_owner_pk.as_ref())?,
                Argument::Result(authenticator_function_ref_v1),
            ];
            builder.programmable_move_call(
                aa_package_id,
                Identifier::from_static(AA_CREATE_MODULE_NAME),
                Identifier::from_static("rotate_public_key"),
                vec![],
                arguments,
            );
        }
        Ok(builder.finish())
    }

    fn craft_aa_delete_object_ptb(&mut self) -> anyhow::Result<ProgrammableTransaction> {
        let (Some(aa_ref), Some(aa_package_id)) = (self.aa_ref, self.aa_package_id) else {
            anyhow::bail!("Abstract account not created yet");
        };

        let mut builder = ProgrammableTransactionBuilder::new();

        // Delete the abstract account shared object.
        let arguments = vec![builder.obj(CallArg::Shared(SharedObjectReference::new(
            aa_ref.object_id,
            aa_ref.version,
            true,
        )))?];
        builder.programmable_move_call(
            aa_package_id,
            Identifier::from_static(AA_MODULE_NAME),
            Identifier::from_static("delete_account"),
            vec![],
            arguments,
        );
        Ok(builder.finish())
    }

    // Utilities

    async fn craft_tx_from_pt(
        &self,
        pt: ProgrammableTransaction,
        gas_coin: ObjectReference,
        sender: Address,
        sponsor: Option<Address>,
    ) -> anyhow::Result<Transaction> {
        let gas_price = self.test_cluster.get_reference_gas_price().await;

        // Create the transaction data that will be sent to the network
        Ok(Transaction::new_programmable_allow_sponsor(
            sender,
            vec![gas_coin],
            pt,
            gas_price * TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE,
            gas_price,
            sponsor.unwrap_or(sender),
        ))
    }

    async fn craft_create_abstract_account(
        &self,
        owner: Address,
        authenticate_fn_name: &str,
        create_fn_name: &str,
        aa_package_id: ObjectId,
        aa_package_metadata_ref: ObjectReference,
    ) -> anyhow::Result<TransactionEnvelope> {
        let aa_owner_pk = self
            .test_cluster
            .wallet
            .config()
            .keystore()
            .get_key(&owner)?
            .public();

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();

            // create auth function ref
            let arguments = vec![
                builder.obj(CallArg::ImmutableOrOwned(aa_package_metadata_ref))?,
                builder.pure(AA_AUTHENTICATE_MODULE_NAME)?,
                builder.pure(authenticate_fn_name)?,
            ];
            if let Argument::Result(authenticator_function_ref_v1) = builder.programmable_move_call(
                ObjectId::FRAMEWORK,
                Identifier::from_static("authenticator_function"),
                Identifier::from_static("create_auth_function_ref_v1"),
                vec![abstract_account_type_tag(&aa_package_id)],
                arguments,
            ) {
                // Create the abstract account.
                let arguments = vec![
                    builder.pure(aa_owner_pk.as_ref())?,
                    Argument::Result(authenticator_function_ref_v1),
                ];
                builder.programmable_move_call(
                    aa_package_id,
                    Identifier::from_static(AA_CREATE_MODULE_NAME),
                    Identifier::new(create_fn_name)?,
                    vec![],
                    arguments,
                );
            }
            builder.finish()
        };

        let tx_data = self
            .test_cluster
            .test_transaction_builder()
            .await
            .programmable(pt)
            .build();

        let transaction = self.test_cluster.wallet.sign_transaction(&tx_data);

        Ok(transaction)
    }

    /// PTB to receive the Gas in the main transaction:
    /// abstract_account::receive_object<Coin<IOTA>>(&mut account,
    /// Receiving<Gas>, ctx)
    fn craft_aa_receive_gas_ptb(
        &self,
        gas_ref: ObjectReference,
        module_name: &str,
        receive_fn_name: &str,
    ) -> anyhow::Result<ProgrammableTransaction> {
        let (Some(aa_ref), Some(aa_package_id)) = (self.aa_ref, self.aa_package_id) else {
            anyhow::bail!("Abstract account not created yet");
        };
        let mut b = ProgrammableTransactionBuilder::new();

        let args = vec![
            b.obj(CallArg::Shared(SharedObjectReference::new(
                aa_ref.object_id,
                aa_ref.version,
                true,
            )))?,
            // IMPORTANT: passing an object ref *in the position of* `Receiving<T>`
            // yields a Receiving PTB arg (SDK converts when building the call).
            b.obj(CallArg::Receiving(gas_ref))?,
        ];
        b.programmable_move_call(
            aa_package_id,
            Identifier::new(module_name)?, // abstract_account
            Identifier::new(receive_fn_name)?,
            vec![],
            args,
        );
        Ok(b.finish())
    }

    // -----------------------------------------------
    // --- Utilities ---------------------------------
    // -----------------------------------------------

    /// Creates an extra AA (not stored in `aa_ref`) and returns its object ref.
    /// This requires if it is necessary to create more AAs in a test.
    async fn create_extra_abstract_account(&self) -> anyhow::Result<ObjectReference> {
        let effects = self.create_abstract_account().await?;
        Ok(abstract_account_from_all_changed_objects(
            &effects.all_changed_objects(),
        ))
    }

    /// Creates an extra AA with the specified parameters (not stored in
    /// `aa_ref`) and returns its object ref.
    /// This requires if it is necessary to create more AAs in a test.
    async fn create_extra_abstract_account_with(
        &self,
        authenticate_fn_name: &str,
    ) -> anyhow::Result<ObjectReference> {
        let (Some(owner), Some(aa_package_id), Some(aa_package_metadata_ref)) =
            (self.owner, self.aa_package_id, self.aa_package_metadata_ref)
        else {
            anyhow::bail!("Owner or authenticate function name or package id not set");
        };

        let effects = self
            .create_abstract_account_with(
                owner,
                authenticate_fn_name,
                aa_package_id,
                aa_package_metadata_ref,
            )
            .await?;
        Ok(abstract_account_from_all_changed_objects(
            &effects.all_changed_objects(),
        ))
    }

    /// Create an Abstract Account on the ledger with the specified parameters.
    async fn create_abstract_account_with(
        &self,
        owner: Address,
        authenticate_fn_name: &str,
        aa_package_id: ObjectId,
        aa_package_metadata_ref: ObjectReference,
    ) -> anyhow::Result<TransactionEffects> {
        let transaction = if let Some(transaction) = &self.aa_create_transaction {
            transaction.clone()
        } else {
            self.craft_create_abstract_account(
                owner,
                authenticate_fn_name,
                AA_CREATE_FN_NAME,
                aa_package_id,
                aa_package_metadata_ref,
            )
            .await?
        };

        let (effects, _) = self
            .test_cluster
            .execute_transaction_return_raw_effects(transaction)
            .await?;

        Ok(effects)
    }

    /// Create a free-access MoveAuthenticator for an explicit object reference
    /// (not necessarily the stored `aa_ref`).
    fn create_move_authenticator_for_free_access_for_ref(
        &self,
        aa_obj_ref: ObjectReference,
    ) -> anyhow::Result<UserSignature> {
        Ok(UserSignature::MoveAuthenticator(
            MoveAuthenticatorV1::new(
                vec![],
                vec![],
                SharedObjectReference::new(aa_obj_ref.object_id, aa_obj_ref.version, false),
            )
            .into(),
        ))
    }

    // Create the MoveAuthenticator for the Ed25519 signature authenticator for an
    // explicit object reference (not necessarily the stored `aa_ref`):
    // public fun authenticate_ed25519(
    //    self: &AbstractAccount,
    //    signature: vector<u8>,
    //    _: &AuthContext,
    //    ctx: &TxContext,
    fn create_move_authenticator_for_ed25519_for_ref(
        &self,
        aa_obj_ref: ObjectReference,
        tx_digest: &[u8; 32],
    ) -> anyhow::Result<UserSignature> {
        let Some(owner) = self.owner else {
            anyhow::bail!("Abstract account not created yet");
        };
        let signature = self
            .test_cluster
            .wallet
            .config()
            .keystore()
            .sign_hashed(&owner, tx_digest)?;
        Self::move_authenticator_from_ed25519_sig(aa_obj_ref, signature)
    }

    /// Create the MoveAuthenticator for the ed25519 authenticator that verifies
    /// against `auth_ctx.signing_digest()`. Uses `sign_secure` which signs
    /// `blake2b256(intent || bcs(Transaction))` — exactly what
    /// `signing_digest` returns on the Move side.
    fn create_move_authenticator_for_ed25519_via_signing_digest(
        &self,
        tx: &Transaction,
    ) -> anyhow::Result<UserSignature> {
        let Some(aa_ref) = self.aa_ref else {
            anyhow::bail!("Abstract account not created yet");
        };
        let Some(owner) = self.owner else {
            anyhow::bail!("Abstract account not created yet");
        };
        let signature = self.test_cluster.wallet.config().keystore().sign_secure(
            &owner,
            tx,
            Intent::iota_transaction(),
        )?;
        Self::move_authenticator_from_ed25519_sig(aa_ref, signature)
    }

    /// Build a `UserSignature::MoveAuthenticator` from a raw ed25519
    /// `SimpleSignature` and the abstract-account object reference.
    fn move_authenticator_from_ed25519_sig(
        aa_obj_ref: ObjectReference,
        signature: SimpleSignature,
    ) -> anyhow::Result<UserSignature> {
        let hex_encoded_signature: String = Hex::encode(signature.to_bytes())
            .chars()
            .skip(2) // flag prefix length
            .take(Ed25519Signature::LENGTH * 2)
            .collect();
        let signature_call_arg = CallArg::Pure(bcs::to_bytes(&hex_encoded_signature)?);
        Ok(UserSignature::MoveAuthenticator(
            MoveAuthenticatorV1::new(
                vec![signature_call_arg],
                vec![],
                SharedObjectReference::new(aa_obj_ref.object_id, aa_obj_ref.version, false),
            )
            .into(),
        ))
    }

    async fn execute_and_check_tx_correctness(
        &self,
        tx: TransactionEnvelope,
    ) -> anyhow::Result<()> {
        // `execute_transaction` panics unless execution succeeded on the
        // fullnode.
        self.test_cluster.execute_transaction(tx).await;
        Ok(())
    }

    /// Runs the given validator's signing checks in process.
    ///
    /// Unlike [`Self::handle_tx`] this needs no network, so it still works
    /// after that validator has been restarted — restarting leaves the
    /// fullnode's cached authority clients pointing at dead connections.
    async fn handle_tx_in_process(
        &self,
        authority: &AuthorityName,
        tx: TransactionEnvelope,
    ) -> Result<HandleTransactionResponse, IotaError> {
        self.test_cluster
            .swarm
            .node(authority)
            .unwrap()
            .get_node_handle()
            .unwrap()
            .with_async(|node| async move {
                let state = node.state();
                let epoch_store = state.epoch_store_for_testing();
                let tx = epoch_store.verify_transaction(tx)?;
                state.handle_transaction(&epoch_store, tx).await
            })
            .await
    }

    /// The error the first validator rejects `tx` with at admission: through
    /// `handle_transaction` with the certificate flow, through `submit_tx`
    /// with the P-COOL flow.
    async fn admission_error(&self, pcool: bool, tx: TransactionEnvelope) -> IotaError {
        let validator = self.test_cluster.get_validator_pubkeys()[0];
        if pcool {
            self.test_cluster
                .submit_tx_expecting_rejection(&validator, tx)
                .await
        } else {
            self.handle_tx(tx).await.unwrap_err()
        }
    }

    /// Like [`Self::admission_error`] for the given validator, which may have
    /// been restarted.
    async fn admission_error_on(
        &self,
        validator: &AuthorityName,
        pcool: bool,
        tx: TransactionEnvelope,
    ) -> IotaError {
        if pcool {
            self.test_cluster
                .submit_tx_expecting_rejection(validator, tx)
                .await
        } else {
            self.handle_tx_in_process(validator, tx).await.unwrap_err()
        }
    }

    // -----------------------------------------------
    // --- Built-in authenticator helpers ------------
    // -----------------------------------------------

    /// Publishes the AA package (assumed already done via
    /// `init_builtin_abstract_account_state`), then creates an
    /// `AbstractAccount` shared object backed by a built-in authenticator.
    ///
    /// `scheme` and `raw_bytes` are passed directly to Move's
    /// `public_key::create`.
    async fn setup_builtin_account(
        &mut self,
        scheme: SignatureScheme,
        raw_bytes: Vec<u8>,
    ) -> anyhow::Result<()> {
        let transaction = self
            .craft_create_builtin_account(scheme, &raw_bytes)
            .await?;
        let (effects, _) = self
            .test_cluster
            .execute_transaction_return_raw_effects(transaction)
            .await?;
        self.aa_ref = Some(abstract_account_from_all_changed_objects(
            &effects.all_changed_objects(),
        ));
        Ok(())
    }

    /// Craft a signed transaction that calls
    /// `builtin_keyed_aa::create` with the given public key.
    async fn craft_create_builtin_account(
        &self,
        scheme: SignatureScheme,
        raw_bytes: &[u8],
    ) -> anyhow::Result<TransactionEnvelope> {
        let Some(aa_package_id) = self.aa_package_id else {
            anyhow::bail!("AA package id not set — call init_builtin_abstract_account_state first");
        };

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            let public_key = move_public_key_arg(&mut builder, scheme, raw_bytes)?;
            builder.programmable_move_call(
                aa_package_id,
                Identifier::new(AA_BUILTIN_MODULE_NAME)?,
                Identifier::new(AA_BUILTIN_CREATE_FN)?,
                vec![],
                vec![public_key],
            );
            builder.finish()
        };

        let tx_data = self
            .test_cluster
            .test_transaction_builder()
            .await
            .programmable(pt)
            .build();
        Ok(self.test_cluster.wallet.sign_transaction(&tx_data))
    }

    // -----------------------------------------------
    // --- SmartAccount helpers ----------------------
    // -----------------------------------------------

    /// Creates a `SmartAccount` with the built-in authenticator and `kp`'s
    /// public key, and returns the reference it was created with.
    async fn create_builtin_smart_account(
        &self,
        kp: &SimpleKeypair,
    ) -> anyhow::Result<ObjectReference> {
        let transaction = self.craft_create_builtin_smart_account(kp).await?;
        let (effects, _) = self
            .test_cluster
            .execute_transaction_return_raw_effects(transaction)
            .await?;
        Ok(abstract_account_from_all_changed_objects(
            &effects.all_changed_objects(),
        ))
    }

    /// Crafts a transaction, sent and signed by address 0 of the test
    /// cluster, that creates a `SmartAccount` through
    /// `smart_account_builtin_authenticator::builder_v1` and `smart_account::build_v1`
    /// with `kp`'s public key and `kp`'s key proof.
    async fn craft_create_builtin_smart_account(
        &self,
        kp: &SimpleKeypair,
    ) -> anyhow::Result<TransactionEnvelope> {
        let pk = kp.public_key();
        let create_account_pt = |key_proof: Vec<u8>| -> anyhow::Result<ProgrammableTransaction> {
            let mut builder = ProgrammableTransactionBuilder::new();
            let arguments = vec![
                move_public_key_arg(&mut builder, pk.scheme(), pk.as_ref())?,
                builder.pure(key_proof)?,
                builder.pure(KEY_PROOF_VALID_UNTIL_EPOCH)?,
            ];
            let account_builder = builder.programmable_move_call(
                IOTA_FRAMEWORK_PACKAGE_ID,
                Identifier::from_static("smart_account_builtin_authenticator"),
                Identifier::from_static("builder_v1"),
                vec![],
                arguments,
            );
            builder.programmable_move_call(
                IOTA_FRAMEWORK_PACKAGE_ID,
                Identifier::from_static("smart_account"),
                Identifier::from_static("build_v1"),
                vec![],
                vec![account_builder],
            );
            Ok(builder.finish())
        };
        let sender = self.test_cluster.get_address_0();
        let rgp = self.test_cluster.get_reference_gas_price().await;
        let gas = self
            .test_cluster
            .fund_address_and_return_gas(rgp, Some(20_000_000_000), sender)
            .await;
        let unsigned_tx = self
            .craft_tx_from_pt(create_account_pt(vec![])?, gas, sender, None)
            .await?;
        let key_proof = self.sign_key_proof(kp, &unsigned_tx, sender, true)?;
        let tx_data = self
            .craft_tx_from_pt(create_account_pt(key_proof)?, gas, sender, None)
            .await?;
        Ok(self.test_cluster.wallet.sign_transaction(&tx_data))
    }

    /// Returns `kp`'s key proof for attaching its key to `account` in `tx`,
    /// valid until `KEY_PROOF_VALID_UNTIL_EPOCH`: its signature, as an IOTA
    /// personal message, of the key proof text. `new_account` tells whether
    /// `tx` creates the account; then `account` is the sender of `tx`.
    ///
    /// The nonce in the text comes from the gas payment of `tx` only, so `tx`
    /// may be built with an empty proof.
    fn sign_key_proof(
        &self,
        kp: &SimpleKeypair,
        tx: &Transaction,
        account: Address,
        new_account: bool,
    ) -> anyhow::Result<Vec<u8>> {
        let chain_identifier: [u8; 32] = *self
            .test_cluster
            .swarm
            .config()
            .genesis
            .checkpoint()
            .digest()
            .bytes();
        let nonce = tx
            .nonce()
            .ok_or_else(|| anyhow::anyhow!("a transaction with a gas coin has a nonce"))?;
        let message = key_proof_message_v1(
            &chain_identifier,
            &account,
            new_account,
            &nonce,
            KEY_PROOF_VALID_UNTIL_EPOCH,
        );
        let signature: SimpleSignature =
            kp.sign(&PersonalMessage(message.as_bytes().into()).signing_digest());
        Ok(UserSignature::Simple(signature).to_bytes())
    }

    /// Crafts an unsigned transaction, sent by the `SmartAccount` `account` and
    /// paid with `gas`, that replaces the account's public key with `new_kp`'s
    /// through `smart_account_builtin_authenticator::rotate_public_key`, with
    /// `new_kp`'s key proof.
    async fn craft_smart_account_public_key_rotation(
        &self,
        account: ObjectReference,
        new_kp: &SimpleKeypair,
        gas: ObjectReference,
    ) -> anyhow::Result<Transaction> {
        let sender: Address = account.object_id.into();
        let new_pk = new_kp.public_key();
        let rotate_pt = |key_proof: Vec<u8>| -> anyhow::Result<ProgrammableTransaction> {
            let mut builder = ProgrammableTransactionBuilder::new();
            let arguments = vec![
                builder.obj(CallArg::Shared(SharedObjectReference::new(
                    account.object_id,
                    account.version,
                    true,
                )))?,
                move_public_key_arg(&mut builder, new_pk.scheme(), new_pk.as_ref())?,
                builder.pure(key_proof)?,
                builder.pure(KEY_PROOF_VALID_UNTIL_EPOCH)?,
            ];
            builder.programmable_move_call(
                IOTA_FRAMEWORK_PACKAGE_ID,
                Identifier::from_static("smart_account_builtin_authenticator"),
                Identifier::from_static("rotate_public_key"),
                vec![],
                arguments,
            );
            Ok(builder.finish())
        };
        let unsigned_tx = self
            .craft_tx_from_pt(rotate_pt(vec![])?, gas, sender, None)
            .await?;
        let key_proof = self.sign_key_proof(new_kp, &unsigned_tx, sender, false)?;
        self.craft_tx_from_pt(rotate_pt(key_proof)?, gas, sender, None)
            .await
    }

    /// Crafts an unsigned transaction, sent by the `SmartAccount` `account` and
    /// paid with `gas`, that replaces the account's built-in authenticator
    /// with the free-access authenticator of the package `package_id` through
    /// `smart_account_builtin_authenticator::rotate_to_custom_authenticator_v1`,
    /// which detaches the account's public key.
    #[cfg(msim)]
    async fn craft_smart_account_rotation_to_custom_authenticator(
        &self,
        account: ObjectReference,
        package_id: ObjectId,
        gas: ObjectReference,
    ) -> anyhow::Result<Transaction> {
        let metadata_ref = self
            .test_cluster
            .get_latest_object_ref(&move_package::derive_package_metadata_id(package_id))
            .await;
        let mut builder = ProgrammableTransactionBuilder::new();
        let account_arg = builder.obj(CallArg::Shared(SharedObjectReference::new(
            account.object_id,
            account.version,
            true,
        )))?;
        let authenticator = free_access_authenticator_arg(&mut builder, metadata_ref)?;
        builder.programmable_move_call(
            IOTA_FRAMEWORK_PACKAGE_ID,
            Identifier::from_static("smart_account_builtin_authenticator"),
            Identifier::from_static("rotate_to_custom_authenticator_v1"),
            vec![],
            vec![account_arg, authenticator],
        );
        self.craft_tx_from_pt(builder.finish(), gas, account.object_id.into(), None)
            .await
    }

    /// Publishes the package with a custom authenticator for `SmartAccount`.
    #[cfg(msim)]
    async fn publish_smart_account_free_access_package(&mut self) -> ObjectId {
        let path = [
            env!("CARGO_MANIFEST_DIR"),
            SMART_ACCOUNT_FREE_ACCESS_PACKAGE_PATH,
        ]
        .iter()
        .collect();
        publish_package(self.test_cluster.wallet(), path)
            .await
            .object_id
    }

    /// Publishes the `large_object` package and freezes `count` `LargeObject`s,
    /// each holding [`LARGE_OBJECT_CHUNKS`] chunks of
    /// [`LARGE_OBJECT_CHUNK_SIZE`] bytes, in one transaction sent by address 0
    /// of the test cluster. Returns their references.
    #[cfg(msim)]
    async fn freeze_large_objects(&mut self, count: usize) -> anyhow::Result<Vec<ObjectReference>> {
        let path = [env!("CARGO_MANIFEST_DIR"), LARGE_OBJECT_PACKAGE_PATH]
            .iter()
            .collect();
        let package_id = publish_package(self.test_cluster.wallet(), path)
            .await
            .object_id;
        let mut builder = ProgrammableTransactionBuilder::new();
        let chunk = builder.pure(vec![0u8; LARGE_OBJECT_CHUNK_SIZE])?;
        let copies = builder.pure(LARGE_OBJECT_CHUNKS)?;
        for _ in 0..count {
            builder.programmable_move_call(
                package_id,
                Identifier::from_static("large_object"),
                Identifier::from_static("freeze_new"),
                vec![],
                vec![chunk, copies],
            );
        }
        let tx = self
            .test_cluster
            .test_transaction_builder()
            .await
            .programmable(builder.finish())
            .with_gas_budget(FREEZE_LARGE_OBJECTS_GAS_BUDGET)
            .build();
        let effects = self.test_cluster.sign_and_execute_transaction(&tx).await;
        let large_objects = effects
            .all_changed_objects()
            .into_iter()
            .filter_map(|(changed, kind)| {
                matches!(
                    (changed.owner(), kind),
                    (Owner::Immutable, WriteKind::Create)
                )
                .then_some(*changed.reference())
            })
            .collect::<Vec<_>>();
        anyhow::ensure!(
            large_objects.len() == count,
            "expected {count} frozen objects, got {large_objects:?}"
        );

        Ok(large_objects)
    }

    /// Crafts a signed transaction that creates a `SmartAccount` through
    /// `smart_account::builder_v1` and `smart_account::build_v1`, with the
    /// free-access authenticator of the package `package_id`.
    #[cfg(msim)]
    async fn craft_create_custom_authenticator_smart_account(
        &self,
        package_id: ObjectId,
    ) -> anyhow::Result<TransactionEnvelope> {
        let metadata_ref = self
            .test_cluster
            .get_latest_object_ref(&move_package::derive_package_metadata_id(package_id))
            .await;
        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            let authenticator = free_access_authenticator_arg(&mut builder, metadata_ref)?;
            let account_builder = builder.programmable_move_call(
                IOTA_FRAMEWORK_PACKAGE_ID,
                Identifier::from_static("smart_account"),
                Identifier::from_static("builder_v1"),
                vec![],
                vec![authenticator],
            );
            builder.programmable_move_call(
                IOTA_FRAMEWORK_PACKAGE_ID,
                Identifier::from_static("smart_account"),
                Identifier::from_static("build_v1"),
                vec![],
                vec![account_builder],
            );
            builder.finish()
        };
        let tx_data = self
            .test_cluster
            .test_transaction_builder()
            .await
            .programmable(pt)
            .build();
        Ok(self.test_cluster.wallet.sign_transaction(&tx_data))
    }

    /// Funds the account `account` with a gas coin and a coin to send, and
    /// returns a transfer of that coin to a random address sent by the
    /// account, together with the gas coin it pays with.
    async fn smart_account_transfer(
        &self,
        account: ObjectReference,
    ) -> anyhow::Result<(Transaction, ObjectReference)> {
        let sender: Address = account.object_id.into();
        let rgp = self.test_cluster.get_reference_gas_price().await;
        let gas = self
            .test_cluster
            .fund_address_and_return_gas(rgp, Some(20_000_000_000), sender)
            .await;
        let coin = self
            .test_cluster
            .fund_address_and_return_gas(rgp, Some(1_000_000), sender)
            .await;
        let pt = self.craft_object_transfer(coin, Address::random())?;
        let tx_data = self.craft_tx_from_pt(pt, gas, sender, None).await?;
        Ok((tx_data, gas))
    }

    async fn handle_tx(
        &self,
        tx: TransactionEnvelope,
    ) -> Result<HandleTransactionResponse, IotaError> {
        let aggregator = self.test_cluster.authority_aggregator();
        aggregator
            .authority_clients
            .values()
            .next()
            .unwrap()
            .authority_client()
            .handle_transaction(tx, Some(SocketAddr::new([127, 0, 0, 1].into(), 0)))
            .await
    }
}

// ---------------------------------------------------
// --- Utilities -------------------------------------
// ---------------------------------------------------

/// Asserts that `error` is a `MoveAuthentication` failure wrapping an abort
/// with `error_code` raised in `module::function`. For an abort raised with a
/// `#[error]` constant, `error_code` is the code encoded in the abort code.
fn assert_move_authentication_abort(error: &str, module: &str, function: &str, error_code: u64) {
    assert!(
        error.starts_with("MoveAuthentication: Move authentication failed: Move Runtime Abort."),
        "Expected a MoveAuthentication error wrapping a Move abort, got: {error}"
    );
    assert!(
        error.contains(&format!("::{module}::{function} ")),
        "Expected an abort in `{module}::{function}`, got: {error}"
    );
    let abort_code = error
        .split("Abort Code: ")
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|code| code.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("Expected an abort code in error, got: {error}"));
    let actual_error_code = ErrorBitset::from_u64(abort_code)
        .and_then(|bitset| bitset.error_code())
        .map_or(abort_code, u64::from);
    assert_eq!(
        actual_error_code, error_code,
        "Unexpected abort code in error: {error}"
    );
}

fn abstract_account_type_tag(aa_package_id: &ObjectId) -> TypeTag {
    TypeTag::from_str(format!("{aa_package_id}::{AA_MODULE_NAME}::{AA_ACCOUNT_NAME}").as_str())
        .unwrap()
}

fn delayed_abstract_account_type_tag(aa_package_id: &ObjectId) -> TypeTag {
    TypeTag::from_str(
        format!("{aa_package_id}::{AA_DELAYED_MODULE_NAME}::{AA_DELAYED_ACCOUNT_NAME}").as_str(),
    )
    .unwrap()
}

fn abstract_account_from_all_changed_objects(
    all_changed_objects: &[(OwnedObjectReference, WriteKind)],
) -> ObjectReference {
    // Extract the only created shared or immutable object which is the abstract
    // account. The other object the creation transaction writes is the
    // authenticator function ref, which is owned by the account object.
    *all_changed_objects
        .iter()
        .find_map(|(changed, kind)| {
            matches!(
                (changed.owner(), kind),
                (Owner::Shared(_) | Owner::Immutable, WriteKind::Create)
            )
            .then_some(changed.reference())
        })
        .expect("Expected a shared or immutable object in the transaction response")
}

// ---------------------------------------------------
// --- Built-in authenticator utilities --------------
// ---------------------------------------------------

/// Waits until the fullnode lists exactly `expected` for `public_key`, both
/// through gRPC `ListSmartAccountsByKey` and through JSON-RPC
/// `iotax_getSmartAccounts`. The index follows the fullnode's executed
/// checkpoints, so it can lag a transaction the test just executed.
async fn wait_for_smart_accounts_by_key(
    test_cluster: &TestCluster,
    public_key: &iota_sdk_types::PublicKey,
    expected: &[ObjectId],
) {
    let grpc_client = test_cluster.grpc_client();
    let key_id = smart_account_key_id(public_key);
    let mut listed = Vec::new();
    let mut listed_by_json_rpc = Vec::new();
    let found = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            listed = grpc_client
                .smart_account_ids_by_key(public_key)
                .collect(100)
                .await
                .expect("ListSmartAccountsByKey must succeed")
                .into_inner();
            listed_by_json_rpc = test_cluster
                .rpc_client()
                .get_smart_accounts(key_id, None, Some(100))
                .await
                .expect("iotax_getSmartAccounts must succeed")
                .data;
            if listed == expected && listed_by_json_rpc == expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    })
    .await;
    assert!(
        found.is_ok(),
        "ListSmartAccountsByKey listed {listed:?} and iotax_getSmartAccounts listed \
         {listed_by_json_rpc:?}, expected {expected:?}"
    );
}

/// The `key_id` that `iotax_getSmartAccounts` takes for `public_key`: the
/// Blake2b-256 hash of the scheme flag followed by the raw key bytes.
fn smart_account_key_id(public_key: &iota_sdk_types::PublicKey) -> iota_sdk_types::Digest {
    let mut hasher = iota_types::crypto::DefaultHash::default();
    hasher.update([public_key.scheme().to_u8()]);
    hasher.update(public_key.as_ref());
    iota_sdk_types::Digest::new(hasher.finalize().digest)
}

/// Sign `tx_data` with the intent message using `kp` and wrap the resulting
/// `UserSignature` wire bytes in a `MoveAuthenticator` that authenticates
/// against `aa_ref`.
fn builtin_sig_for_keypair(
    kp: &SimpleKeypair,
    tx_data: &Transaction,
    aa_ref: ObjectReference,
) -> anyhow::Result<UserSignature> {
    let intent_msg = IntentMessage::new(Intent::iota_transaction(), tx_data.clone());
    let sig: SimpleSignature = kp.sign(&intent_msg.signing_digest());
    let wire_bytes = UserSignature::Simple(sig).to_bytes();
    let object_arg = SharedObjectReference::new(aa_ref.object_id, aa_ref.version, false);
    Ok(UserSignature::MoveAuthenticator(
        MoveAuthenticatorV1::new(
            vec![CallArg::Pure(bcs::to_bytes(&wire_bytes)?)],
            vec![],
            object_arg,
        )
        .into(),
    ))
}

/// Adds the command that builds the `AuthenticatorFunctionRefV1<SmartAccount>`
/// of the free-access authenticator to `builder`, and returns its result.
/// `metadata_ref` is the `PackageMetadata` of the package with that
/// authenticator.
#[cfg(msim)]
fn free_access_authenticator_arg(
    builder: &mut ProgrammableTransactionBuilder,
    metadata_ref: ObjectReference,
) -> anyhow::Result<Argument> {
    let arguments = vec![
        builder.obj(CallArg::ImmutableOrOwned(metadata_ref))?,
        builder.pure(SMART_ACCOUNT_FREE_ACCESS_MODULE_NAME)?,
        builder.pure(SMART_ACCOUNT_FREE_ACCESS_FN_NAME)?,
    ];
    Ok(builder.programmable_move_call(
        IOTA_FRAMEWORK_PACKAGE_ID,
        Identifier::from_static("authenticator_function"),
        Identifier::from_static("create_auth_function_ref_v1"),
        vec![TypeTag::from_str("0x2::smart_account::SmartAccount")?],
        arguments,
    ))
}

/// Panics unless the test cluster's fullnode runs the P-COOL flow.
fn assert_pcool_flow_on(test_cluster: &TestCluster) {
    assert!(
        test_cluster.fullnode_handle.iota_node.with(|node| {
            node.state()
                .epoch_store_for_testing()
                .protocol_config()
                .enable_pcool_flow()
        }),
        "the test must run with the P-COOL flow on"
    );
}

/// Submits `tx` to every validator and checks that each one refuses it because
/// the built-in authenticator found its signature invalid, that no node
/// executed it, and that its gas coin `gas` is unchanged.
async fn assert_refused_for_an_invalid_builtin_signature(
    test_cluster: &TestCluster,
    tx: TransactionEnvelope,
    gas: ObjectReference,
) -> anyhow::Result<()> {
    use iota_core::authority_client::validator_v2::ValidatorV2API;
    use iota_types::{base_types::ConciseableName, messages_grpc::TxStatusUpdate};

    let client_ip = SocketAddr::new([127, 0, 0, 1].into(), 0);
    let aggregator = test_cluster.authority_aggregator();
    for (name, client) in aggregator.authority_clients.iter() {
        let answer = client
            .authority_client()
            .submit_tx(vec![tx.clone()], Some(client_ip))
            .await?;
        let [
            (
                _,
                TxStatusUpdate::Rejected {
                    error: IotaError::MoveAuthenticatorExecutionFailure { error },
                },
            ),
        ] = answer.as_slice()
        else {
            anyhow::bail!(
                "validator {} must refuse the transaction for its signature, got {answer:?}",
                name.concise()
            );
        };
        assert_move_authentication_abort(
            error,
            BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.as_str(),
            BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME.as_str(),
            INVALID_SIGNATURE_ERROR_CODE,
        );
    }
    for handle in test_cluster.all_node_handles() {
        anyhow::ensure!(
            handle.with(|node| {
                node.state()
                    .get_transaction_cache_reader()
                    .get_executed_effects(tx.digest())
                    .is_none()
            }),
            "a refused transaction must not execute"
        );
    }
    anyhow::ensure!(
        test_cluster.get_latest_object_ref(&gas.object_id).await == gas,
        "nobody must pay for a refused transaction"
    );
    Ok(())
}

/// Adds the commands that build the Move `PublicKey` of `scheme` and
/// `raw_bytes` to `builder`, and returns their result.
///
/// Pure arguments can only carry primitives and `vector<u8>`, so the key is
/// built by `signature_scheme::<scheme>()` and `public_key::create()` in the
/// PTB.
fn move_public_key_arg(
    builder: &mut ProgrammableTransactionBuilder,
    scheme: SignatureScheme,
    raw_bytes: &[u8],
) -> anyhow::Result<Argument> {
    let scheme_fn = match scheme {
        SignatureScheme::Ed25519 => "ed25519",
        SignatureScheme::Secp256k1 => "secp256k1",
        SignatureScheme::Secp256r1 => "secp256r1",
        SignatureScheme::Multisig => "multisig",
        SignatureScheme::PasskeyAuthenticator => "passkey",
        _ => anyhow::bail!("Unsupported scheme for built-in account: {scheme:?}"),
    };
    let scheme_arg = builder.programmable_move_call(
        IOTA_FRAMEWORK_PACKAGE_ID,
        Identifier::new("signature_scheme")?,
        Identifier::new(scheme_fn)?,
        vec![],
        vec![],
    );
    let raw_arg = builder.pure(raw_bytes.to_vec())?;
    Ok(builder.programmable_move_call(
        IOTA_FRAMEWORK_PACKAGE_ID,
        Identifier::new("public_key")?,
        Identifier::new("create")?,
        vec![],
        vec![scheme_arg, raw_arg],
    ))
}

/// Asserts that `err` is a `MoveAuthentication` failure whose message contains
/// `expected`.
fn assert_move_authentication_failure(err: &IotaError, expected: &str) {
    let IotaError::MoveAuthenticatorExecutionFailure { error } = err else {
        panic!("Expected MoveAuthenticatorExecutionFailure, got: {err:?}");
    };
    assert!(
        error.starts_with("MoveAuthentication: Move authentication failed: ")
            && error.contains(expected),
        "Expected a MoveAuthentication error containing `{expected}`, got: {error}"
    );
}

/// Creates a built-in Ed25519 account for a key drawn from `seed` and a funded
/// transaction sent by it.
async fn setup_builtin_ed25519_tx(
    seed: [u8; 32],
) -> anyhow::Result<(TestEnvironment, SimpleKeypair, Transaction, ObjectReference)> {
    let mut test_env = TestEnvironment::new().await;
    test_env.init_builtin_abstract_account_state().await;

    let kp = SimpleKeypair::from(Ed25519PrivateKey::random_with(StdRng::from_seed(seed)));
    test_env
        .setup_builtin_account(kp.public_key().scheme(), kp.public_key().as_ref().to_vec())
        .await?;
    let aa_ref = test_env.aa_ref.unwrap();
    let aa_sender: Address = aa_ref.object_id.into();

    let rgp = test_env.test_cluster.get_reference_gas_price().await;
    let aa_gas = test_env
        .test_cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), aa_sender)
        .await;

    let pt = test_env.craft_aa_simple_ptb(AA_MODULE_NAME)?;
    let tx_data = test_env
        .craft_tx_from_pt(pt, aa_gas, aa_sender, None)
        .await?;
    Ok((test_env, kp, tx_data, aa_ref))
}

/// Returns the signature call argument of a built-in authenticator: the
/// BCS-encoded `UserSignature` wire bytes of `kp`'s signature of `tx_data`.
fn builtin_signature_arg(kp: &SimpleKeypair, tx_data: &Transaction) -> anyhow::Result<CallArg> {
    let intent_msg = IntentMessage::new(Intent::iota_transaction(), tx_data.clone());
    let sig: SimpleSignature = kp.sign(&intent_msg.signing_digest());
    Ok(CallArg::Pure(bcs::to_bytes(
        &UserSignature::Simple(sig).to_bytes(),
    )?))
}

/// Returns `tx_data` authenticated by a `MoveAuthenticator` for the shared
/// account `aa_ref` with the given call and type arguments.
fn builtin_authenticated_tx(
    tx_data: &Transaction,
    aa_ref: ObjectReference,
    call_args: Vec<CallArg>,
    type_args: Vec<TypeTag>,
) -> TransactionEnvelope {
    let authenticator = UserSignature::MoveAuthenticator(
        MoveAuthenticatorV1::new(
            call_args,
            type_args,
            SharedObjectReference::new(aa_ref.object_id, aa_ref.version, false),
        )
        .into(),
    );
    TransactionEnvelope::new(SenderSignedTransaction::new(
        tx_data.clone(),
        vec![authenticator],
    ))
}

// ---------------------------------------------------
// --- Passkey test helper ---------------------------
// ---------------------------------------------------

/// Minimal `UserValidationMethod` that always approves — used by the mock
/// WebAuthn client in `test_builtin_passkey_authenticator`.
struct AlwaysApprove;

#[async_trait::async_trait]
impl UserValidationMethod for AlwaysApprove {
    type PasskeyItem = Passkey;

    async fn check_user<'a>(
        &self,
        _credential: Option<&'a Self::PasskeyItem>,
        _presence: bool,
        _verification: bool,
    ) -> Result<UserCheck, Ctap2Error> {
        Ok(UserCheck {
            presence: true,
            verification: true,
        })
    }

    fn is_verification_enabled(&self) -> Option<bool> {
        Some(true)
    }

    fn is_presence_enabled(&self) -> bool {
        true
    }
}
