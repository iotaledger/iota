// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, hash_map::DefaultHasher},
    hash::Hasher,
    str::FromStr,
};

use fastcrypto::traits::{AggregateAuthenticator, KeyPair};
use iota_protocol_config::{Chain, ProtocolVersion};
use iota_sdk_crypto::{
    Signer, ed25519::Ed25519PrivateKey, secp256k1::Secp256k1PrivateKey,
    secp256r1::Secp256r1PrivateKey, simple::SimpleKeypair,
};
use iota_sdk_types::{
    Address, ExecutionStatus, GasCostSummary, GasPayment, MoveAuthenticatorV1, Owner,
    SharedObjectReference, SignatureScheme, StructTag, TransactionDenyRulesUpdate,
    TransactionDenyRulesUpdateV2, TransactionEventsDigest, crypto::SimpleSignature, deny_switches,
};
use roaring::RoaringBitmap;

use super::*;
use crate::{
    base_types::random_object_ref,
    committee::Committee,
    crypto::{
        AccountPrivateKey, AuthorityKeyPair, AuthorityPublicKeyBytes, AuthoritySignInfoTrait,
        IotaAuthoritySignature, PublicKey, VerificationObligation,
        bcs_signable_test::{Foo, get_obligation_input},
        get_key_pair,
    },
    effects::{SignedTransactionEffects, TestEffectsBuilder, TransactionEffectsAPIForTesting},
    transaction::SenderSignedTransactionAPI,
    utils::{
        assert_size_limit_err, blake2b256_of_sig, make_move_authenticator_sig,
        make_move_authenticator_tx, make_move_authenticator_tx_with_inconsistent_shared_input,
        make_passkey_authenticator_sig, make_sponsored_move_authenticator_tx,
        make_sponsored_regular_sig_tx, make_transaction, make_transaction_data,
        make_upgraded_multisig_tx, ptb_above_max_tx_size, ptb_with_pure_inputs,
    },
};

/// The signature checks the newest protocol version applies.
fn latest_verify_params() -> VerifyParams {
    VerifyParams::from_protocol_config(&ProtocolConfig::get_for_max_version_UNSAFE())
}

#[test]
fn test_signed_values() {
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();
    // TODO: refactor this test to not reuse the same keys for user and authority
    // signing
    let (_a1, sec1): (_, AuthorityKeyPair) = get_key_pair();
    let (_a2, sec2): (_, AuthorityKeyPair) = get_key_pair();
    let (_a3, sec3): (_, AuthorityKeyPair) = get_key_pair();
    let (a_sender, sender_sec): (_, AccountPrivateKey) = get_key_pair();
    let sender_sec2 = AccountPrivateKey::random();

    authorities.insert(
        // address
        AuthorityPublicKeyBytes::from(sec1.public()),
        // voting right
        1,
    );
    authorities.insert(
        // address
        AuthorityPublicKeyBytes::from(sec2.public()),
        // voting right
        0,
    );
    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities);
    let gas_price = 10;
    let transaction = TransactionEnvelope::from_data_and_signer(
        Transaction::new_transfer(
            _a2,
            random_object_ref(),
            a_sender,
            random_object_ref(),
            TEST_ONLY_GAS_UNIT_FOR_TRANSFER * gas_price,
            gas_price,
        ),
        vec![&sender_sec],
    )
    .try_into_verified_for_testing(&latest_verify_params())
    .unwrap();

    let bad_transaction =
        VerifiedTransaction::new_unchecked(TransactionEnvelope::from_data_and_signer(
            Transaction::new_transfer(
                _a2,
                random_object_ref(),
                a_sender,
                random_object_ref(),
                TEST_ONLY_GAS_UNIT_FOR_TRANSFER * gas_price,
                gas_price,
            ),
            vec![&sender_sec2],
        ));

    let v = SignedTransaction::new(
        committee.epoch(),
        transaction.clone().into_message(),
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );
    assert!(
        v.try_into_verified_for_testing(&committee, &latest_verify_params())
            .is_ok()
    );

    let v = SignedTransaction::new(
        committee.epoch(),
        transaction.clone().into_message(),
        &sec2,
        AuthorityPublicKeyBytes::from(sec2.public()),
    );
    assert!(
        v.try_into_verified_for_testing(&committee, &latest_verify_params())
            .is_err()
    );

    let v = SignedTransaction::new(
        committee.epoch(),
        transaction.into_message(),
        &sec3,
        AuthorityPublicKeyBytes::from(sec3.public()),
    );
    assert!(
        v.try_into_verified_for_testing(&committee, &latest_verify_params())
            .is_err()
    );

    let v = SignedTransaction::new(
        committee.epoch(),
        bad_transaction.into_message(),
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );
    assert!(
        v.try_into_verified_for_testing(&committee, &latest_verify_params())
            .is_err()
    );
}

#[test]
fn test_certificates() {
    let (_a1, sec1): (_, AuthorityKeyPair) = get_key_pair();
    let (a2, sec2): (_, AuthorityKeyPair) = get_key_pair();
    let (_a3, sec3): (_, AuthorityKeyPair) = get_key_pair();
    let (a_sender, sender_sec): (_, AccountPrivateKey) = get_key_pair();

    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();
    authorities.insert(
        // address
        AuthorityPublicKeyBytes::from(sec1.public()),
        // voting right
        1,
    );
    authorities.insert(
        // address
        AuthorityPublicKeyBytes::from(sec2.public()),
        // voting right
        1,
    );
    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities);
    let gas_price = 10;
    let transaction = TransactionEnvelope::from_data_and_signer(
        Transaction::new_transfer(
            a2,
            random_object_ref(),
            a_sender,
            random_object_ref(),
            TEST_ONLY_GAS_UNIT_FOR_TRANSFER * gas_price,
            gas_price,
        ),
        vec![&sender_sec],
    )
    .try_into_verified_for_testing(&latest_verify_params())
    .unwrap();

    let v1 = SignedTransaction::new(
        committee.epoch(),
        transaction.clone().into_message(),
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );
    let v2 = SignedTransaction::new(
        committee.epoch(),
        transaction.clone().into_message(),
        &sec2,
        AuthorityPublicKeyBytes::from(sec2.public()),
    );
    let v3 = SignedTransaction::new(
        committee.epoch(),
        transaction.clone().into_message(),
        &sec3,
        AuthorityPublicKeyBytes::from(sec3.public()),
    );

    let mut sigs = vec![v1.auth_sig().clone()];
    assert!(
        CertifiedTransaction::new(transaction.clone().into_message(), sigs.clone(), &committee)
            .is_err()
    );
    sigs.push(v2.auth_sig().clone());
    let c =
        CertifiedTransaction::new(transaction.clone().into_message(), sigs, &committee).unwrap();
    assert!(
        c.verify_signatures_authenticated(&committee, &latest_verify_params(),)
            .is_ok()
    );

    let sigs = vec![v1.auth_sig().clone(), v3.auth_sig().clone()];

    assert!(CertifiedTransaction::new(transaction.into_message(), sigs, &committee).is_err());
}

#[test]
fn test_new_with_signatures() {
    let message: Foo = Foo("some data".to_string());
    let mut signatures: Vec<AuthoritySignInfo> = Vec::new();
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();

    for _ in 0..5 {
        let (_, sec): (_, AuthorityKeyPair) = get_key_pair();
        let name = AuthorityPublicKeyBytes::from(sec.public());
        signatures.push(AuthoritySignInfo::new(
            0,
            &message,
            Intent::iota_app(IntentScope::SenderSignedTransaction),
            name,
            &sec,
        ));
        authorities.insert(name, 1);
    }
    let (_, sec): (_, AuthorityKeyPair) = get_key_pair();
    authorities.insert(AuthorityPublicKeyBytes::from(sec.public()), 1);

    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities.clone());
    let quorum =
        AuthorityStrongQuorumSignInfo::new_from_auth_sign_infos(signatures.clone(), &committee)
            .unwrap();

    let sig_clone = signatures.clone();
    let mut alphabetical_authorities = sig_clone
        .iter()
        .map(|a| &a.authority)
        .collect::<Vec<&AuthorityName>>();
    alphabetical_authorities.sort();
    assert_eq!(
        quorum
            .authorities(&committee)
            .collect::<IotaResult<Vec<&AuthorityName>>>()
            .unwrap(),
        alphabetical_authorities
    );

    let (mut obligation, idx) = get_obligation_input(&message);
    assert!(
        quorum
            .add_to_verification_obligation(&committee, &mut obligation, idx)
            .is_ok()
    );
    assert!(obligation.verify_all().is_ok());
}

#[test]
fn test_handle_reject_malicious_signature() {
    let message: Foo = Foo("some data".to_string());
    let mut signatures: Vec<AuthoritySignInfo> = Vec::new();
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();

    for i in 0..5 {
        let (_, sec): (_, AuthorityKeyPair) = get_key_pair();
        let name = AuthorityPublicKeyBytes::from(sec.public());
        authorities.insert(name, 1);
        if i < 4 {
            signatures.push(AuthoritySignInfo::new(
                0,
                &Foo("some data".to_string()),
                Intent::iota_app(IntentScope::SenderSignedTransaction),
                name,
                &sec,
            ))
        };
    }

    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities.clone());
    let mut quorum =
        AuthorityStrongQuorumSignInfo::new_from_auth_sign_infos(signatures, &committee).unwrap();
    {
        let (_, sec): (_, AuthorityKeyPair) = get_key_pair();
        let sig = AuthoritySignature::new_secure(
            &IntentMessage::new(Intent::iota_transaction(), message.clone()),
            &committee.epoch,
            &sec,
        );
        quorum.signature.add_signature(sig).unwrap();
    }
    let (mut obligation, idx) = get_obligation_input(&message);
    assert!(
        quorum
            .add_to_verification_obligation(&committee, &mut obligation, idx)
            .is_ok()
    );
    assert!(obligation.verify_all().is_err());
}

#[test]
fn test_auth_sig_commit_to_wrong_epoch_id_fail() {
    let message: Foo = Foo("some data".to_string());
    let mut obligation = VerificationObligation::default();
    let idx = obligation.add_message(
        &message,
        0, // Obligation added with correct epoch id.
        Intent::iota_app(IntentScope::SenderSignedTransaction),
    );
    let (_, sec): (_, AuthorityKeyPair) = get_key_pair();

    // Auth signature commits to epoch 0 verifies ok.
    let sig = AuthoritySignature::new_secure(
        &IntentMessage::new(
            Intent::iota_app(IntentScope::SenderSignedTransaction),
            message.clone(),
        ),
        &0,
        &sec,
    );
    let res = obligation.add_signature_and_public_key(&sig, sec.public(), idx);
    assert!(res.is_ok());
    assert!(obligation.verify_all().is_ok());

    // Auth signature commits to epoch 1 fails to verify.
    let mut obligation = VerificationObligation::default();
    let idx1 = obligation.add_message(
        &message,
        0, // Obligation added with correct epoch id.
        Intent::iota_app(IntentScope::SenderSignedTransaction),
    );
    let sig1 = AuthoritySignature::new_secure(
        &IntentMessage::new(
            Intent::iota_app(IntentScope::SenderSignedTransaction),
            message.clone(),
        ),
        &1,
        &sec,
    );
    let res = obligation.add_signature_and_public_key(&sig1, sec.public(), idx1);
    assert!(res.is_ok());
    assert!(obligation.verify_all().is_err());
}

#[test]
fn test_bitmap_out_of_range() {
    let message: Foo = Foo("some data".to_string());
    let mut signatures: Vec<AuthoritySignInfo> = Vec::new();
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();
    for _ in 0..5 {
        let (_, sec): (_, AuthorityKeyPair) = get_key_pair();
        let name = AuthorityPublicKeyBytes::from(sec.public());
        authorities.insert(name, 1);
        signatures.push(AuthoritySignInfo::new(
            0,
            &Foo("some data".to_string()),
            Intent::iota_app(IntentScope::SenderSignedTransaction),
            name,
            &sec,
        ));
    }

    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities.clone());
    let mut quorum =
        AuthorityStrongQuorumSignInfo::new_from_auth_sign_infos(signatures, &committee).unwrap();

    // Insert outside of range
    quorum.signers_map.insert(10);

    let (mut obligation, idx) = get_obligation_input(&message);
    assert!(
        quorum
            .add_to_verification_obligation(&committee, &mut obligation, idx)
            .is_err()
    );
}

