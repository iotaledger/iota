// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_crypto::{
    ed25519::Ed25519PrivateKey, secp256k1::Secp256k1PrivateKey, secp256r1::Secp256r1PrivateKey,
    simple::SimpleKeypair,
};
use iota_sdk_move_types::iota_framework::public_key::{
    AccountPublicKeyError, PublicKey as MovePublicKey,
};
use iota_sdk_types::{
    Address, Ed25519PublicKey, Secp256k1PublicKey, Secp256r1PublicKey, SignatureScheme,
    crypto::{MultisigCommittee, MultisigMember},
};
use rand::{SeedableRng, rngs::StdRng};

use crate::crypto::PublicKey;

// === new() ===

#[test]
fn new_accepts_multisig_member_not_on_curve() {
    // A compressed secp256k1 key must start with 0x02 or 0x03, so these bytes
    // are the right length but off the curve. Member keys are not checked
    // against their curves, as in the SDK's committee validation.
    let committee = MultisigCommittee::new_unchecked(
        vec![MultisigMember::new(Secp256k1PublicKey::new([0xff; 33]), 1)],
        1,
    );
    assert!(
        MovePublicKey::new(
            SignatureScheme::Multisig,
            bcs::to_bytes(&committee).unwrap()
        )
        .is_ok()
    );
}

// === new() errors ===

#[test]
fn new_error_on_empty_bytes() {
    assert!(matches!(
        MovePublicKey::new(SignatureScheme::Ed25519, vec![]),
        Err(AccountPublicKeyError::Length {
            expected: 32,
            actual: 0,
            ..
        })
    ));
}

#[test]
fn new_error_on_unsupported_scheme() {
    // BLS12381, ZkLoginAuthenticatorDeprecated, and MoveAuthenticator are
    // recognized by SignatureScheme but not valid for account public keys.
    for scheme in [
        SignatureScheme::Bls12381,
        #[allow(deprecated)]
        SignatureScheme::MoveAuthenticator,
    ] {
        let err = MovePublicKey::new(scheme, vec![0x00]).unwrap_err();
        assert!(
            matches!(err, AccountPublicKeyError::Scheme(_)),
            "unexpected error for {scheme:?}: {err}"
        );
    }
}

#[test]
fn new_error_on_invalid_key_bytes() {
    // Valid ED25519 scheme but garbage raw bytes.
    let err = MovePublicKey::new(SignatureScheme::Ed25519, vec![0x01, 0x02]).unwrap_err();
    assert!(
        matches!(err, AccountPublicKeyError::Length { .. }),
        "unexpected error: {err}"
    );
}

/// The generator point of secp256k1 and of secp256r1, in the forms the curve
/// parsers accept besides the compressed one.
const SECP256K1_G_COMPRESSED_HEX: &str =
    "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
const SECP256K1_G_UNCOMPRESSED_HEX: &str = "0479be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8";
const SECP256K1_G_HYBRID_HEX: &str = "0679be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8";
const SECP256R1_G_COMPRESSED_HEX: &str =
    "036b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296";
const SECP256R1_G_UNCOMPRESSED_HEX: &str = "046b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c2964fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
/// The secp256r1 generator point in the SEC1 compact encoding (prefix 0x05),
/// which decodes to the generator point.
const SECP256R1_G_COMPACT_HEX: &str =
    "056b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296";

#[test]
fn new_accepts_the_compressed_ecdsa_keys() {
    for (scheme, key_hex) in [
        (SignatureScheme::Secp256k1, SECP256K1_G_COMPRESSED_HEX),
        (SignatureScheme::Secp256r1, SECP256R1_G_COMPRESSED_HEX),
        (
            SignatureScheme::PasskeyAuthenticator,
            SECP256R1_G_COMPRESSED_HEX,
        ),
    ] {
        let public_key = MovePublicKey::new(scheme, hex::decode(key_hex).unwrap())
            .unwrap_or_else(|e| panic!("{scheme:?} must accept {key_hex}: {e}"));
        assert_eq!(public_key.signature_scheme(), Ok(scheme));
    }
}

