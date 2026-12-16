// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use iota_sdk_crypto::{
    Signer, ed25519::Ed25519PrivateKey, secp256k1::Secp256k1PrivateKey,
    secp256r1::Secp256r1PrivateKey,
};
use iota_sdk_types::{
    Address, Secp256r1PublicKey, UserSignature,
    crypto::{
        Ed25519Signature, Intent, IntentMessage, MultisigAggregatedSignature, MultisigCommittee,
        MultisigMember, MultisigMemberSignature, PasskeyPublicKey, PersonalMessage,
        Secp256k1Signature, Secp256r1Signature, SimpleSignature,
    },
};

use crate::{
    error::IotaError,
    signature::{AuthenticatorTrait, VerifyParams},
};

#[test]
fn verify_rejects_signature_pubkey_scheme_mismatch() {
    // Build a multisig whose single committee member holds an Ed25519 public
    // key, but whose accompanying member signature is Secp256k1. The committee
    // and bitmap are otherwise well-formed, so `validate()` passes and the
    // mismatch is only observable inside `verify_claims`.
    let kp1 = Ed25519PrivateKey::random();
    let kp2 = Secp256k1PrivateKey::random();

    let multisig_pk =
        MultisigCommittee::new(vec![MultisigMember::new(kp1.public_key(), 1)], 1).unwrap();
    let multisig_address: Address = (&multisig_pk).into();

    let intent_msg = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage("Hello".as_bytes().to_vec().into()),
    );

    // Sign with the Secp256k1 key even though the committee member is Ed25519.
    let secp_sig: Secp256k1Signature = kp2.sign(&intent_msg.signing_digest());
    let multisig = MultisigAggregatedSignature::new_unchecked(
        vec![MultisigMemberSignature::Secp256k1(secp_sig)],
        0b1,
        multisig_pk,
    );

    // With the additional multisig checks enabled, the scheme mismatch is
    // rejected explicitly, before any cryptographic verification is attempted.
    let err = multisig
        .verify_claims(
            &intent_msg,
            multisig_address,
            &VerifyParams::new(false, true, true),
        )
        .unwrap_err();
    assert!(
        matches!(
            &err,
            IotaError::InvalidSignature { error }
                if error.contains("signature/pubkey type mismatch")
        ),
        "expected a signature/pubkey type mismatch error, got {err:?}"
    );

    // The check is gated behind `additional_multisig_checks`: with it disabled
    // the early mismatch error is not raised, and verification only fails later
    // during cryptographic verification.
    let err = multisig
        .verify_claims(
            &intent_msg,
            multisig_address,
            &VerifyParams::new(false, false, true),
        )
        .unwrap_err();
    assert!(
        matches!(
            &err,
            IotaError::InvalidSignature { error }
                if !error.contains("signature/pubkey type mismatch")
        ),
        "the scheme mismatch must only be checked when additional_multisig_checks is enabled, got {err:?}"
    );
}