#[test]
fn test_reject_extra_public_key() {
    let message: Foo = Foo("some data".to_string());
    let mut signatures: Vec<AuthoritySignInfo> = Vec::new();
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();
    // TODO: quite duplicated code in this file (4 times).
    for _ in 0..5 {
        let (_, sec): (_, AuthorityKeyPair) = get_key_pair();
        let name = AuthorityPublicKeyBytes::from(sec.public());
        authorities.insert(name, 1);
        signatures.push(AuthoritySignInfo::new(
            0,
            &Foo("some data".to_string()),
            Intent::iota_app(IntentScope::SenderSignedTransaction),
            name,
            &sec,
        ));
    }

    signatures.sort_by_key(|k| k.authority);

    let used_signatures: Vec<AuthoritySignInfo> = vec![
        signatures[0].clone(),
        signatures[1].clone(),
        signatures[2].clone(),
        signatures[3].clone(),
    ];

    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities.clone());
    let mut quorum =
        AuthorityStrongQuorumSignInfo::new_from_auth_sign_infos(used_signatures, &committee)
            .unwrap();

    quorum.signers_map.insert(3);

    let (mut obligation, idx) = get_obligation_input(&message);
    assert!(
        quorum
            .add_to_verification_obligation(&committee, &mut obligation, idx)
            .is_ok()
    );
}

#[test]
fn test_reject_reuse_signatures() {
    let message: Foo = Foo("some data".to_string());
    let mut signatures: Vec<AuthoritySignInfo> = Vec::new();
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();
    for _ in 0..5 {
        let (_, sec): (_, AuthorityKeyPair) = get_key_pair();
        let name = AuthorityPublicKeyBytes::from(sec.public());
        authorities.insert(name, 1);
        signatures.push(AuthoritySignInfo::new(
            0,
            &Foo("some data".to_string()),
            Intent::iota_app(IntentScope::SenderSignedTransaction),
            name,
            &sec,
        ));
    }

    let used_signatures: Vec<AuthoritySignInfo> = vec![
        signatures[0].clone(),
        signatures[1].clone(),
        signatures[2].clone(),
        signatures[2].clone(),
    ];

    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities.clone());
    let quorum =
        AuthorityStrongQuorumSignInfo::new_from_auth_sign_infos(used_signatures, &committee)
            .unwrap();

    let (mut obligation, idx) = get_obligation_input(&message);
    assert!(
        quorum
            .add_to_verification_obligation(&committee, &mut obligation, idx)
            .is_err()
    );
}

#[test]
fn test_empty_bitmap() {
    let message: Foo = Foo("some data".to_string());
    let mut signatures: Vec<AuthoritySignInfo> = Vec::new();
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();
    for _ in 0..5 {
        let (_, sec): (_, AuthorityKeyPair) = get_key_pair();
        let name = AuthorityPublicKeyBytes::from(sec.public());
        authorities.insert(name, 1);
        signatures.push(AuthoritySignInfo::new(
            0,
            &Foo("some data".to_string()),
            Intent::iota_app(IntentScope::SenderSignedTransaction),
            name,
            &sec,
        ));
    }

    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities.clone());
    let mut quorum =
        AuthorityStrongQuorumSignInfo::new_from_auth_sign_infos(signatures, &committee).unwrap();
    quorum.signers_map = RoaringBitmap::new();

    let (mut obligation, idx) = get_obligation_input(&message);
    assert!(
        quorum
            .add_to_verification_obligation(&committee, &mut obligation, idx)
            .is_err()
    );
}

#[test]
fn test_digest_caching() {
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();
    // TODO: refactor this test to not reuse the same keys for user and authority
    // signing
    let (_a1, sec1): (_, AuthorityKeyPair) = get_key_pair();
    let (_a2, sec2): (_, AuthorityKeyPair) = get_key_pair();

    let sa1 = Address::random();
    let (sa2, ssec2): (_, AccountPrivateKey) = get_key_pair();

    authorities.insert(sec1.public().into(), 1);
    authorities.insert(sec2.public().into(), 0);

    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities);

    let gas_price = 10;
    let transaction = TransactionEnvelope::from_data_and_signer(
        Transaction::new_transfer(
            sa1,
            random_object_ref(),
            sa2,
            random_object_ref(),
            TEST_ONLY_GAS_UNIT_FOR_TRANSFER * gas_price,
            gas_price,
        ),
        vec![&ssec2],
    )
    .try_into_verified_for_testing(&latest_verify_params())
    .unwrap();

    let mut signed_tx = SignedTransaction::new(
        committee.epoch(),
        transaction.clone().into_message(),
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );
    assert!(
        signed_tx
            .verify_signatures_authenticated_for_testing(&committee, &latest_verify_params())
            .is_ok()
    );

    let initial_digest = *signed_tx.digest();

    signed_tx
        .data_mut_for_testing()
        .transaction_mut_for_testing()
        .gas_data_mut()
        .budget += 1;

    // digest is cached
    assert_eq!(initial_digest, *signed_tx.digest());

    let serialized_tx = bcs::to_bytes(&signed_tx).unwrap();

    let deserialized_tx: SignedTransaction = bcs::from_bytes(&serialized_tx).unwrap();

    // cached digest was not serialized/deserialized
    assert_ne!(initial_digest, *deserialized_tx.digest());

    let effects = TestEffectsBuilder::new(transaction.data()).build();

    let mut signed_effects = SignedTransactionEffects::new(
        committee.epoch(),
        effects,
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );

    let initial_effects_digest = *signed_effects.digest();
    signed_effects
        .data_mut_for_testing()
        .gas_cost_summary_mut_for_testing()
        .computation_cost += 1;

    // digest is cached
    assert_eq!(initial_effects_digest, *signed_effects.digest());

    let serialized_effects = bcs::to_bytes(&signed_effects).unwrap();

    let deserialized_effects: SignedTransactionEffects =
        bcs::from_bytes(&serialized_effects).unwrap();

    // cached digest was not serialized/deserialized
    assert_ne!(initial_effects_digest, *deserialized_effects.digest());
}

#[test]
fn test_user_signature_committed_in_transactions() {
    // TODO: refactor this test to not reuse the same keys for user and authority
    // signing
    let (a_sender, sender_sec): (_, AccountPrivateKey) = get_key_pair();
    let (a_sender2, sender_sec2): (_, AccountPrivateKey) = get_key_pair();

    let gas_price = 10;
    let tx = Transaction::new_transfer(
        a_sender2,
        random_object_ref(),
        a_sender,
        random_object_ref(),
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * gas_price,
        gas_price,
    );

    let mut tx_data_2 = tx.clone();
    tx_data_2.gas_data_mut().budget += 1;

    let transaction_a = TransactionEnvelope::from_data_and_signer(tx.clone(), vec![&sender_sec]);
    let transaction_b = TransactionEnvelope::from_data_and_signer(tx, vec![&sender_sec2]);
    let transaction_c = TransactionEnvelope::from_data_and_signer(tx_data_2, vec![&sender_sec2]);

    let tx_digest_a = transaction_a.digest();
    let tx_digest_b = transaction_b.digest();
    let tx_digest_c = transaction_c.digest();

    // The digest is the same for the same Transaction even though the signature
    // is different.
    assert_eq!(tx_digest_a, tx_digest_b);

    // The digest is the different for different Transaction even though the
    // signer is the same.
    assert_ne!(tx_digest_a, tx_digest_c);
    assert_ne!(tx_digest_b, tx_digest_c);

    // Test hash non-equality
    let mut hasher = DefaultHasher::new();
    transaction_a.hash(&mut hasher);
    let hash_a = hasher.finish();
    let mut hasher = DefaultHasher::new();
    transaction_b.hash(&mut hasher);
    let hash_b = hasher.finish();
    assert_ne!(hash_a, hash_b);

    // test equality
    assert_ne!(transaction_a, transaction_b)
}

#[test]
fn test_user_signature_committed_in_signed_transactions() {
    // TODO: refactor this test to not reuse the same keys for user and authority
    // signing
    let (_a1, sec1): (_, AuthorityKeyPair) = get_key_pair();
    let (a_sender, sender_sec): (_, AccountPrivateKey) = get_key_pair();
    let (a_sender2, sender_sec2): (_, AccountPrivateKey) = get_key_pair();

    let epoch = 0;
    let gas_price = 10;
    let tx = Transaction::new_transfer(
        a_sender2,
        random_object_ref(),
        a_sender,
        random_object_ref(),
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * gas_price,
        gas_price,
    );
    let transaction_a = TransactionEnvelope::from_data_and_signer(tx.clone(), vec![&sender_sec])
        .try_into_verified_for_testing(&latest_verify_params())
        .unwrap();
    // transaction_b intentionally invalid (sender does not match signer).
    let transaction_b = VerifiedTransaction::new_unchecked(
        TransactionEnvelope::from_data_and_signer(tx, vec![&sender_sec2]),
    );

    let signed_tx_a = SignedTransaction::new(
        0,
        transaction_a.clone().into_message(),
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );
    let signed_tx_b = SignedTransaction::new(
        0,
        transaction_b.clone().into_message(),
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );

    let tx_digest_a = signed_tx_a.digest();
    let tx_digest_b = signed_tx_b.digest();
    // digest is derived from the same transaction data, not including the
    // signature.
    assert_eq!(tx_digest_a, tx_digest_b);

    // Ensure that signed tx verifies against the transaction with a correct user
    // signature.
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();
    authorities.insert(AuthorityPublicKeyBytes::from(sec1.public()), 1);
    let committee =
        Committee::new_for_testing_with_normalized_voting_power(epoch, authorities.clone());
    assert!(
        signed_tx_a
            .auth_sig()
            .verify_secure(
                transaction_a.data(),
                Intent::iota_app(IntentScope::SenderSignedTransaction),
                &committee
            )
            .is_ok()
    );
    assert!(
        signed_tx_a
            .auth_sig()
            .verify_secure(
                transaction_b.data(),
                Intent::iota_app(IntentScope::SenderSignedTransaction),
                &committee
            )
            .is_err()
    );

    // Test hash non-equality
    let mut hasher = DefaultHasher::new();
    signed_tx_a.hash(&mut hasher);
    let hash_a = hasher.finish();
    let mut hasher = DefaultHasher::new();
    signed_tx_b.hash(&mut hasher);
    let hash_b = hasher.finish();
    assert_ne!(hash_a, hash_b);

    // test equality
    assert_ne!(signed_tx_a, signed_tx_b)
}

fn signature_from_signer(
    tx: Transaction,
    intent: Intent,
    signer: &impl Signer<SimpleSignature>,
) -> SimpleSignature {
    let digest = IntentMessage::new(intent, tx).signing_digest();
    signer.sign(&digest)
}

#[test]
fn test_sponsored_transaction_message() {
    let sender_kp = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sender = (&PublicKey::from(&sender_kp)).into();
    let sponsor_kp = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sponsor = (&PublicKey::from(&sponsor_kp)).into();
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .transfer_object(dbg_addr(1), random_object_ref())
            .unwrap();
        builder.finish()
    };
    let gas_price = 10;
    let kind = TransactionKind::new_programmable(pt);
    let gas_obj_ref = random_object_ref();
    let gas_data = GasPayment {
        objects: vec![gas_obj_ref],
        owner: sponsor,
        price: gas_price,
        budget: gas_price * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
    };
    let tx = Transaction::new_with_gas_data(kind, sender, gas_data.clone());
    let intent = Intent::iota_transaction();
    let sender_sig: UserSignature = signature_from_signer(tx.clone(), intent, &sender_kp).into();
    let sponsor_sig: UserSignature = signature_from_signer(tx.clone(), intent, &sponsor_kp).into();
    let transaction = TransactionEnvelope::from_user_sig_data(
        tx.clone(),
        vec![sender_sig.clone(), sponsor_sig.clone()],
    )
    .try_into_verified_for_testing(&latest_verify_params())
    .unwrap();

    assert_eq!(
        transaction.get_signer_sig_mapping().unwrap(),
        BTreeMap::from([(sender, &sender_sig), (sponsor, &sponsor_sig)]),
    );

    assert_eq!(transaction.sender_address(), sender,);
    assert_eq!(transaction.gas(), &[gas_obj_ref]);

    // Sig order does not matter
    let transaction = TransactionEnvelope::from_user_sig_data(
        tx.clone(),
        vec![sponsor_sig.clone(), sender_sig.clone()],
    )
    .try_into_verified_for_testing(&latest_verify_params())
    .unwrap();

    // Test incomplete signature lists (missing sponsor sig)
    assert!(matches!(
        TransactionEnvelope::from_user_sig_data(tx.clone(), vec![sender_sig.clone()],)
            .try_into_verified_for_testing(&latest_verify_params())
            .unwrap_err(),
        IotaError::SignerSignatureNumberMismatch { .. }
    ));

    // Test incomplete signature lists (missing sender sig)
    assert!(matches!(
        TransactionEnvelope::from_user_sig_data(tx.clone(), vec![sponsor_sig.clone()],)
            .try_into_verified_for_testing(&latest_verify_params())
            .unwrap_err(),
        IotaError::SignerSignatureNumberMismatch { .. }
    ));

    // Test incomplete signature lists (more sigs than expected)
    let third_party_kp = SimpleKeypair::from(Ed25519PrivateKey::random());
    let third_party_sig: UserSignature =
        signature_from_signer(tx.clone(), intent, &third_party_kp).into();
    assert!(matches!(
        TransactionEnvelope::from_user_sig_data(
            tx.clone(),
            vec![sender_sig, sponsor_sig.clone(), third_party_sig.clone()],
        )
        .try_into_verified_for_testing(&latest_verify_params())
        .unwrap_err(),
        IotaError::SignerSignatureNumberMismatch { .. }
    ));

    // Test irrelevant sigs
    assert!(matches!(
        TransactionEnvelope::from_user_sig_data(tx, vec![sponsor_sig, third_party_sig],)
            .try_into_verified_for_testing(&latest_verify_params())
            .unwrap_err(),
        IotaError::SignerSignatureAbsent { .. }
    ));

    let tx = transaction.data().transaction();
    assert_eq!(tx.gas(), &[gas_obj_ref],);
    assert_eq!(tx.gas_data(), &gas_data,);
    assert_eq!(tx.sender(), sender,);
    assert_eq!(tx.gas_owner(), sponsor,);
}