#[test]
fn new_error_on_uncompressed_and_hybrid_ecdsa_keys() {
    for (scheme, key_hex) in [
        (SignatureScheme::Secp256k1, SECP256K1_G_UNCOMPRESSED_HEX),
        (SignatureScheme::Secp256k1, SECP256K1_G_HYBRID_HEX),
        (SignatureScheme::Secp256r1, SECP256R1_G_UNCOMPRESSED_HEX),
        (
            SignatureScheme::PasskeyAuthenticator,
            SECP256R1_G_UNCOMPRESSED_HEX,
        ),
    ] {
        let raw_bytes = hex::decode(key_hex).unwrap();
        // The curve parser takes this form, so only the length check rejects it.
        PublicKey::try_from_bytes(scheme, &raw_bytes)
            .unwrap_or_else(|e| panic!("the {scheme:?} parser must accept {key_hex}: {e}"));
        let err = MovePublicKey::new(scheme, raw_bytes)
            .expect_err("only the compressed form may be stored");
        assert!(
            matches!(err, AccountPublicKeyError::Length { .. }),
            "unexpected error for {scheme:?}: {err}"
        );
    }
}

#[test]
fn new_error_on_compact_secp256r1_keys() {
    let raw_bytes = hex::decode(SECP256R1_G_COMPACT_HEX).unwrap();
    for scheme in [
        SignatureScheme::Secp256r1,
        SignatureScheme::PasskeyAuthenticator,
    ] {
        // The curve parser takes this form, and it has the length of the
        // compressed form.
        PublicKey::try_from_bytes(scheme, &raw_bytes).unwrap_or_else(|e| {
            panic!("the {scheme:?} parser must accept {SECP256R1_G_COMPACT_HEX}: {e}")
        });
        let err = MovePublicKey::new(scheme, raw_bytes.clone())
            .expect_err("only the compressed form may be stored");
        assert!(
            matches!(err, AccountPublicKeyError::CompactEncoding { scheme: s } if s == scheme),
            "unexpected error for {scheme:?}: {err}"
        );
    }
}

#[test]
fn new_accepts_multisig_member_in_compact_encoding() {
    // Member keys are not checked, as in the SDK's committee validation.
    let mut compact = [0u8; 33];
    compact.copy_from_slice(&hex::decode(SECP256R1_G_COMPACT_HEX).unwrap());
    let committee = MultisigCommittee::new(
        vec![MultisigMember::new(Secp256r1PublicKey::new(compact), 1)],
        1,
    )
    .unwrap();
    assert!(
        MovePublicKey::new(
            SignatureScheme::Multisig,
            bcs::to_bytes(&committee).unwrap()
        )
        .is_ok()
    );
}

#[test]
fn new_error_on_multisig_zero_threshold() {
    let committee = MultisigCommittee::new_unchecked(multisig_members(), 0);
    assert_eq!(
        multisig_error(committee),
        "invalid MultiSig committee: Multisig threshold must be non-zero"
    );
}

#[test]
fn new_error_on_multisig_empty_committee() {
    let committee = MultisigCommittee::new_unchecked(vec![], 1);
    assert_eq!(
        multisig_error(committee),
        "invalid MultiSig committee: Multisig committee must have at least one member"
    );
}

#[test]
fn new_error_on_multisig_duplicate_member() {
    let mut members = multisig_members();
    members[1] = members[0].clone();
    let committee = MultisigCommittee::new_unchecked(members, 1);
    assert_eq!(
        multisig_error(committee),
        "invalid MultiSig committee: Duplicate public key"
    );
}

#[test]
fn new_error_on_multisig_weight_below_threshold() {
    // Two members of weight 1 each, so a threshold of 3 cannot be met.
    let committee = MultisigCommittee::new_unchecked(multisig_members(), 3);
    assert_eq!(
        multisig_error(committee),
        "invalid MultiSig committee: Insufficient total weight 2 for threshold 3"
    );
}

#[test]
fn new_error_on_multisig_trailing_bytes() {
    let committee = MultisigCommittee::new(multisig_members(), 1).unwrap();
    let mut bytes = bcs::to_bytes(&committee).unwrap();
    bytes.push(0x00);

    let err = MovePublicKey::new(SignatureScheme::Multisig, bytes)
        .unwrap_err()
        .to_string();
    assert_eq!(err, "invalid MultiSig committee encoding: remaining input");
}