#[test]
fn verify_rejects_partially_signed_mixed_ed25519_multisig() {
    let ed25519_key = Ed25519PrivateKey::random();
    let secp256k1_key = Secp256k1PrivateKey::random();

    // `MultisigCommittee::new` rejects committees mixing Ed25519 with other key
    // schemes, but such committees can still appear in submitted signatures.
    let multisig_pk = MultisigCommittee::new_unchecked(
        vec![
            MultisigMember::new(ed25519_key.public_key(), 1),
            MultisigMember::new(secp256k1_key.public_key(), 1),
        ],
        1,
    );
    let multisig_address: Address = (&multisig_pk).into();

    let intent_msg = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage("Hello".as_bytes().to_vec().into()),
    );
    let ed25519_sig: Ed25519Signature = ed25519_key.sign(&intent_msg.signing_digest());
    let secp256k1_sig: Secp256k1Signature = secp256k1_key.sign(&intent_msg.signing_digest());

    let partial = MultisigAggregatedSignature::new_unchecked(
        vec![MultisigMemberSignature::Ed25519(ed25519_sig)],
        0b01,
        multisig_pk.clone(),
    );
    partial
        .verify_claims(
            &intent_msg,
            multisig_address,
            &VerifyParams::new(false, true, false),
        )
        .unwrap();
    let err = partial
        .verify_claims(
            &intent_msg,
            multisig_address,
            &VerifyParams::new(false, true, true),
        )
        .unwrap_err();
    assert!(
        matches!(
            &err,
            IotaError::InvalidSignature { error }
                if error.contains("requires a signature from every member")
        ),
        "expected a missing-signatures error, got {err:?}"
    );

    let full = MultisigAggregatedSignature::new_unchecked(
        vec![
            MultisigMemberSignature::Ed25519(ed25519_sig),
            MultisigMemberSignature::Secp256k1(secp256k1_sig),
        ],
        0b11,
        multisig_pk,
    );
    full.verify_claims(
        &intent_msg,
        multisig_address,
        &VerifyParams::new(false, true, true),
    )
    .unwrap();
}

fn personal_message() -> IntentMessage<PersonalMessage<'static>> {
    IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage("Hello".as_bytes().to_vec().into()),
    )
}

fn verify_personal_message(
    signature: UserSignature,
    msg: &IntentMessage<PersonalMessage<'_>>,
    address: Address,
    params: &VerifyParams,
) -> bool {
    signature.verify_claims(msg, address, params).is_ok()
}

/// Returns the SEC1 compact encoding `0x05 || x` of `public_key`.
fn compact_encoding(public_key: &Secp256r1PublicKey) -> Secp256r1PublicKey {
    let mut compact = public_key.into_bytes();
    compact[0] = 0x05;
    Secp256r1PublicKey::new(compact)
}

/// Returns a key whose SEC1 compact encoding decodes to the key itself. Each
/// attempt succeeds with probability 1/2.
fn secp256r1_key_with_valid_compact_encoding() -> Secp256r1PrivateKey {
    use fastcrypto::{secp256r1::Secp256r1PublicKey as FcSecp256r1PublicKey, traits::ToFromBytes};

    (1..=64u8)
        .map(|seed| Secp256r1PrivateKey::new([seed; 32]).unwrap())
        .find(|key| {
            let public_key = key.public_key();
            FcSecp256r1PublicKey::from_bytes(compact_encoding(&public_key).as_ref()).unwrap()
                == FcSecp256r1PublicKey::from_bytes(public_key.as_ref()).unwrap()
        })
        .expect("no key with a valid compact encoding found")
}