#[test]
fn test_sponsored_transaction_validity_check() {
    let sender_kp = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sender = (&PublicKey::from(&sender_kp)).into();
    let sponsor_kp = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sponsor = (&PublicKey::from(&sponsor_kp)).into();

    // This is a sponsored transaction
    let gas_price = 10;
    assert_ne!(sender, sponsor);
    let gas_data = GasPayment {
        objects: vec![random_object_ref()],
        owner: sponsor,
        price: gas_price,
        budget: gas_price * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
    };

    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .transfer_object(dbg_addr(1), random_object_ref())
            .unwrap();
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    Transaction::new_with_gas_data(kind, sender, gas_data.clone())
        .validity_check(&ProtocolConfig::get_for_max_version_UNSAFE())
        .unwrap();

    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .move_call(
                ObjectId::random(),
                Identifier::from_static("random_module"),
                Identifier::from_static("random_function"),
                vec![],
                vec![CallArg::ImmutableOrOwned(random_object_ref())],
            )
            .unwrap();
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    Transaction::new_with_gas_data(kind, sender, gas_data.clone())
        .validity_check(&ProtocolConfig::get_for_max_version_UNSAFE())
        .unwrap();

    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.publish_immutable(vec![vec![]], vec![]);
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    Transaction::new_with_gas_data(kind, sender, gas_data.clone())
        .validity_check(&ProtocolConfig::get_for_max_version_UNSAFE())
        .unwrap();

    // Pay
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .pay(
                vec![random_object_ref()],
                vec![Address::random()],
                vec![100000],
            )
            .unwrap();
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    Transaction::new_with_gas_data(kind, sender, gas_data.clone())
        .validity_check(&ProtocolConfig::get_for_max_version_UNSAFE())
        .unwrap();

    // TransferIota
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.transfer_iota(Address::random(), Some(50000));
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    Transaction::new_with_gas_data(kind, sender, gas_data.clone())
        .validity_check(&ProtocolConfig::get_for_max_version_UNSAFE())
        .unwrap();

    // PayIota
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.pay_iota(vec![], vec![]).unwrap();
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    Transaction::new_with_gas_data(kind, sender, gas_data.clone())
        .validity_check(&ProtocolConfig::get_for_max_version_UNSAFE())
        .unwrap();

    // PayAllIota
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.pay_all_iota(Address::random());
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    Transaction::new_with_gas_data(kind, sender, gas_data)
        .validity_check(&ProtocolConfig::get_for_max_version_UNSAFE())
        .unwrap();
}

/// Builds a transaction with a single Move call that takes `input` as its only
/// argument and pays with `gas`.
fn transaction_with_object_input(input: CallArg, gas: ObjectReference) -> Transaction {
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .move_call(
                ObjectId::random(),
                Identifier::from_static("random_module"),
                Identifier::from_static("random_function"),
                vec![],
                vec![input],
            )
            .unwrap();
        builder.finish()
    };
    let gas_price = 10;

    Transaction::new_with_gas_data(
        TransactionKind::new_programmable(pt),
        dbg_addr(1),
        GasPayment {
            objects: vec![gas],
            owner: dbg_addr(1),
            price: gas_price,
            budget: gas_price * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        },
    )
}

/// Every version a transaction names for an object is checked from the bytes
/// alone: the range assigned to canceled transactions is refused, and so is the
/// version right below it, whose increment would land in that range.
#[test]
fn validity_check_rejects_versions_in_or_below_canceled_range() {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    assert!(config.validate_input_object_versions());
    let mut flag_off = config.clone();
    flag_off.set_validate_input_object_versions_for_testing(false);

    let object_ref_at =
        |version| ObjectReference::new(ObjectId::random(), version, ObjectDigest::new([0; 32]));
    let inputs_at = |version| {
        vec![
            CallArg::ImmutableOrOwned(object_ref_at(version)),
            CallArg::Receiving(object_ref_at(version)),
            CallArg::Shared(SharedObjectReference::new(
                ObjectId::random(),
                version,
                true,
            )),
        ]
    };

    for version in [
        Version::MAX_VALID_EXCL - 1,
        Version::MAX_VALID_EXCL,
        Version::CANCELED_READ,
    ] {
        for input in inputs_at(version) {
            let tx = transaction_with_object_input(input.clone(), random_object_ref());
            assert_eq!(
                tx.validity_check(&config),
                Err(UserInputError::InvalidSequenceNumber),
                "input {input:?}"
            );
            tx.validity_check(&flag_off).unwrap();
        }
        let tx = transaction_with_object_input(
            CallArg::ImmutableOrOwned(random_object_ref()),
            object_ref_at(version),
        );
        assert_eq!(
            tx.validity_check(&config),
            Err(UserInputError::InvalidSequenceNumber),
            "gas object at {version:?}"
        );
        tx.validity_check(&flag_off).unwrap();
    }

    // The largest version whose increment is still valid is accepted.
    let version = Version::MAX_VALID_EXCL - 2;
    for input in inputs_at(version) {
        transaction_with_object_input(input, random_object_ref())
            .validity_check(&config)
            .unwrap();
    }
    transaction_with_object_input(
        CallArg::ImmutableOrOwned(random_object_ref()),
        object_ref_at(version),
    )
    .validity_check(&config)
    .unwrap();
}

/// The object a Move authenticator authenticates is checked like any other
/// input.
#[test]
fn validity_check_rejects_authenticated_object_version_in_or_below_canceled_range() {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    let context = TxValidityCheckContext {
        config: &config,
        epoch: 0,
    };
    let sender = Address::random();
    let version = Version::MAX_VALID_EXCL - 1;

    let authenticator = MoveAuthenticatorV1::new(
        vec![],
        vec![],
        SharedObjectReference::new(sender.into(), version, false),
    );
    let tx = SenderSignedTransaction::new(
        make_transaction_data(sender),
        vec![UserSignature::MoveAuthenticator(MoveAuthenticator::from(
            authenticator,
        ))],
    );
    assert!(matches!(
        tx.validity_check(&context),
        Err(IotaError::UserInput {
            error: UserInputError::InvalidSequenceNumber
        })
    ));
}

/// A programmable transaction that reads the randomness state object and
/// then only transfers, which the post-randomness command restriction allows.
fn transaction_using_randomness(sender: Address) -> Transaction {
    let mut builder = ProgrammableTransactionBuilder::new();
    let random = builder
        .obj(CallArg::Shared(SharedObjectReference::new(
            ObjectId::RANDOMNESS_STATE,
            Version::from(1),
            false,
        )))
        .unwrap();
    builder.programmable_move_call(
        ObjectId::random(),
        Identifier::from_static("random_module"),
        Identifier::from_static("random_function"),
        vec![],
        vec![random],
    );
    builder
        .transfer_object(dbg_addr(2), random_object_ref())
        .unwrap();
    Transaction::new_programmable(
        sender,
        vec![random_object_ref()],
        builder.finish(),
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        1,
    )
}

fn with_move_authenticator(
    tx: Transaction,
    authenticator: MoveAuthenticatorV1,
) -> SenderSignedTransaction {
    SenderSignedTransaction::new(
        tx,
        vec![UserSignature::MoveAuthenticator(MoveAuthenticator::from(
            authenticator,
        ))],
    )
}

/// The randomness state object is refused as a `MoveAuthenticator` input
/// from the transaction bytes alone, whether it is named as a call argument
/// or as the object to authenticate, and only when the flag is set.
#[test]
fn validity_check_rejects_randomness_state_in_move_authenticator() {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    assert!(config.disallow_randomness_in_move_authenticator());
    let mut flag_off = config.clone();
    flag_off.set_disallow_randomness_in_move_authenticator_for_testing(false);

    let sender = Address::random();
    let random = SharedObjectReference::new(ObjectId::RANDOMNESS_STATE, Version::from(1), false);
    let account = SharedObjectReference::new(sender.into(), Version::from(1), false);

    let as_call_arg = MoveAuthenticatorV1::new(vec![CallArg::Shared(random)], vec![], account);
    let as_account_object = MoveAuthenticatorV1::new(vec![], vec![], random);

    for authenticator in [as_call_arg, as_account_object] {
        let tx = with_move_authenticator(make_transaction_data(sender), authenticator);
        assert_eq!(
            tx.validity_check(&TxValidityCheckContext {
                config: &config,
                epoch: 0,
            })
            .unwrap_err(),
            IotaError::UserInput {
                error: UserInputError::RandomnessStateIsInMoveAuthenticatorInput {
                    object_id: ObjectId::RANDOMNESS_STATE,
                },
            }
        );
        tx.validity_check(&TxValidityCheckContext {
            config: &flag_off,
            epoch: 0,
        })
        .unwrap();
    }
}

/// With the P-COOL flow, a mutable shared call argument is refused from the
/// transaction bytes alone. An immutable one passes.
#[test]
fn validity_check_rejects_a_mutable_shared_call_argument_in_move_authenticator() {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    let context = TxValidityCheckContext {
        config: &config,
        epoch: 0,
    };
    let sender = Address::random();
    let account = SharedObjectReference::new(sender.into(), Version::from(1), false);
    let id = ObjectId::random();
    let argument = |mutable| {
        MoveAuthenticatorV1::new(
            vec![CallArg::Shared(SharedObjectReference::new(
                id,
                Version::from(1),
                mutable,
            ))],
            vec![],
            account,
        )
    };

    assert_eq!(
        with_move_authenticator(make_transaction_data(sender), argument(true))
            .validity_check(&context)
            .unwrap_err(),
        IotaError::UserInput {
            error: UserInputError::MutableSharedIsInMoveAuthenticatorInput { object_id: id },
        }
    );
    with_move_authenticator(make_transaction_data(sender), argument(false))
        .validity_check(&context)
        .unwrap();
}

/// With the P-COOL flow, the authenticator state object is refused from the
/// transaction bytes alone, as a call argument and as the object to
/// authenticate.
#[test]
fn validity_check_rejects_authenticator_state_in_move_authenticator() {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    let sender = Address::random();
    let state = SharedObjectReference::new(ObjectId::AUTHENTICATOR_STATE, Version::from(1), false);
    let account = SharedObjectReference::new(sender.into(), Version::from(1), false);

    let as_call_arg = MoveAuthenticatorV1::new(vec![CallArg::Shared(state)], vec![], account);
    let as_account_object = MoveAuthenticatorV1::new(vec![], vec![], state);

    for authenticator in [as_call_arg, as_account_object] {
        assert_eq!(
            with_move_authenticator(make_transaction_data(sender), authenticator)
                .validity_check(&TxValidityCheckContext {
                    config: &config,
                    epoch: 0,
                })
                .unwrap_err(),
            IotaError::UserInput {
                error: UserInputError::InaccessibleSystemObject {
                    object_id: ObjectId::AUTHENTICATOR_STATE,
                },
            }
        );
    }
}

/// Without the P-COOL flow, as on Mainnet and Testnet, the transaction bytes
/// alone refuse neither the authenticator state object nor a mutable shared
/// object as a `MoveAuthenticator` input: the checks on the loaded objects do.
#[test]
fn validity_check_leaves_move_authenticator_input_kinds_to_the_loaded_objects() {
    let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
    config.set_enable_pcool_flow_for_testing(false);
    let sender = Address::random();
    let account = SharedObjectReference::new(sender.into(), Version::from(1), false);
    let state = SharedObjectReference::new(ObjectId::AUTHENTICATOR_STATE, Version::from(1), false);
    let mutable_shared = SharedObjectReference::new(ObjectId::random(), Version::from(1), true);

    for authenticator in [
        MoveAuthenticatorV1::new(vec![CallArg::Shared(mutable_shared)], vec![], account),
        MoveAuthenticatorV1::new(vec![CallArg::Shared(state)], vec![], account),
        MoveAuthenticatorV1::new(vec![], vec![], state),
    ] {
        with_move_authenticator(make_transaction_data(sender), authenticator)
            .validity_check(&TxValidityCheckContext {
                config: &config,
                epoch: 0,
            })
            .unwrap();
    }
}