#[test]
fn new_error_on_multisig_mixed_ed25519() {
    // Ed25519 members carry no scheme flag in the address preimage, so two
    // different committees mixing Ed25519 with other key schemes can derive
    // the same address. The SDK's committee validation rejects such committees.
    let ed25519_pk =
        Ed25519PublicKey::new(hex::decode(ED25519_PK_HEX).unwrap().try_into().unwrap());
    let secp256k1_pk =
        Secp256k1PublicKey::new(hex::decode(SECP256K1_PK_HEX).unwrap().try_into().unwrap());
    let committee = MultisigCommittee::new_unchecked(
        vec![
            MultisigMember::new(ed25519_pk, 1),
            MultisigMember::new(secp256k1_pk, 1),
        ],
        1,
    );
    assert_eq!(
        multisig_error(committee),
        "invalid MultiSig committee: Multisig committee mixes Ed25519 with other key schemes"
    );
}

// === address() ===

#[test]
fn address_ed25519_matches_iota_address() {
    let mut rng = seeded_rng();
    let key_pair = SimpleKeypair::from(Ed25519PrivateKey::random_with(&mut rng));
    let expected = key_pair.public_key().derive_address();
    assert_eq!(
        MovePublicKey::from(key_pair.public_key())
            .derive_address()
            .unwrap(),
        expected
    );
}

#[test]
fn address_secp256k1_matches_iota_address() {
    let mut rng = seeded_rng();
    let key_pair = SimpleKeypair::from(Secp256k1PrivateKey::random_with(&mut rng));
    let expected = key_pair.public_key().derive_address();
    assert_eq!(
        MovePublicKey::from(key_pair.public_key())
            .derive_address()
            .unwrap(),
        expected
    );
}

#[test]
fn address_secp256r1_matches_iota_address() {
    let mut rng = seeded_rng();
    let key_pair = SimpleKeypair::from(Secp256r1PrivateKey::random_with(&mut rng));
    let expected = key_pair.public_key().derive_address();
    assert_eq!(
        MovePublicKey::from(key_pair.public_key())
            .derive_address()
            .unwrap(),
        expected
    );
}

#[test]
fn address_multisig_matches_iota_address() {
    let mut rng = seeded_rng();
    let kp1 = Secp256k1PrivateKey::random_with(&mut rng);
    let kp2 = Secp256r1PrivateKey::random_with(&mut rng);
    let multisig_public_key = MultisigCommittee::new(
        vec![
            MultisigMember::new(kp1.public_key(), 1),
            MultisigMember::new(kp2.public_key(), 1),
        ],
        1,
    )
    .unwrap();
    let expected = Address::from(&multisig_public_key);
    assert_eq!(
        MovePublicKey::new(
            SignatureScheme::Multisig,
            bcs::to_bytes(&multisig_public_key).unwrap()
        )
        .unwrap()
        .derive_address()
        .unwrap(),
        expected
    );
}

#[test]
fn address_passkey_matches_iota_address() {
    // Passkey uses Secp256r1 raw bytes but hashes with the Passkey flag (0x06),
    // so the address differs from the Secp256r1 address for the same key.
    let mut rng = seeded_rng();
    let key_pair = SimpleKeypair::from(Secp256r1PrivateKey::random_with(&mut rng));
    let raw = key_pair.public_key().as_ref().to_vec();
    let passkey_public_key =
        PublicKey::try_from_bytes(SignatureScheme::PasskeyAuthenticator, &raw).unwrap();
    let expected = Address::from(&passkey_public_key);

    assert_eq!(
        MovePublicKey::new(SignatureScheme::PasskeyAuthenticator, raw)
            .unwrap()
            .derive_address()
            .unwrap(),
        expected
    );
    // Sanity-check: passkey address is distinct from the Secp256r1 address.
    assert_ne!(expected, key_pair.public_key().derive_address());
}