#[test]
fn test_secp256r1_compact_public_key_gated_by_protocol_config() {
    let key = secp256r1_key_with_valid_compact_encoding();
    let canonical_pk = key.public_key();
    let compact_pk = compact_encoding(&canonical_pk);
    let msg = personal_message();

    // A signature by the key, carrying the compact encoding of its public key.
    let signature: Secp256r1Signature = key.sign(&msg.signing_digest());
    let canonical_sig = SimpleSignature::new_secp256r1(signature, canonical_pk);
    let compact_sig = SimpleSignature::new_secp256r1(signature, compact_pk);

    let multisig_pk = MultisigCommittee::new(vec![MultisigMember::new(compact_pk, 1)], 1).unwrap();
    let multisig = MultisigAggregatedSignature::new_unchecked(
        vec![MultisigMemberSignature::Secp256r1(signature)],
        0b1,
        multisig_pk.clone(),
    );

    // A multisig that lists the key twice, where only the canonical member
    // signs. The compact member cannot sign with the flag on, so the committee
    // stays usable through the other member.
    let aliased_pk = MultisigCommittee::new(
        vec![
            MultisigMember::new(canonical_pk, 1),
            MultisigMember::new(compact_pk, 1),
        ],
        1,
    )
    .unwrap();
    let aliased = MultisigAggregatedSignature::new_unchecked(
        vec![MultisigMemberSignature::Secp256r1(signature)],
        0b01,
        aliased_pk.clone(),
    );

    // A multisig with a member that is not a valid key and does not sign. The
    // flag must not reject it.
    let placeholder_pk = MultisigCommittee::new(
        vec![
            MultisigMember::new(canonical_pk, 1),
            MultisigMember::new(Secp256r1PublicKey::new([0u8; 33]), 1),
        ],
        1,
    )
    .unwrap();
    let with_placeholder = MultisigAggregatedSignature::new_unchecked(
        vec![MultisigMemberSignature::Secp256r1(signature)],
        0b01,
        placeholder_pk.clone(),
    );

    let lenient = VerifyParams::new(false, true, true);
    let strict = lenient.clone().with_secp256r1_strict_public_keys(true);
    let verify = |params: &VerifyParams| {
        (
            verify_personal_message(
                canonical_sig.clone().into(),
                &msg,
                Address::from(&canonical_pk),
                params,
            ),
            verify_personal_message(
                compact_sig.clone().into(),
                &msg,
                Address::from(&compact_pk),
                params,
            ),
            verify_personal_message(multisig.clone().into(), &msg, (&multisig_pk).into(), params),
            verify_personal_message(aliased.clone().into(), &msg, (&aliased_pk).into(), params),
            verify_personal_message(
                with_placeholder.clone().into(),
                &msg,
                (&placeholder_pk).into(),
                params,
            ),
        )
    };
    assert_eq!(verify(&lenient), (true, true, true, true, true));
    assert_eq!(verify(&strict), (true, false, false, true, true));
}

#[test]
fn test_compact_encoding_check_skips_other_schemes_and_non_signers() {
    let msg = personal_message();
    let strict = VerifyParams::new(false, true, true).with_secp256r1_strict_public_keys(true);

    // An Ed25519 key whose first byte equals the compact encoding tag is not
    // rejected. Each attempt succeeds with probability 1/256.
    let ed_key = (0..10_000u32)
        .map(|seed| {
            let mut bytes = [0u8; 32];
            bytes[..4].copy_from_slice(&seed.to_le_bytes());
            Ed25519PrivateKey::new(bytes)
        })
        .find(|key| key.public_key().into_bytes()[0] == 0x05)
        .expect("no Ed25519 key with first byte 0x05 found");
    let ed_sig: SimpleSignature = ed_key.sign(&msg.signing_digest());
    assert!(verify_personal_message(
        ed_sig.into(),
        &msg,
        Address::from(&ed_key.public_key()),
        &strict
    ));

    // A passkey member in the compact encoding that does not sign does not
    // block the committee.
    let r1_key = Secp256r1PrivateKey::new([1; 32]).unwrap();
    let passkey_member = PasskeyPublicKey::new(compact_encoding(&r1_key.public_key()));
    let passkey_multisig_pk = MultisigCommittee::new(
        vec![
            MultisigMember::new(r1_key.public_key(), 1),
            MultisigMember::new(passkey_member, 1),
        ],
        1,
    )
    .unwrap();
    let r1_sig: Secp256r1Signature = r1_key.sign(&msg.signing_digest());
    let passkey_multisig = MultisigAggregatedSignature::new_unchecked(
        vec![MultisigMemberSignature::Secp256r1(r1_sig)],
        0b01,
        passkey_multisig_pk.clone(),
    );
    assert!(verify_personal_message(
        passkey_multisig.into(),
        &msg,
        (&passkey_multisig_pk).into(),
        &strict
    ));
}

#[test]
fn verify_params_reject_compact_secp256r1_keys_from_protocol_version_42() {
    for chain in [Chain::Mainnet, Chain::Testnet, Chain::Unknown] {
        for (version, strict) in [(41, false), (42, true)] {
            let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
            assert_eq!(
                VerifyParams::from_protocol_config(&config).secp256r1_strict_public_keys,
                strict,
                "protocol version {version} on {chain:?}"
            );
        }
    }
}