/// The restriction is on the authenticator only: a transaction whose
/// programmable part reads the randomness state object, and then only
/// transfers, is still accepted alongside an authenticator that does not name
/// it.
#[test]
fn validity_check_accepts_randomness_state_in_programmable_transaction() {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    assert!(config.disallow_randomness_in_move_authenticator());

    let sender = Address::random();
    let authenticator = MoveAuthenticatorV1::new(
        vec![],
        vec![],
        SharedObjectReference::new(sender.into(), Version::from(1), false),
    );
    with_move_authenticator(transaction_using_randomness(sender), authenticator)
        .validity_check(&TxValidityCheckContext {
            config: &config,
            epoch: 0,
        })
        .unwrap();
}

/// Naming the randomness state object in both the programmable transaction
/// and the authenticator is refused by the authenticator check, before the
/// two input sets are merged.
#[test]
fn validity_check_rejects_randomness_state_in_both_transaction_and_move_authenticator() {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    assert!(config.disallow_randomness_in_move_authenticator());

    let sender = Address::random();
    let authenticator = MoveAuthenticatorV1::new(
        vec![CallArg::Shared(SharedObjectReference::new(
            ObjectId::RANDOMNESS_STATE,
            Version::from(1),
            false,
        ))],
        vec![],
        SharedObjectReference::new(sender.into(), Version::from(1), false),
    );
    assert_eq!(
        with_move_authenticator(transaction_using_randomness(sender), authenticator)
            .validity_check(&TxValidityCheckContext {
                config: &config,
                epoch: 0,
            })
            .unwrap_err(),
        IotaError::UserInput {
            error: UserInputError::RandomnessStateIsInMoveAuthenticatorInput {
                object_id: ObjectId::RANDOMNESS_STATE,
            },
        }
    );
}

/// `tx`, with its sender authenticated by a `MoveAuthenticator` that passes
/// `type_args` to its authenticate function.
fn with_authenticator_type_args(
    tx: Transaction,
    type_args: Vec<TypeTag>,
) -> SenderSignedTransaction {
    let account = SharedObjectReference::new(tx.sender().into(), Version::from(1), false);
    with_move_authenticator(tx, MoveAuthenticatorV1::new(vec![], type_args, account))
}

/// Reads every kind in `kinds` as an immutable object with the kind's id, which
/// is all splitting the inputs into groups looks at.
fn read_for_testing(kinds: Vec<InputObjectKind>) -> InputObjects {
    kinds
        .into_iter()
        .map(|kind| {
            ObjectReadResult::new(
                kind,
                Object::immutable_with_id_for_testing(kind.object_id()).into(),
            )
        })
        .collect::<Vec<_>>()
        .into()
}

/// An authenticator lists the packages its type arguments name, nested ones
/// included and each once, only when asked; a primitive type argument names
/// no package.
#[test]
fn move_authenticator_input_objects_include_type_arg_packages_when_asked() {
    let outer = ObjectId::random();
    let inner = ObjectId::random();
    let account = SharedObjectReference::new(ObjectId::random(), Version::from(1), false);
    let authenticator = MoveAuthenticatorV1::new(
        vec![],
        vec![
            TypeTag::from_str(&format!("vector<{outer}::m::S<{inner}::n::T>>")).unwrap(),
            TypeTag::from_str(&format!("{outer}::m::U")).unwrap(),
            TypeTag::U64,
        ],
        account,
    );

    let without_packages = authenticator.input_objects(false);
    assert!(
        without_packages
            .iter()
            .all(|kind| !matches!(kind, InputObjectKind::MovePackage(_)))
    );

    let mut expected = without_packages;
    expected.extend(
        BTreeSet::from([outer, inner])
            .into_iter()
            .map(InputObjectKind::MovePackage),
    );
    assert_eq!(authenticator.input_objects(true), expected);
}

/// The packages a `MoveAuthenticator`'s type arguments name, nested ones
/// included, are read as inputs only when asked.
#[test]
fn collect_all_input_object_kind_for_reading_adds_authenticator_type_arg_packages() {
    let outer = ObjectId::random();
    let inner = ObjectId::random();
    let tx = with_authenticator_type_args(
        make_transaction_data(Address::random()),
        vec![
            TypeTag::from_str(&format!("vector<{outer}::m::S<{inner}::n::T>>")).unwrap(),
            TypeTag::U64,
        ],
    );

    let without_packages = tx
        .collect_all_input_object_kind_for_reading(false)
        .unwrap()
        .into_iter()
        .collect::<HashSet<_>>();
    assert!(
        without_packages
            .iter()
            .all(|kind| !matches!(kind, InputObjectKind::MovePackage(_)))
    );

    let with_packages = tx.collect_all_input_object_kind_for_reading(true).unwrap();
    let mut expected = without_packages;
    expected.extend([
        InputObjectKind::MovePackage(outer),
        InputObjectKind::MovePackage(inner),
    ]);
    assert_eq!(with_packages.len(), expected.len());
    assert_eq!(with_packages.into_iter().collect::<HashSet<_>>(), expected);
}

/// The type argument packages are split into the inputs of the authenticator
/// that names them, not into the transaction's own inputs.
#[test]
fn split_input_objects_into_groups_for_reading_puts_type_arg_packages_in_the_authenticator_group() {
    let package = ObjectId::random();
    let tx = with_authenticator_type_args(
        make_transaction_data(Address::random()),
        vec![TypeTag::from_str(&format!("{package}::m::S")).unwrap()],
    );
    let input_objects =
        read_for_testing(tx.collect_all_input_object_kind_for_reading(true).unwrap());

    let (tx_input_objects, per_authenticator_inputs) = tx
        .split_input_objects_into_groups_for_reading(input_objects)
        .unwrap();

    let is_the_package = |kind: &InputObjectKind| *kind == InputObjectKind::MovePackage(package);
    assert!(!tx_input_objects.object_kinds().any(is_the_package));
    let [(authenticator_input_objects, _)] = per_authenticator_inputs.as_slice() else {
        panic!("one authenticator must give one group");
    };
    assert_eq!(
        authenticator_input_objects
            .object_kinds()
            .filter(|kind| is_the_package(kind))
            .count(),
        1
    );
}

/// Without the flag the type argument packages are not read, and the
/// authenticator's group holds no package.
#[test]
fn split_input_objects_into_groups_for_reading_leaves_out_unread_type_arg_packages() {
    let package = ObjectId::random();
    let tx = with_authenticator_type_args(
        make_transaction_data(Address::random()),
        vec![TypeTag::from_str(&format!("{package}::m::S")).unwrap()],
    );
    let input_objects =
        read_for_testing(tx.collect_all_input_object_kind_for_reading(false).unwrap());

    let (_, per_authenticator_inputs) = tx
        .split_input_objects_into_groups_for_reading(input_objects)
        .unwrap();

    let [(authenticator_input_objects, _)] = per_authenticator_inputs.as_slice() else {
        panic!("one authenticator must give one group");
    };
    assert!(
        authenticator_input_objects
            .object_kinds()
            .all(|kind| !matches!(kind, InputObjectKind::MovePackage(_)))
    );
}

/// A transaction that calls `package`, and whose sender's authenticator names
/// a type of `package` in a type argument.
fn move_call_and_type_arg_naming(package: ObjectId) -> SenderSignedTransaction {
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.programmable_move_call(
        package,
        Identifier::from_static("m"),
        Identifier::from_static("f"),
        vec![],
        vec![],
    );
    with_authenticator_type_args(
        Transaction::new_programmable(
            Address::random(),
            vec![random_object_ref()],
            builder.finish(),
            TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
            1,
        ),
        vec![TypeTag::from_str(&format!("{package}::m::S")).unwrap()],
    )
}

/// A package the transaction names itself is in the transaction's group only,
/// with or without the type argument packages read, so authentication runs on
/// the same inputs as without the flag.
#[test]
fn split_input_objects_into_groups_for_reading_leaves_a_package_the_transaction_names_to_it() {
    let package = ObjectId::random();
    let tx = move_call_and_type_arg_naming(package);

    for include_type_arg_packages in [true, false] {
        let input_objects = read_for_testing(
            tx.collect_all_input_object_kind_for_reading(include_type_arg_packages)
                .unwrap(),
        );
        let (tx_input_objects, per_authenticator_inputs) = tx
            .split_input_objects_into_groups_for_reading(input_objects)
            .unwrap();

        assert!(
            tx_input_objects
                .object_kinds()
                .any(|kind| *kind == InputObjectKind::MovePackage(package))
        );
        let [(authenticator_input_objects, _)] = per_authenticator_inputs.as_slice() else {
            panic!("one authenticator must give one group");
        };
        assert!(
            authenticator_input_objects
                .object_kinds()
                .all(|kind| !matches!(kind, InputObjectKind::MovePackage(_)))
        );
    }
}

/// A package named both by a `MoveCall` and by an authenticator's type
/// argument is listed once among the transaction's inputs.
#[test]
fn input_objects_lists_a_package_named_by_a_move_call_and_a_type_arg_once() {
    let package = ObjectId::random();
    let tx = move_call_and_type_arg_naming(package);

    assert_eq!(
        tx.input_objects(true)
            .unwrap()
            .into_iter()
            .filter(|kind| *kind == InputObjectKind::MovePackage(package))
            .count(),
        1
    );
}

/// Asserts that `tx`'s inputs, with the packages named by authenticator type
/// arguments, list `id`, and only as an object.
fn assert_listed_only_as_an_object(tx: &SenderSignedTransaction, id: ObjectId) {
    let kinds = tx.input_objects(true).unwrap();
    assert!(kinds.iter().any(|kind| kind.object_id() == id));
    assert!(!kinds.contains(&InputObjectKind::MovePackage(id)));
}

/// A type argument that names an object input's id does not fail listing the
/// inputs: the object stays, and the id is not listed as a package. This holds
/// for the account, for an object the programmable transaction passes, and for
/// a gas coin, which the validity check does not compare against the type
/// arguments.
#[test]
fn input_objects_skips_a_type_arg_package_that_names_an_object() {
    let sender = Address::random();
    let type_arg = |id: ObjectId| TypeTag::from_str(&format!("{id}::m::S")).unwrap();

    let account = ObjectId::from(sender);
    let tx = with_authenticator_type_args(make_transaction_data(sender), vec![type_arg(account)]);
    assert_listed_only_as_an_object(&tx, account);

    let object = ObjectId::random();
    for input in object_call_args(object) {
        let tx = with_authenticator_type_args(
            transaction_passing(sender, input),
            vec![type_arg(object)],
        );
        assert_listed_only_as_an_object(&tx, object);
    }

    let data = make_transaction_data(sender);
    let gas = data.gas()[0].object_id;
    let tx = with_authenticator_type_args(data, vec![type_arg(gas)]);
    assert_listed_only_as_an_object(&tx, gas);
}

/// When one authenticator's type argument names an id that the other
/// authenticator passes as an object, listing the inputs keeps the object,
/// whichever authenticator comes first.
#[test]
fn input_objects_keeps_an_object_another_authenticators_type_arg_names() {
    let object = ObjectId::random();
    let type_arg = TypeTag::from_str(&format!("{object}::m::S")).unwrap();

    for input in object_call_args(object) {
        let type_arg_first = sponsored_with_authenticators(
            (vec![], vec![type_arg.clone()]),
            (vec![input.clone()], vec![]),
        );
        let object_first =
            sponsored_with_authenticators((vec![input], vec![]), (vec![], vec![type_arg.clone()]));
        for tx in [type_arg_first, object_first] {
            assert_listed_only_as_an_object(&tx, object);
        }
    }
}