#[test]
fn validate_error_on_secp256k1_zero_bytes() {
    // 33 zero bytes have the correct length for Secp256k1 but are not a valid
    // compressed curve point (prefix 0x00 is neither 0x02 nor 0x03).
    let mut bcs_bytes = vec![SignatureScheme::Secp256k1.to_u8()];
    bcs_bytes.extend(bcs::to_bytes(&vec![0u8; 33]).unwrap());
    let invalid: MovePublicKey = bcs::from_bytes(&bcs_bytes).unwrap();

    assert!(matches!(
        invalid.validate(),
        Err(AccountPublicKeyError::InvalidCurvePoint {
            scheme: SignatureScheme::Secp256k1
        })
    ));
    // The address is a hash of the bytes, so deriving it does not check the
    // curve point.
    assert!(invalid.derive_address().is_ok());
}

// === Cross-language pin tests (Move ↔ Rust address parity) ===

// Key material shared with the Move test vectors in public_key_tests.move.
const ED25519_PK_HEX: &str = "cc62332e34bb2d5cd69f60efbb2a36cb916c7eb458301ea36636c4dbb012bd88";
const SECP256K1_PK_HEX: &str = "02337cca2171fdbfcfd657fa59881f46269f1e590b5ffab6023686c7ad2ecc2c1c";
const SECP256R1_PK_HEX: &str = "0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a";

#[test]
fn address_multisig_ed25519_only_matches_move_vector() {
    // 1-of-1 Ed25519 MultiSig. Ed25519 members have no scheme-flag prefix in
    // the hash input — the IOTA legacy rule mirrored by update_hasher_with_flag.
    let ed25519_pk =
        Ed25519PublicKey::new(hex::decode(ED25519_PK_HEX).unwrap().try_into().unwrap());
    let multisig_pk = MultisigCommittee::new(vec![MultisigMember::new(ed25519_pk, 1)], 1).unwrap();

    let addr = Address::from(&multisig_pk);
    let expected = Address::new(
        hex::decode("1cc23b51b2e3c8641eea35b29114a53ad7a76643dcb2763d12290a7b83cac525")
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(addr, expected);

    let move_pk = MovePublicKey::new(
        SignatureScheme::Multisig,
        bcs::to_bytes(&multisig_pk).unwrap(),
    )
    .unwrap();
    assert_eq!(move_pk.derive_address().unwrap(), expected);
}

#[test]
fn address_multisig_secp256k1_secp256r1_matches_move_vector() {
    // 1-of-2 Secp256k1 + Secp256r1 MultiSig: pins the scheme-flag prefix of both
    // flagged member types (Secp256k1 = 0x01, Secp256r1 = 0x02).
    let secp256k1_pk =
        Secp256k1PublicKey::new(hex::decode(SECP256K1_PK_HEX).unwrap().try_into().unwrap());
    let secp256r1_pk =
        Secp256r1PublicKey::new(hex::decode(SECP256R1_PK_HEX).unwrap().try_into().unwrap());
    let multisig_pk = MultisigCommittee::new(
        vec![
            MultisigMember::new(secp256k1_pk, 1),
            MultisigMember::new(secp256r1_pk, 1),
        ],
        1,
    )
    .unwrap();

    let addr = Address::from(&multisig_pk);
    let expected = Address::new(
        hex::decode("16cc5f64810dd2ca27d4bf4a884ffd3570800349238b403c072fd6ca6a9a4c97")
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(addr, expected);

    let move_pk = MovePublicKey::new(
        SignatureScheme::Multisig,
        bcs::to_bytes(&multisig_pk).unwrap(),
    )
    .unwrap();
    assert_eq!(move_pk.derive_address().unwrap(), expected);
}

// === Helpers ===

/// The error from building a `MovePublicKey` around `committee`.
fn multisig_error(committee: MultisigCommittee) -> String {
    MovePublicKey::new(
        SignatureScheme::Multisig,
        bcs::to_bytes(&committee).unwrap(),
    )
    .unwrap_err()
    .to_string()
}

/// A valid two-member committee's members, for tests that need to assemble an
/// invalid committee around them.
fn multisig_members() -> Vec<MultisigMember> {
    let mut rng = seeded_rng();
    let kp1 = Secp256k1PrivateKey::random_with(&mut rng);
    let kp2 = Secp256r1PrivateKey::random_with(&mut rng);
    vec![
        MultisigMember::new(kp1.public_key(), 1),
        MultisigMember::new(kp2.public_key(), 1),
    ]
}

fn seeded_rng() -> StdRng {
    StdRng::from_seed([0; 32])
}