/// When the sender's and the sponsor's authenticators name the same package,
/// it is read once, and each authenticator's group holds it.
#[test]
fn two_authenticators_naming_the_same_package_each_get_it() {
    let package = ObjectId::random();
    let type_arg = TypeTag::from_str(&format!("{package}::m::S")).unwrap();
    let (sponsored, _, _) =
        make_sponsored_move_authenticator_tx(Address::random(), Address::random());
    let data = sponsored.data().transaction().clone();
    let authenticator_for = |address: Address| {
        UserSignature::MoveAuthenticator(MoveAuthenticator::from(MoveAuthenticatorV1::new(
            vec![],
            vec![type_arg.clone()],
            SharedObjectReference::new(address.into(), Version::from(1), false),
        )))
    };
    let tx = SenderSignedTransaction::new(
        data.clone(),
        vec![
            authenticator_for(data.sender()),
            authenticator_for(data.gas_owner()),
        ],
    );

    let kinds = tx.collect_all_input_object_kind_for_reading(true).unwrap();
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| **kind == InputObjectKind::MovePackage(package))
            .count(),
        1
    );

    let (_, per_authenticator_inputs) = tx
        .split_input_objects_into_groups_for_reading(read_for_testing(kinds))
        .unwrap();
    assert_eq!(per_authenticator_inputs.len(), 2);
    for (authenticator_input_objects, _) in &per_authenticator_inputs {
        assert!(
            authenticator_input_objects
                .object_kinds()
                .any(|kind| *kind == InputObjectKind::MovePackage(package))
        );
    }
}

/// `tx.validity_check` at the max protocol version, first with the packages
/// named by authenticator type arguments listed as inputs, then without.
fn validity_check_with_and_without_type_arg_packages(
    tx: &SenderSignedTransaction,
) -> (IotaResult<usize>, IotaResult<usize>) {
    let flag_on = ProtocolConfig::get_for_max_version_UNSAFE();
    assert!(flag_on.move_authenticator_type_arg_packages_as_inputs());
    let mut flag_off = flag_on.clone();
    flag_off.set_move_authenticator_type_arg_packages_as_inputs_for_testing(false);
    let check =
        |config: &ProtocolConfig| tx.validity_check(&TxValidityCheckContext { config, epoch: 0 });
    (check(&flag_on), check(&flag_off))
}

/// A transaction whose programmable part passes `input` to a Move call.
fn transaction_passing(sender: Address, input: CallArg) -> Transaction {
    let mut builder = ProgrammableTransactionBuilder::new();
    let arg = builder.obj(input).unwrap();
    builder.programmable_move_call(
        ObjectId::random(),
        Identifier::from_static("m"),
        Identifier::from_static("f"),
        vec![],
        vec![arg],
    );
    Transaction::new_programmable(
        sender,
        vec![random_object_ref()],
        builder.finish(),
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        1,
    )
}

/// A sponsored transaction where the sender's and the sponsor's
/// authenticators pass the given call arguments and type arguments.
fn sponsored_with_authenticators(
    sender: (Vec<CallArg>, Vec<TypeTag>),
    sponsor: (Vec<CallArg>, Vec<TypeTag>),
) -> SenderSignedTransaction {
    let (sponsored, _, _) =
        make_sponsored_move_authenticator_tx(Address::random(), Address::random());
    let data = sponsored.data().transaction().clone();
    let authenticator = |address: Address, (call_args, type_args)| {
        UserSignature::MoveAuthenticator(MoveAuthenticator::from(MoveAuthenticatorV1::new(
            call_args,
            type_args,
            SharedObjectReference::new(address.into(), Version::from(1), false),
        )))
    };
    SenderSignedTransaction::new(
        data.clone(),
        vec![
            authenticator(data.sender(), sender),
            authenticator(data.gas_owner(), sponsor),
        ],
    )
}

/// The ways to name `id` as an object rather than as a package.
fn object_call_args(id: ObjectId) -> [CallArg; 2] {
    [
        CallArg::ImmutableOrOwned(ObjectReference::new(
            id,
            Version::from(1),
            ObjectDigest::new([0; 32]),
        )),
        CallArg::Shared(SharedObjectReference::new(id, Version::from(1), false)),
    ]
}

fn inconsistent_input(object_id: ObjectId) -> IotaError {
    IotaError::UserInput {
        error: UserInputError::InconsistentInput { object_id },
    }
}

/// An id the programmable transaction names as an object cannot also be a
/// package named by an authenticator's type argument. With the flag, the
/// transaction bytes alone refuse this, so validation at a commit decides it
/// before any object is read. Without the flag, the package is not an input,
/// and nothing is compared.
#[test]
fn validity_check_rejects_a_type_arg_package_the_transaction_names_as_an_object() {
    let sender = Address::random();
    let package = ObjectId::random();
    let type_arg = TypeTag::from_str(&format!("{package}::m::S")).unwrap();

    for input in object_call_args(package) {
        let tx = with_authenticator_type_args(
            transaction_passing(sender, input),
            vec![type_arg.clone()],
        );
        let (flag_on, flag_off) = validity_check_with_and_without_type_arg_packages(&tx);
        assert_eq!(flag_on.unwrap_err(), inconsistent_input(package));
        flag_off.unwrap();
    }
}

/// The same holds when an authenticator, not the programmable transaction,
/// names the id as an object: the same authenticator in one of its call
/// arguments, or the other authenticator of a sponsored transaction.
#[test]
fn validity_check_rejects_a_type_arg_package_an_authenticator_names_as_an_object() {
    let package = ObjectId::random();
    let type_arg = TypeTag::from_str(&format!("{package}::m::S")).unwrap();

    for input in object_call_args(package) {
        let same_authenticator = sponsored_with_authenticators(
            (vec![input.clone()], vec![type_arg.clone()]),
            (vec![], vec![]),
        );
        let other_authenticator =
            sponsored_with_authenticators((vec![input], vec![]), (vec![], vec![type_arg.clone()]));
        for tx in [same_authenticator, other_authenticator] {
            let (flag_on, flag_off) = validity_check_with_and_without_type_arg_packages(&tx);
            assert_eq!(flag_on.unwrap_err(), inconsistent_input(package));
            flag_off.unwrap();
        }
    }
}

/// Naming a package in a type argument stays allowed when the same package is
/// also called by the programmable transaction, or also named by the other
/// authenticator's type argument: every place names it as a package.
#[test]
fn validity_check_accepts_a_type_arg_package_named_elsewhere_as_a_package() {
    let package = ObjectId::random();
    let type_arg = TypeTag::from_str(&format!("{package}::m::S")).unwrap();

    let mut builder = ProgrammableTransactionBuilder::new();
    builder.programmable_move_call(
        package,
        Identifier::from_static("m"),
        Identifier::from_static("f"),
        vec![],
        vec![],
    );
    let called_by_the_transaction = with_authenticator_type_args(
        Transaction::new_programmable(
            Address::random(),
            vec![random_object_ref()],
            builder.finish(),
            TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
            1,
        ),
        vec![type_arg.clone()],
    );
    let named_by_both_authenticators =
        sponsored_with_authenticators((vec![], vec![type_arg.clone()]), (vec![], vec![type_arg]));

    for tx in [called_by_the_transaction, named_by_both_authenticators] {
        let (flag_on, flag_off) = validity_check_with_and_without_type_arg_packages(&tx);
        flag_on.unwrap();
        flag_off.unwrap();
    }
}

#[test]
fn verify_sender_signature_correctly_with_flag() {
    // set up authorities
    let mut authorities: BTreeMap<AuthorityPublicKeyBytes, u64> = BTreeMap::new();
    let (_, sec1): (_, AuthorityKeyPair) = get_key_pair();
    let (_, sec2): (_, AuthorityKeyPair) = get_key_pair();
    authorities.insert(sec1.public().into(), 1);
    authorities.insert(sec2.public().into(), 0);
    let committee = Committee::new_for_testing_with_normalized_voting_power(0, authorities);

    // create a receiver keypair with Secp256k1
    let receiver_kp = SimpleKeypair::from(Secp256k1PrivateKey::random());
    let receiver_address = (&PublicKey::from(&receiver_kp)).into();

    // create a sender keypair with Secp256k1
    let sender_kp = SimpleKeypair::from(Secp256k1PrivateKey::random());
    // and creates a corresponding transaction
    let gas_price = 10;
    let tx = Transaction::new_transfer(
        receiver_address,
        random_object_ref(),
        (&PublicKey::from(&sender_kp)).into(),
        random_object_ref(),
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * gas_price,
        gas_price,
    );

    // create a sender keypair with Ed25519
    let sender_kp_2 = SimpleKeypair::from(Ed25519PrivateKey::random());
    let mut tx_data_2 = tx.clone();
    *tx_data_2.sender_mut_for_testing() = (&PublicKey::from(&sender_kp_2)).into();
    tx_data_2.gas_data_mut().owner = tx_data_2.sender();

    // create a sender keypair with Secp256r1
    let sender_kp_3 = SimpleKeypair::from(Secp256r1PrivateKey::random());
    let mut tx_data_3 = tx.clone();
    *tx_data_3.sender_mut_for_testing() = (&PublicKey::from(&sender_kp_3)).into();
    tx_data_3.gas_data_mut().owner = tx_data_3.sender();

    let transaction = TransactionEnvelope::from_data_and_signer(tx, vec![&sender_kp])
        .try_into_verified_for_testing(&latest_verify_params())
        .unwrap();

    // create tx also signed by authority
    let signed_tx = SignedTransaction::new(
        committee.epoch(),
        transaction.clone().into_message(),
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );

    let s = match &transaction.data().signatures()[0] {
        UserSignature::Simple(s) => s,
        _ => panic!("invalid"),
    };
    // signature contains the correct Secp256k1 flag
    assert_eq!(s.scheme(), SignatureScheme::Secp256k1);

    // authority accepts signs tx after verification
    assert!(
        signed_tx
            .auth_sig()
            .verify_secure(
                transaction.data(),
                Intent::iota_app(IntentScope::SenderSignedTransaction),
                &committee
            )
            .is_ok()
    );

    let transaction_1 = TransactionEnvelope::from_data_and_signer(tx_data_2, vec![&sender_kp_2])
        .try_into_verified_for_testing(&latest_verify_params())
        .unwrap();

    let signed_tx_1 = SignedTransaction::new(
        committee.epoch(),
        transaction_1.clone().into_message(),
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );
    let s = match &transaction_1.data().signatures()[0] {
        UserSignature::Simple(s) => s,
        _ => panic!("unexpected signature scheme"),
    };

    // signature contains the correct Ed25519 flag
    assert_eq!(s.scheme(), SignatureScheme::Ed25519);

    // signature verified
    assert!(
        signed_tx_1
            .auth_sig()
            .verify_secure(
                transaction_1.data(),
                Intent::iota_app(IntentScope::SenderSignedTransaction),
                &committee
            )
            .is_ok()
    );

    assert!(
        signed_tx_1
            .auth_sig()
            .verify_secure(
                transaction.data(),
                Intent::iota_app(IntentScope::SenderSignedTransaction),
                &committee
            )
            .is_err()
    );

    // create transaction with r1 signer
    let tx_3 = TransactionEnvelope::from_data_and_signer(tx_data_3, vec![&sender_kp_3]);
    let tx_31 = tx_3.clone();
    let tx_32 = tx_3.clone();

    // r1 signature tx verifies ok
    assert!(
        tx_3.try_into_verified_for_testing(&latest_verify_params())
            .is_ok()
    );
    let verified_tx_3 = tx_31
        .try_into_verified_for_testing(&latest_verify_params())
        .unwrap();
    // r1 signature verified and accepted by authority
    let signed_tx_3 = SignedTransaction::new(
        committee.epoch(),
        verified_tx_3.into_message(),
        &sec1,
        AuthorityPublicKeyBytes::from(sec1.public()),
    );
    assert!(
        signed_tx_3
            .auth_sig()
            .verify_secure(
                tx_32.data(),
                Intent::iota_app(IntentScope::SenderSignedTransaction),
                &committee
            )
            .is_ok()
    );
}
#[test]
fn test_consensus_commit_prologue_v1_transaction() {
    let tx = VerifiedTransaction::new_consensus_commit_prologue_v1(
        0,
        0,
        42,
        ConsensusCommitDigest::default(),
        Vec::new(),
    );
    assert!(tx.contains_shared_object());
    assert_eq!(
        tx.shared_input_objects().into_iter().next().unwrap(),
        SharedObjectReference::new(ObjectId::CLOCK, IOTA_CLOCK_OBJECT_SHARED_VERSION, true,),
    );
    assert!(tx.is_system_tx());
    assert_eq!(tx.data().transaction().input_objects().unwrap().len(), 1);
}

/// A transaction and its Move authenticator that name the same shared object
/// with different initial versions still report a shared object, without
/// panicking: `validity_check` rejects such a transaction only later.
#[test]
fn test_contains_shared_object_with_inconsistent_authenticator_input() {
    let (tx, _) = make_move_authenticator_tx_with_inconsistent_shared_input(Address::random(), 0);
    assert!(tx.data().contains_shared_object());
}

fn transaction_deny_rules_update_kind() -> TransactionKind {
    TransactionKind::TransactionDenyRulesUpdate(TransactionDenyRulesUpdate {
        epoch: 1,
        round: 42,
        added_addresses: Default::default(),
        removed_addresses: Default::default(),
        added_objects: Default::default(),
        removed_objects: Default::default(),
        added_packages: Default::default(),
        removed_packages: Default::default(),
        package_publish_disabled: false,
        package_upgrade_disabled: false,
        shared_object_disabled: false,
        user_transaction_disabled: false,
        receiving_objects_disabled: false,
        move_authenticator_disabled: false,
        deny_rules_obj_initial_shared_version: Version::INITIAL_SHARED_VERSION,
    })
}

#[test]
fn test_transaction_deny_rules_update_transaction() {
    let kind = transaction_deny_rules_update_kind();
    assert_eq!(
        kind.shared_input_objects().collect::<Vec<_>>(),
        [SharedObjectReference::new(
            ObjectId::TRANSACTION_DENY_RULES,
            Version::INITIAL_SHARED_VERSION,
            true,
        )],
    );
    let data = Transaction::new_system_transaction(kind);
    assert!(data.is_system_tx());
    assert_eq!(data.input_objects().unwrap().len(), 1);

    let create = EndOfEpochTransactionKind::TransactionDenyRulesCreate;
    assert!(create.input_objects().is_empty());
    assert!(
        Transaction::new_system_transaction(TransactionKind::EndOfEpoch(vec![create]))
            .is_system_tx()
    );
}

/// Both deny rules kinds are unsupported while the P-COOL flow is off, and
/// even with it on they are system transactions that users cannot submit.
#[test]
fn test_transaction_deny_rules_kinds_rejected_from_users() {
    let mut flag_off = ProtocolConfig::get_for_max_version_UNSAFE();
    flag_off.set_enable_pcool_flow_for_testing(false);
    let mut flag_on = ProtocolConfig::get_for_max_version_UNSAFE();
    flag_on.set_transaction_deny_rules_v2_for_testing(false);

    let create =
        TransactionKind::EndOfEpoch(vec![EndOfEpochTransactionKind::TransactionDenyRulesCreate]);
    for kind in [transaction_deny_rules_update_kind(), create] {
        assert!(matches!(
            kind.validity_check(&flag_off),
            Err(UserInputError::Unsupported(_))
        ));
        kind.validity_check(&flag_on).unwrap();
        assert_rejected_from_users(kind, &flag_on);
    }
}

fn transaction_deny_rules_update_v2_kind(switches: &[&str]) -> TransactionKind {
    TransactionKind::new_transaction_deny_rules_update_v2(TransactionDenyRulesUpdateV2 {
        epoch: 1,
        round: 42,
        added_addresses: Default::default(),
        removed_addresses: Default::default(),
        added_objects: Default::default(),
        removed_objects: Default::default(),
        added_packages: Default::default(),
        removed_packages: Default::default(),
        switches: switches.iter().map(|name| name.to_string()).collect(),
        deny_rules_obj_initial_shared_version: Version::INITIAL_SHARED_VERSION,
    })
}

/// The second-version update takes the deny rules object as its only, mutable
/// shared input, like the first version.
#[test]
fn test_transaction_deny_rules_update_v2_transaction() {
    let kind = transaction_deny_rules_update_v2_kind(&[]);
    assert_eq!(
        kind.shared_input_objects().collect::<Vec<_>>(),
        [SharedObjectReference::new(
            ObjectId::TRANSACTION_DENY_RULES,
            Version::INITIAL_SHARED_VERSION,
            true,
        )],
    );
    let data = Transaction::new_system_transaction(kind);
    assert!(data.is_system_tx());
    assert_eq!(data.input_objects().unwrap().len(), 1);
}

/// `TransactionDenyRulesUpdateV2` is supported only with the P-COOL flow and
/// `transaction_deny_rules_v2`, which in turn rules out the first-version
/// update. It names only switches the protocol version accepts, and users
/// cannot submit it.
#[test]
fn test_transaction_deny_rules_update_v2_validity() {
    let mut pcool_off = ProtocolConfig::get_for_max_version_UNSAFE();
    pcool_off.set_enable_pcool_flow_for_testing(false);
    let mut v2_off = ProtocolConfig::get_for_max_version_UNSAFE();
    v2_off.set_transaction_deny_rules_v2_for_testing(false);
    let v2_on = ProtocolConfig::get_for_max_version_UNSAFE();
    assert!(v2_on.transaction_deny_rules_v2());

    let update = transaction_deny_rules_update_v2_kind(&[
        deny_switches::CLAIM_ACCOUNT_DISABLED,
        deny_switches::BUILTIN_AUTHENTICATOR_DISABLED,
    ]);
    let unsupported = |kind: &TransactionKind, config| {
        matches!(
            kind.validity_check(config),
            Err(UserInputError::Unsupported(_))
        )
    };

    assert!(unsupported(&update, &pcool_off));
    assert!(unsupported(&update, &v2_off));
    update.validity_check(&v2_on).unwrap();
    assert!(unsupported(&transaction_deny_rules_update_kind(), &v2_on));
    assert!(unsupported(
        &transaction_deny_rules_update_v2_kind(&["no_such_switch"]),
        &v2_on
    ));
    assert_rejected_from_users(update, &v2_on);
}

/// `kind` wrapped in a user-signed transaction fails the validity check.
fn assert_rejected_from_users(kind: TransactionKind, config: &ProtocolConfig) {
    let user_submission =
        SenderSignedTransaction::new(Transaction::new_system_transaction(kind), vec![]);
    let context = TxValidityCheckContext { config, epoch: 1 };
    assert!(matches!(
        user_submission.validity_check(&context),
        Err(IotaError::UserInput {
            error: UserInputError::Unsupported(message)
        }) if message == "SenderSignedTransaction must not contain system transaction"
    ));
}

#[test]
fn test_move_input_objects() {
    let package = ObjectId::random();
    let p1 = ObjectId::random();
    let p2 = ObjectId::random();
    let p3 = ObjectId::random();
    let p4 = ObjectId::random();
    let p5 = ObjectId::random();
    let o1 = random_object_ref();
    let o2 = random_object_ref();
    let o3 = random_object_ref();
    let shared = random_object_ref();

    let gas_object_ref = random_object_ref();
    let mk_st = |package: ObjectId, type_args| {
        TypeTag::Struct(Box::new(StructTag::new(
            package,
            Identifier::from_static("foo"),
            Identifier::from_static("bar"),
            type_args,
        )))
    };
    let t1 = mk_st(p1, vec![]);
    let t2 = mk_st(p2, vec![mk_st(p3, vec![]), mk_st(p4, vec![])]);
    let t3 = TypeTag::Vector(Box::new(mk_st(p5, vec![])));
    let type_args = vec![t1, t2, t3];
    let mut builder = ProgrammableTransactionBuilder::new();
    let args = vec![
        builder.input(CallArg::ImmutableOrOwned(o1)).unwrap(),
        builder
            .make_obj_vec(vec![
                CallArg::ImmutableOrOwned(o2),
                CallArg::ImmutableOrOwned(o3),
            ])
            .unwrap(),
        builder
            .input(CallArg::Shared(SharedObjectReference::new(
                shared.object_id,
                shared.version,
                true,
            )))
            .unwrap(),
    ];
    builder.command(Command::new_move_call(
        package,
        Identifier::from_static("foo"),
        Identifier::from_static("bar"),
        type_args,
        args,
    ));
    let tx = Transaction::new_programmable(
        Address::random(),
        vec![gas_object_ref],
        builder.finish(),
        1_000_000, // any random number the transaction is not run
        1,
    );
    let mut input_objects = tx.input_objects().unwrap();
    macro_rules! rem {
        ($exp:expr) => {{
            let idx = input_objects
                .iter()
                .position(|x| x == &$exp)
                .expect(std::concat!(
                    "Unbound input object: ",
                    std::stringify!($exp)
                ));
            input_objects.swap_remove(idx);
        }};
    }
    rem!(InputObjectKind::MovePackage(package));
    rem!(InputObjectKind::MovePackage(p1));
    rem!(InputObjectKind::MovePackage(p2));
    rem!(InputObjectKind::MovePackage(p3));
    rem!(InputObjectKind::MovePackage(p4));
    rem!(InputObjectKind::MovePackage(p5));
    rem!(InputObjectKind::ImmOrOwnedMoveObject(o1));
    rem!(InputObjectKind::ImmOrOwnedMoveObject(o2));
    rem!(InputObjectKind::ImmOrOwnedMoveObject(o3));
    rem!(InputObjectKind::SharedMoveObject {
        id: shared.object_id,
        initial_shared_version: shared.version,
        mutable: true,
    });
    rem!(InputObjectKind::ImmOrOwnedMoveObject(gas_object_ref));
    assert!(input_objects.is_empty());
}

#[test]
fn test_unique_input_objects() {
    let package = ObjectId::random();
    let p1 = ObjectId::random();
    let p2 = ObjectId::random();
    let p3 = ObjectId::random();
    let p4 = ObjectId::random();
    let p5 = ObjectId::random();
    let o1 = random_object_ref();
    let o2 = random_object_ref();
    let o3 = random_object_ref();
    let shared = random_object_ref();

    let mk_st = |package: ObjectId, type_args| {
        TypeTag::Struct(Box::new(StructTag::new(
            package,
            Identifier::from_static("foo"),
            Identifier::from_static("bar"),
            type_args,
        )))
    };
    let t1 = mk_st(p1, vec![]);
    let t2 = mk_st(p2, vec![mk_st(p3, vec![]), mk_st(p4, vec![])]);
    let t3 = TypeTag::Vector(Box::new(mk_st(p5, vec![])));
    let type_args = vec![t1, t2, t3];
    let mut builder = ProgrammableTransactionBuilder::new();
    let args_1 = vec![
        builder.input(CallArg::ImmutableOrOwned(o1)).unwrap(),
        builder
            .make_obj_vec(vec![
                CallArg::ImmutableOrOwned(o2),
                CallArg::ImmutableOrOwned(o3),
            ])
            .unwrap(),
    ];
    let args_2 = vec![
        builder
            .input(CallArg::Shared(SharedObjectReference::new(
                shared.object_id,
                shared.version,
                true,
            )))
            .unwrap(),
    ];

    let sender_kp = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sender = (&PublicKey::from(&sender_kp)).into();
    let gas_price = 10;
    let gas_object_ref = random_object_ref();
    let gas_data = GasPayment {
        objects: vec![gas_object_ref],
        owner: sender,
        price: gas_price,
        budget: gas_price * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
    };

    builder.command(Command::new_move_call(
        package,
        Identifier::from_static("test_module"),
        Identifier::from_static("test_function"),
        type_args.clone(),
        args_1,
    ));
    builder.command(Command::new_move_call(
        package,
        Identifier::from_static("test_module"),
        Identifier::from_static("test_function"),
        type_args,
        args_2,
    ));
    let pt = builder.finish();
    let kind = TransactionKind::new_programmable(pt);
    let tx = Transaction::new_with_gas_data(kind, sender, gas_data);

    let input_objects = tx.input_objects().unwrap();
    let input_objects_map: BTreeSet<_> = input_objects.iter().cloned().collect();
    assert_eq!(
        input_objects.len(),
        input_objects_map.len(),
        "Duplicates in {input_objects:?}"
    );
}

#[test]
fn test_certificate_digest() {
    let (committee, key_pairs) = Committee::new_simple_test_committee();

    let receiver = Address::random();
    let (sender1, sender1_sec): (_, AccountPrivateKey) = get_key_pair();
    let (sender2, sender2_sec): (_, AccountPrivateKey) = get_key_pair();

    let gas_price = 10;
    let make_tx = |sender, sender_sec: AccountPrivateKey| {
        TransactionEnvelope::from_data_and_signer(
            Transaction::new_transfer(
                receiver,
                random_object_ref(),
                sender,
                random_object_ref(),
                TEST_ONLY_GAS_UNIT_FOR_TRANSFER * gas_price,
                gas_price,
            ),
            vec![&sender_sec],
        )
        .try_into_verified_for_testing(&latest_verify_params())
        .unwrap()
    };

    let t1 = make_tx(sender1, sender1_sec);
    let t2 = make_tx(sender2, sender2_sec);

    let make_cert = |transaction: &VerifiedTransaction| {
        let sigs: Vec<_> = key_pairs
            .iter()
            .take(3)
            .map(|key_pair| {
                SignedTransaction::new(
                    committee.epoch(),
                    transaction.clone().into_message(),
                    key_pair,
                    AuthorityPublicKeyBytes::from(key_pair.public()),
                )
                .auth_sig()
                .clone()
            })
            .collect();

        let cert = CertifiedTransaction::new(transaction.clone().into_message(), sigs, &committee)
            .unwrap();
        cert.verify_signatures_authenticated(&committee, &latest_verify_params())
            .unwrap();
        cert
    };

    let other_cert = make_cert(&t2);

    let mut cert = make_cert(&t1);
    let orig = cert.clone();

    let digest = cert.certificate_digest();

    // mutating a tx sig changes the digest.
    *cert
        .data_mut_for_testing()
        .tx_signatures_mut_for_testing()
        .get_mut(0)
        .unwrap() = t2.signatures()[0].clone();
    assert_ne!(digest, cert.certificate_digest());

    // mutating signature epoch changes digest
    cert = orig.clone();
    cert.auth_sig_mut_for_testing().epoch = 42;
    assert_ne!(digest, cert.certificate_digest());

    // mutating signature changes digest
    cert = orig;
    *cert.auth_sig_mut_for_testing() = other_cert.auth_sig().clone();
    assert_ne!(digest, cert.certificate_digest());
}

// Use this to ensure that our approximation for components used in effects size
// are not smaller than expected If this test fails, the value of the constant
// must be increased
#[test]
fn check_approx_effects_components_size() {
    use std::mem::size_of;

    use crate::effects::{
        APPROX_SIZE_OF_EPOCH_ID, APPROX_SIZE_OF_EXECUTION_STATUS, APPROX_SIZE_OF_GAS_COST_SUMMARY,
        APPROX_SIZE_OF_OBJECT_REF, APPROX_SIZE_OF_OPT_TX_EVENTS_DIGEST, APPROX_SIZE_OF_OWNER,
        APPROX_SIZE_OF_TX_DIGEST,
    };

    assert!(
        size_of::<GasCostSummary>() < APPROX_SIZE_OF_GAS_COST_SUMMARY,
        "Update APPROX_SIZE_OF_GAS_COST_SUMMARY constant"
    );
    assert!(
        size_of::<EpochId>() < APPROX_SIZE_OF_EPOCH_ID,
        "Update APPROX_SIZE_OF_EPOCH_ID constant"
    );
    assert!(
        size_of::<Option<TransactionEventsDigest>>() < APPROX_SIZE_OF_OPT_TX_EVENTS_DIGEST,
        "Update APPROX_SIZE_OF_OPT_TX_EVENTS_DIGEST constant"
    );
    assert!(
        size_of::<ObjectReference>() < APPROX_SIZE_OF_OBJECT_REF,
        "Update APPROX_SIZE_OF_OBJECT_REF constant"
    );
    assert!(
        size_of::<TransactionDigest>() < APPROX_SIZE_OF_TX_DIGEST,
        "Update APPROX_SIZE_OF_TX_DIGEST constant"
    );
    assert!(
        size_of::<Owner>() < APPROX_SIZE_OF_OWNER,
        "Update APPROX_SIZE_OF_OWNER constant"
    );
    assert!(
        size_of::<ExecutionStatus>() < APPROX_SIZE_OF_EXECUTION_STATUS,
        "Update APPROX_SIZE_OF_EXECUTION_STATUS constant"
    );
}

#[test]
fn auth_digest_for_move_authenticator_equals_authenticator_digest() {
    let sender = Address::random();
    let (sig, authenticator) = make_move_authenticator_sig(sender);
    assert_eq!(sig.auth_digest(), authenticator.digest());
}

#[test]
fn auth_digest_for_regular_signature_is_hash_of_sig_bytes() {
    let kp = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sender = kp.public_key().derive_address();
    let tx = make_transaction(sender, &kp);
    let sig = tx.signatures().first().unwrap();
    assert_eq!(sig.auth_digest(), blake2b256_of_sig(sig));
}

#[test]
fn auth_digest_for_multisig_is_hash_of_sig_bytes() {
    let tx = make_upgraded_multisig_tx();
    let sig = tx.signatures().first().unwrap();
    assert_eq!(sig.auth_digest(), blake2b256_of_sig(sig));
}

#[test]
fn auth_digest_for_passkey_is_hash_of_sig_bytes() {
    let sig = make_passkey_authenticator_sig();
    assert_eq!(sig.auth_digest(), blake2b256_of_sig(&sig));
}

#[test]
fn compute_auth_digests_non_sponsored_move_authenticator() {
    let sender = Address::random();
    let (_, authenticator) = make_move_authenticator_sig(sender);
    let tx = make_move_authenticator_tx(sender);
    let (sender_digest, sponsor_digest) = tx.data().compute_auth_digests().unwrap();
    assert_eq!(sender_digest, authenticator.digest());
    assert!(sponsor_digest.is_none());
}

#[test]
fn compute_auth_digests_non_sponsored_regular_signature() {
    let kp = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sender = kp.public_key().derive_address();
    let tx = make_transaction(sender, &kp);
    let sig = tx.signatures().first().unwrap();
    let (sender_digest, sponsor_digest) = tx.data().compute_auth_digests().unwrap();
    assert_eq!(sender_digest, blake2b256_of_sig(sig));
    assert!(sponsor_digest.is_none());
}

#[test]
fn compute_auth_digests_sponsored_both_move_authenticators() {
    let (tx, sender_auth, sponsor_auth) =
        make_sponsored_move_authenticator_tx(Address::random(), Address::random());
    let (sender_digest, sponsor_digest) = tx.data().compute_auth_digests().unwrap();
    assert_eq!(sender_digest, sender_auth.digest());
    assert_eq!(sponsor_digest.unwrap(), sponsor_auth.digest());
    assert_ne!(sender_digest, sponsor_digest.unwrap());
}

#[test]
fn compute_auth_digests_sponsored_regular_signatures() {
    let (tx, sender, sponsor) = make_sponsored_regular_sig_tx();

    let sender_sig = tx
        .signatures()
        .iter()
        .find(|s| s.derive_address() == sender)
        .unwrap();
    let sponsor_sig = tx
        .signatures()
        .iter()
        .find(|s| s.derive_address() == sponsor)
        .unwrap();

    let (sender_digest, sponsor_digest) = tx.data().compute_auth_digests().unwrap();
    assert_eq!(sender_digest, blake2b256_of_sig(sender_sig));
    assert_eq!(sponsor_digest.unwrap(), blake2b256_of_sig(sponsor_sig));
}

/// Input counts a transaction may not declare: the first count the bound
/// rejects, then three that truncate to a valid `u16` index, 0, 1 and 65 534,
/// so a narrowing would look like a short list rather than an error.
fn counts_past_the_input_bound() -> [usize; 4] {
    let wraps_to_zero = u16::MAX as usize + 1;
    [
        MAX_PROGRAMMABLE_TX_INPUTS + 1,
        wraps_to_zero,
        wraps_to_zero + 1,
        2 * u16::MAX as usize,
    ]
}

#[test]
fn ptb_validity_check_rejects_more_inputs_than_it_may_declare() {
    // Pure inputs are not counted by `max_input_objects`, so they are what can
    // push an input past the last index `Argument::Input` names.
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    for count in counts_past_the_input_bound() {
        let err = ptb_with_pure_inputs(count, 0, false)
            .validity_check(&config)
            .unwrap_err();
        assert_size_limit_err(&err, "maximum inputs in a programmable transaction");
    }
}

#[test]
fn ptb_validity_check_rejects_a_randomness_input_past_the_last_input_index() {
    // The randomness object sits at an index no `Argument::Input` can name.
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    for count in counts_past_the_input_bound() {
        let err = ptb_with_pure_inputs(count, 0, true)
            .validity_check(&config)
            .unwrap_err();
        assert_size_limit_err(&err, "maximum inputs in a programmable transaction");
    }

    // The simulation paths reach the same rejection through this.
    let pt = ptb_with_pure_inputs(MAX_PROGRAMMABLE_TX_INPUTS + 1, 0, true);
    let tx = Transaction::new_with_gas_data(
        TransactionKind::new_programmable(pt),
        Address::random(),
        GasPayment {
            objects: vec![],
            owner: Address::random(),
            price: 0,
            budget: 0,
        },
    );
    let err = tx.validity_check_no_gas_check(&config).unwrap_err();
    assert_size_limit_err(&err, "maximum inputs in a programmable transaction");
}

#[test]
fn ptb_validity_check_accepts_a_randomness_input_at_the_last_input_index() {
    let pt = ptb_with_pure_inputs(MAX_PROGRAMMABLE_TX_INPUTS - 1, 0, true);
    pt.validity_check(&ProtocolConfig::get_for_max_version_UNSAFE())
        .unwrap();
}

/// A transaction with the given inputs, no commands and no gas objects.
fn gasless_transaction(sender: Address, inputs: Vec<CallArg>) -> Transaction {
    let pt = ProgrammableTransaction {
        inputs,
        commands: vec![],
    };
    Transaction::new_with_gas_data(
        TransactionKind::new_programmable(pt),
        sender,
        GasPayment {
            objects: vec![],
            owner: sender,
            price: 0,
            budget: 0,
        },
    )
}

#[test]
fn more_inputs_than_a_transaction_may_declare_never_fit_in_max_tx_size_bytes() {
    // The input bound runs on the signing and execution paths without a
    // protocol feature flag. That is only safe while no transaction that fits
    // `max_tx_size_bytes` can reach it, on every chain and protocol version.
    let smallest = gasless_transaction(
        Address::random(),
        vec![CallArg::Pure(vec![]); MAX_PROGRAMMABLE_TX_INPUTS + 1],
    );
    let tx_size = bcs::serialized_size(&smallest).unwrap() as u64;
    // A new `Chain` variant stops this compiling; add it to `chains` below.
    match Chain::default() {
        Chain::Mainnet | Chain::Testnet | Chain::Unknown => {}
    }
    let chains = [Chain::Mainnet, Chain::Testnet, Chain::Unknown];
    for chain in chains {
        for version in ProtocolVersion::MIN.as_u64()..=ProtocolVersion::MAX.as_u64() {
            let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
            assert!(
                tx_size > config.max_tx_size_bytes(),
                "protocol version {version} on {chain:?} lets a transaction with too many inputs through the size cap"
            );
        }
    }
}

#[test]
fn check_serialized_size_accepts_the_size_limit_and_rejects_one_byte_more() {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    let sender = Address::random();
    let cap = config.max_tx_size_bytes() as usize;
    let pure_size = config.max_pure_argument_size() as usize - 1;

    // Every input stays under `max_pure_argument_size`, so the transaction is
    // one the input checks accept and only the size cap can reject it.
    let bulk = cap / pure_size - 1;
    let build = |tail: usize| {
        let mut inputs = vec![CallArg::Pure(vec![0; pure_size]); bulk];
        inputs.push(CallArg::Pure(vec![0; tail]));
        gasless_transaction(sender, inputs)
    };

    // The tail input's length prefix has the same width for both sizes below,
    // so the transaction grows by exactly one byte per tail byte.
    let probe = 1_000;
    let overhead = bcs::serialized_size(&build(probe)).unwrap() - probe;
    let at_limit = cap - overhead;
    assert!(
        at_limit < pure_size,
        "the tail input has to stay under `max_pure_argument_size`"
    );

    let tx = build(at_limit);
    assert_eq!(bcs::serialized_size(&tx).unwrap(), cap);
    tx.validity_check_no_gas_check(&config).unwrap();
    tx.check_serialized_size(&config).unwrap();

    let err = build(at_limit + 1)
        .check_serialized_size(&config)
        .unwrap_err();
    let IotaError::UserInput { error } = &err else {
        panic!("expected a user input error, got {err:?}");
    };
    assert_size_limit_err(error, "serialized transaction size exceeded maximum");
}

#[test]
fn check_serialized_size_rejects_a_transaction_above_the_size_limit() {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    let sender = Address::random();
    let gas_data = GasPayment {
        objects: vec![],
        owner: sender,
        price: 1,
        budget: 1,
    };

    let kind = TransactionKind::new_programmable(ptb_above_max_tx_size(&config));
    let tx = Transaction::new_with_gas_data(kind, sender, gas_data);
    // Nothing but the size cap rejects this transaction.
    tx.validity_check_no_gas_check(&config).unwrap();
    let err = tx.check_serialized_size(&config).unwrap_err();
    let IotaError::UserInput { error } = &err else {
        panic!("expected a user input error, got {err:?}");
    };
    assert_size_limit_err(error, "serialized transaction size exceeded maximum");

    make_transaction_data(sender)
        .check_serialized_size(&config)
        .unwrap();
}

fn config_with_self_identifier_check() -> ProtocolConfig {
    let config = ProtocolConfig::get_for_max_version_UNSAFE();
    assert!(config.disallow_self_identifier_in_transactions());
    config
}

/// The configuration before the flag. `validity_check` rejects `<SELF>` there
/// too, since the SDK's own rule for an identifier does.
fn config_without_self_identifier_check() -> ProtocolConfig {
    let config = ProtocolConfig::get_for_version(ProtocolVersion::new(39), Chain::Unknown);
    assert!(!config.disallow_self_identifier_in_transactions());
    config
}

fn self_identifier() -> Identifier {
    Identifier::new_unchecked("<SELF>")
}

fn struct_type(module: Identifier, name: Identifier, type_params: Vec<TypeTag>) -> TypeTag {
    TypeTag::Struct(Box::new(StructTag::new(
        "0x2".parse::<Address>().unwrap(),
        module,
        name,
        type_params,
    )))
}

fn self_type() -> TypeTag {
    struct_type(Identifier::from_static("iota"), self_identifier(), vec![])
}

fn assert_self_identifier_rejected(result: UserInputResult) {
    assert!(
        matches!(&result, Err(UserInputError::InvalidIdentifier { error }) if error == "<SELF>"),
        "{result:?}"
    );
}

#[test]
fn command_validity_check_rejects_self_type_arg_name() {
    let command = move_call_command(vec![self_type()]);
    assert_self_identifier_rejected(command.validity_check(&config_with_self_identifier_check()));
    assert_self_identifier_rejected(
        command.validity_check(&config_without_self_identifier_check()),
    );
}

#[test]
fn command_validity_check_rejects_self_type_arg_module() {
    let command = move_call_command(vec![struct_type(
        self_identifier(),
        Identifier::from_static("IOTA"),
        vec![],
    )]);
    assert_self_identifier_rejected(command.validity_check(&config_with_self_identifier_check()));
    assert_self_identifier_rejected(
        command.validity_check(&config_without_self_identifier_check()),
    );
}

#[test]
fn command_validity_check_rejects_nested_self_type_arg() {
    let coin_of_self = struct_type(
        Identifier::from_static("coin"),
        Identifier::from_static("Coin"),
        vec![self_type()],
    );
    let command = move_call_command(vec![TypeTag::Vector(Box::new(coin_of_self))]);
    assert_self_identifier_rejected(command.validity_check(&config_with_self_identifier_check()));
    assert_self_identifier_rejected(
        command.validity_check(&config_without_self_identifier_check()),
    );
}

#[test]
fn command_validity_check_accepts_regular_names_with_flag() {
    let iota = struct_type(
        Identifier::from_static("iota"),
        Identifier::from_static("IOTA"),
        vec![],
    );
    let command = move_call_command(vec![struct_type(
        Identifier::from_static("coin"),
        Identifier::from_static("Coin"),
        vec![iota],
    )]);
    command
        .validity_check(&config_with_self_identifier_check())
        .unwrap();
}

fn move_call(module: Identifier, function: Identifier, type_arguments: Vec<TypeTag>) -> MoveCall {
    MoveCall {
        package: ObjectId::random(),
        module,
        function,
        type_arguments,
        arguments: vec![],
    }
}

#[test]
fn command_validity_check_rejects_self_module_and_function() {
    let commands = [
        Command::MoveCall(move_call(
            self_identifier(),
            Identifier::from_static("zero"),
            vec![],
        )),
        Command::MoveCall(move_call(
            Identifier::from_static("coin"),
            self_identifier(),
            vec![],
        )),
    ];
    for command in &commands {
        assert_self_identifier_rejected(
            command.validity_check(&config_with_self_identifier_check()),
        );
        assert_self_identifier_rejected(
            command.validity_check(&config_without_self_identifier_check()),
        );
    }
}

#[test]
fn make_move_vector_validity_check_rejects_self_type() {
    let command = Command::MakeMoveVector(MakeMoveVector {
        type_tag: Some(self_type()),
        elements: vec![],
    });
    assert_self_identifier_rejected(command.validity_check(&config_with_self_identifier_check()));
    assert_self_identifier_rejected(
        command.validity_check(&config_without_self_identifier_check()),
    );
}

#[test]
fn move_authenticator_validity_check_rejects_self_type_arg() {
    let authenticator = MoveAuthenticator::from(MoveAuthenticatorV1::new(
        vec![],
        vec![self_type()],
        SharedObjectReference::new(
            ObjectId::random(),
            crate::object::OBJECT_START_VERSION,
            false,
        ),
    ));
    assert_self_identifier_rejected(
        authenticator.validity_check(&config_with_self_identifier_check()),
    );
    assert_self_identifier_rejected(
        authenticator.validity_check(&config_without_self_identifier_check()),
    );
}

fn signed_transaction_with_commands(commands: Vec<Command>) -> SenderSignedTransaction {
    let data = Transaction::new_programmable(
        Address::random(),
        vec![random_object_ref()],
        ProgrammableTransaction {
            inputs: vec![],
            commands,
        },
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        1,
    );
    SenderSignedTransaction::new(data, vec![])
}

fn move_call_command(type_arguments: Vec<TypeTag>) -> Command {
    Command::MoveCall(move_call(
        Identifier::from_static("coin"),
        Identifier::from_static("zero"),
        type_arguments,
    ))
}

#[test]
fn transaction_identifiers_validity_check_rejects_self_type_arg() {
    let tx = signed_transaction_with_commands(vec![move_call_command(vec![self_type()])]);
    assert_self_identifier_rejected(transaction_identifiers_validity_check(&tx));
}

#[test]
fn transaction_identifiers_validity_check_rejects_self_call_target() {
    let module = Command::MoveCall(move_call(
        self_identifier(),
        Identifier::from_static("zero"),
        vec![],
    ));
    let function = Command::MoveCall(move_call(
        Identifier::from_static("coin"),
        self_identifier(),
        vec![],
    ));
    for command in [module, function] {
        let tx = signed_transaction_with_commands(vec![command]);
        assert_self_identifier_rejected(transaction_identifiers_validity_check(&tx));
    }
}

#[test]
fn transaction_identifiers_validity_check_rejects_self_vector_type() {
    let tx = signed_transaction_with_commands(vec![Command::MakeMoveVector(MakeMoveVector {
        type_tag: Some(self_type()),
        elements: vec![],
    })]);
    assert_self_identifier_rejected(transaction_identifiers_validity_check(&tx));
}

#[test]
fn transaction_identifiers_validity_check_rejects_self_in_authenticator() {
    let authenticator = MoveAuthenticator::from(MoveAuthenticatorV1::new(
        vec![],
        vec![self_type()],
        SharedObjectReference::new(
            ObjectId::random(),
            crate::object::OBJECT_START_VERSION,
            false,
        ),
    ));
    let tx = SenderSignedTransaction::new(
        make_transaction_data(Address::random()),
        vec![UserSignature::MoveAuthenticator(authenticator)],
    );
    assert_self_identifier_rejected(transaction_identifiers_validity_check(&tx));
}

#[test]
fn transaction_identifiers_validity_check_accepts_clean_transaction() {
    let iota = struct_type(
        Identifier::from_static("iota"),
        Identifier::from_static("IOTA"),
        vec![],
    );
    let tx = signed_transaction_with_commands(vec![
        move_call_command(vec![TypeTag::Vector(Box::new(iota.clone()))]),
        Command::MakeMoveVector(MakeMoveVector {
            type_tag: Some(iota),
            elements: vec![],
        }),
    ]);
    transaction_identifiers_validity_check(&tx).unwrap();
    transaction_identifiers_validity_check(make_move_authenticator_tx(Address::random()).data())
        .unwrap();
}

#[test]
fn transaction_identifiers_validity_check_rejects_system_transaction() {
    let event = Event {
        package_id: ObjectId::random(),
        module: self_identifier(),
        sender: Address::random(),
        struct_tag: StructTag::new(
            "0x2".parse::<Address>().unwrap(),
            Identifier::from_static("iota"),
            Identifier::from_static("IOTA"),
            vec![],
        ),
        contents: vec![],
    };
    let tx = SenderSignedTransaction::new(
        Transaction::new_system_transaction(TransactionKind::Genesis(GenesisTransaction {
            objects: vec![],
            events: vec![event],
        })),
        vec![],
    );
    let result = transaction_identifiers_validity_check(&tx);
    assert!(
        matches!(&result, Err(UserInputError::Unsupported(_))),
        "{result:?}"
    );
}

/// A transaction with a dependency input, expiring after `epoch` when given,
/// built from `pt`.
fn transaction_with_dependency_input(
    pt: ProgrammableTransaction,
    epoch: Option<u64>,
) -> Transaction {
    let sender_kp = SimpleKeypair::from(Ed25519PrivateKey::random());
    let sender = (&PublicKey::from(&sender_kp)).into();
    let gas_price = 10;
    let gas_data = GasPayment {
        objects: vec![random_object_ref()],
        owner: sender,
        price: gas_price,
        budget: gas_price * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
    };
    let mut transaction =
        Transaction::new_with_gas_data(TransactionKind::new_programmable(pt), sender, gas_data);
    if let Some(epoch) = epoch {
        *transaction.expiration_mut_for_testing() = TransactionExpiration::Epoch(epoch);
    }
    transaction
}

/// The latest protocol config, with transaction dependencies enabled.
fn config_with_transaction_dependencies() -> ProtocolConfig {
    let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
    config.set_enable_transaction_dependencies_for_testing(true);
    config
}

#[test]
fn transaction_dependency_input_is_valid_with_an_epoch_expiration() {
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.transaction_dependency(TransactionDigest::random());
    builder
        .transfer_object(dbg_addr(1), random_object_ref())
        .unwrap();
    let transaction = transaction_with_dependency_input(builder.finish(), Some(3));

    transaction
        .validity_check(&config_with_transaction_dependencies())
        .unwrap();
    assert!(transaction.transaction_dependency().is_some());
}

#[test]
fn transaction_dependency_input_requires_an_epoch_expiration() {
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.transaction_dependency(TransactionDigest::random());
    let transaction = transaction_with_dependency_input(builder.finish(), None);

    assert_eq!(
        transaction.validity_check(&config_with_transaction_dependencies()),
        Err(UserInputError::TransactionDependencyRequiresExpiration)
    );
}

#[test]
fn at_most_one_transaction_dependency_input() {
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.transaction_dependency(TransactionDigest::random());
    builder.transaction_dependency(TransactionDigest::random());
    let transaction = transaction_with_dependency_input(builder.finish(), Some(3));

    assert!(matches!(
        transaction.validity_check(&config_with_transaction_dependencies()),
        Err(UserInputError::SizeLimitExceeded { .. })
    ));
}

#[test]
fn transaction_dependency_input_cannot_be_used_by_a_command() {
    // Build a PTB with a dependency at index 0 and a pure at index 1, then a
    // command that references index 0.
    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::TransactionDependency(TransactionDigest::random()),
            CallArg::Pure(bcs::to_bytes(&dbg_addr(1)).unwrap()),
        ],
        commands: vec![Command::new_transfer_objects(
            vec![Argument::Input(0)],
            Argument::Input(1),
        )],
    };
    let transaction = transaction_with_dependency_input(pt, Some(3));

    assert_eq!(
        transaction.validity_check(&config_with_transaction_dependencies()),
        Err(UserInputError::TransactionDependencyInputUsed {
            command_idx: 0,
            argument_idx: 0,
        })
    );
}

/// A dependent has to expire with the current epoch. An earlier epoch is
/// expired and a later one is refused, while a transaction without a
/// dependency may expire in a later epoch.
#[test]
fn transaction_dependency_input_requires_the_current_epoch() {
    let config = config_with_transaction_dependencies();
    let check = |with_dependency: bool, expiration_epoch: u64| {
        let mut builder = ProgrammableTransactionBuilder::new();
        if with_dependency {
            builder.transaction_dependency(TransactionDigest::random());
        }
        builder
            .transfer_object(dbg_addr(1), random_object_ref())
            .unwrap();
        let transaction =
            transaction_with_dependency_input(builder.finish(), Some(expiration_epoch));
        SenderSignedTransaction::new(transaction, vec![]).validity_check(&TxValidityCheckContext {
            config: &config,
            epoch: 3,
        })
    };

    check(true, 3).unwrap();
    assert_eq!(check(true, 2).unwrap_err(), IotaError::TransactionExpired);
    assert_eq!(
        check(true, 4).unwrap_err(),
        IotaError::UserInput {
            error: UserInputError::TransactionDependencyRequiresExpiration
        }
    );
    check(false, 4).unwrap();
}

#[test]
fn transaction_dependency_input_is_unsupported_before_its_protocol_version() {
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.transaction_dependency(TransactionDigest::random());
    let transaction = transaction_with_dependency_input(builder.finish(), Some(3));
    let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
    config.set_enable_transaction_dependencies_for_testing(false);

    assert!(matches!(
        transaction.validity_check(&config),
        Err(UserInputError::Unsupported(msg)) if msg == "transaction dependency inputs are not enabled"
    ));
}
