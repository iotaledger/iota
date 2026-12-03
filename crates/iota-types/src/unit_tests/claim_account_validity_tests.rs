// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Validity checks of a `ClaimAccount` that depend on the transaction around
//! the claim: the sender it is sent from and the gas it declares.

use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use iota_sdk_types::{
    Address, ClaimAccountTransaction, ObjectDigest, ObjectId, ObjectReference, SignatureScheme,
    SmartAccountClaim, Transaction, Version,
    crypto::{MULTISIG_COMMITTEE_SIZE_MAX, MultisigCommittee, MultisigMember, PublicKey},
};

use crate::{
    crypto::{AccountPrivateKey, get_key_pair},
    error::UserInputError,
    gas::fill_in_unset_simulation_gas,
    object::Object,
    transaction::{
        InputObjectKind, InputObjects, ObjectReadResult, TransactionAPI, TransactionKind,
    },
};

/// The latest version on a chain other than testnet and mainnet, which enables
/// the built-in authenticators, with the claim kind turned on together with the
/// bounds on a claim's cost that it needs.
fn config() -> ProtocolConfig {
    let mut config = ProtocolConfig::get_for_version(ProtocolVersion::MAX, Chain::Unknown);
    config.enable_claim_account_for_testing();
    config
}

fn gas_ref() -> ObjectReference {
    ObjectReference::new(ObjectId::random(), Version::from(1), ObjectDigest::random())
}

/// An Ed25519 claim and the address its key derives.
fn ed25519_claim() -> (SmartAccountClaim, Address) {
    let (sender, private_key): (Address, AccountPrivateKey) = get_key_pair();
    let claim = SmartAccountClaim::new(&PublicKey::Ed25519(private_key.public_key()));
    (claim, sender)
}

/// A MultiSig claim of a committee with `size` Ed25519 members and threshold
/// one, the address the committee derives, and the address of its first
/// member.
fn multisig_claim_of_size(size: usize) -> (SmartAccountClaim, Address, Address) {
    let keys: Vec<(Address, AccountPrivateKey)> = (0..size).map(|_| get_key_pair()).collect();
    let committee = MultisigCommittee::new(
        keys.iter()
            .map(|(_, key)| MultisigMember::new(key.public_key(), 1))
            .collect(),
        1,
    )
    .expect("a valid committee");
    let claim = SmartAccountClaim::new_multisig(&committee);
    (claim, committee.derive_address(), keys[0].0)
}

/// A MultiSig claim, the address its committee derives, and the address of
/// one of its members.
fn multisig_claim() -> (SmartAccountClaim, Address, Address) {
    multisig_claim_of_size(2)
}

/// A claim of a MultiSig address with the largest committee the chain
/// accepts, so its key bytes are the largest a claim can carry.
fn largest_multisig_claim() -> (SmartAccountClaim, Address) {
    let (claim, sender, _) = multisig_claim_of_size(MULTISIG_COMMITTEE_SIZE_MAX);
    (claim, sender)
}

fn claim_tx(claim: SmartAccountClaim, sender: Address) -> Transaction {
    claim_tx_with_budget_and_price(claim, sender, 100_000_000, 1)
}

fn claim_tx_with_budget_and_price(
    claim: SmartAccountClaim,
    sender: Address,
    budget: u64,
    gas_price: u64,
) -> Transaction {
    Transaction::new(
        TransactionKind::new_claim_account(ClaimAccountTransaction::new_smart_account(claim)),
        sender,
        gas_ref(),
        budget,
        gas_price,
    )
}

/// The smallest budget the validity check accepts for `claim` at `gas_price`,
/// read back from the rejection of a zero budget.
fn floor_for(
    claim: SmartAccountClaim,
    sender: Address,
    gas_price: u64,
    config: &ProtocolConfig,
) -> u64 {
    match claim_tx_with_budget_and_price(claim, sender, 0, gas_price).validity_check(config) {
        Err(UserInputError::GasBudgetTooLow { min_budget, .. }) => min_budget,
        other => panic!("a zero budget must be rejected by the gas floor, got {other:?}"),
    }
}

#[test]
fn claim_whose_key_does_not_derive_the_sender_is_rejected() {
    let (claim, _) = ed25519_claim();
    let (other_sender, _): (Address, AccountPrivateKey) = get_key_pair();
    assert!(matches!(
        claim_tx(claim, other_sender).validity_check(&config()),
        Err(UserInputError::IncorrectUserSignature { .. })
    ));

    // A member's own address is not the committee's address.
    let (claim, _, member_address) = multisig_claim();
    assert!(matches!(
        claim_tx(claim, member_address).validity_check(&config()),
        Err(UserInputError::IncorrectUserSignature { .. })
    ));
}

#[test]
fn disabled_claim_kind_is_reported_before_the_sender_check() {
    let (claim, _) = ed25519_claim();
    let (other_sender, _): (Address, AccountPrivateKey) = get_key_pair();
    let mut config = config();
    config.set_enable_claim_account_transaction_for_testing(false);

    assert!(matches!(
        claim_tx(claim, other_sender).validity_check(&config),
        Err(UserInputError::Unsupported(_))
    ));
}

#[test]
fn claim_below_the_gas_floor_is_rejected() {
    let (claim, sender) = ed25519_claim();
    let config = config();
    let floor = floor_for(claim.clone(), sender, 1, &config);

    let err = claim_tx_with_budget_and_price(claim.clone(), sender, floor - 1, 1)
        .validity_check(&config)
        .expect_err("a budget below the floor must be rejected");
    assert!(matches!(
        err,
        UserInputError::GasBudgetTooLow { min_budget, .. } if min_budget == floor
    ));

    claim_tx_with_budget_and_price(claim, sender, floor, 1)
        .validity_check(&config)
        .expect("exactly the floor must pass");
}

#[test]
fn claim_floor_covers_the_computation_bucket_at_the_declared_gas_price() {
    let (claim, sender) = ed25519_claim();
    let config = config();
    let gas_price = config.max_gas_price();

    // Execution charges at least one rounding bucket of computation units at
    // the transaction's own gas price, so a floor that ignores the price lets
    // a claim at the highest admissible price run out of gas.
    let floor = floor_for(claim, sender, gas_price, &config);
    assert!(
        floor > config.gas_rounding_step() * gas_price,
        "floor {floor} does not cover one computation bucket at gas price {gas_price}"
    );
}

#[test]
fn claim_floor_grows_with_the_key_size() {
    let config = config();
    let (ed25519_claim, ed25519_sender) = ed25519_claim();
    let (multisig_claim, multisig_sender) = largest_multisig_claim();

    // The key is stored on the account object, so the storage a claim pays for
    // grows with the key bytes it carries.
    let ed25519_floor = floor_for(ed25519_claim, ed25519_sender, 1, &config);
    let multisig_floor = floor_for(multisig_claim.clone(), multisig_sender, 1, &config);
    assert!(
        multisig_floor > ed25519_floor,
        "multisig floor {multisig_floor} must exceed the Ed25519 floor {ed25519_floor}"
    );
    assert!(matches!(
        claim_tx_with_budget_and_price(multisig_claim, multisig_sender, ed25519_floor, 1)
            .validity_check(&config),
        Err(UserInputError::GasBudgetTooLow { .. })
    ));
}

#[test]
fn disabled_claim_kind_skips_the_gas_floor() {
    let (claim, sender) = ed25519_claim();
    let mut config = config();
    config.set_enable_claim_account_transaction_for_testing(false);

    // The kind is rejected as unsupported, not for its budget.
    assert!(matches!(
        claim_tx_with_budget_and_price(claim, sender, 0, 1).validity_check(&config),
        Err(UserInputError::Unsupported(_))
    ));
}

#[test]
fn simulation_fills_in_an_unset_claim_budget_no_lower_than_the_gas_floor() {
    let (claim, sender) = ed25519_claim();
    let config = config();
    let reference_gas_price = 1_000;
    let floor = floor_for(claim.clone(), sender, reference_gas_price, &config);
    assert!(
        floor > config.base_tx_cost_fixed() * reference_gas_price,
        "the claim floor {floor} must be above the minimum budget of any transaction"
    );

    // The gas price and the gas budget a simulation fills in for a claim that
    // declares `gas_price`, zero for unset, leaves its gas budget unset and
    // pays with a coin holding `balance`.
    let filled_gas = |gas_price: u64, balance: u64| {
        let coin = Object::new_gas_with_balance_and_owner_for_testing(balance, sender);
        let coin_ref = coin.object_ref();
        let input_objects = InputObjects::new(vec![ObjectReadResult::new(
            InputObjectKind::ImmOrOwnedMoveObject(coin_ref),
            coin.into(),
        )]);
        let mut transaction = Transaction::new(
            TransactionKind::new_claim_account(ClaimAccountTransaction::new_smart_account(
                claim.clone(),
            )),
            sender,
            coin_ref,
            0,
            gas_price,
        );
        fill_in_unset_simulation_gas(
            &mut transaction,
            &input_objects,
            reference_gas_price,
            &config,
        );
        (transaction.gas_price(), transaction.gas_budget())
    };

    // A coin that covers the floor backs the budget with its whole balance.
    assert_eq!(filled_gas(0, floor + 1), (reference_gas_price, floor + 1));
    // A coin below the floor leaves the budget at the floor, so the gas checks
    // report the balance and not a budget the caller never set.
    assert_eq!(filled_gas(0, floor - 1), (reference_gas_price, floor));

    // The floor is the one at the gas price the claim declares, not at the
    // reference gas price.
    let declared_gas_price = 2 * reference_gas_price;
    let floor_at_declared_price = floor_for(claim.clone(), sender, declared_gas_price, &config);
    assert!(floor_at_declared_price > floor);
    assert_eq!(
        filled_gas(declared_gas_price, floor_at_declared_price - 1),
        (declared_gas_price, floor_at_declared_price)
    );
}

/// The BCS bytes of a MultiSig committee of `members` with `threshold`, built
/// without the committee's own validation, so that they can describe a
/// committee the chain refuses.
fn committee_bytes(members: &[MultisigMember], threshold: u16) -> Vec<u8> {
    let mut bytes = bcs::to_bytes(members).expect("the members encode");
    bytes.extend(threshold.to_le_bytes());
    bytes
}

/// A key of every scheme a claim accepts passes when it derives the sender,
/// with each sender derived from the typed key rather than from the claim's
/// bytes. A key the chain cannot hold, of a scheme without a public key or not
/// in its compressed form, or a committee that fails the committee rules, is
/// refused as unsupported before the sender is compared, each with its own
/// error. The same Secp256r1 bytes under the Passkey flag derive another
/// address.
#[test]
fn claim_key_validity_for_every_scheme() {
    use iota_sdk_crypto::{
        ed25519::Ed25519PrivateKey, secp256k1::Secp256k1PrivateKey, secp256r1::Secp256r1PrivateKey,
    };
    use iota_sdk_types::PasskeyPublicKey;

    let config = config();
    let claim = |scheme: u8, raw: Vec<u8>| SmartAccountClaim {
        public_key_scheme: scheme,
        public_key_raw_bytes: raw,
    };
    let bytes = |key: &dyn AsRef<[u8]>| key.as_ref().to_vec();

    let k1 = Secp256k1PrivateKey::random().public_key();
    let r1 = Secp256r1PrivateKey::random().public_key();
    let other_r1 = Secp256r1PrivateKey::random().public_key();
    let ed25519 = Ed25519PrivateKey::random().public_key();
    let member = |public_key: PublicKey, weight| MultisigMember::new(public_key, weight);
    let ed25519_members = [
        member(PublicKey::Ed25519(ed25519), 1),
        member(
            PublicKey::Ed25519(Ed25519PrivateKey::random().public_key()),
            1,
        ),
    ];
    let valid_members = [
        member(PublicKey::Secp256k1(k1), 1),
        member(PublicKey::Secp256r1(r1), 1),
    ];
    let valid_committee = committee_bytes(&valid_members, 2);
    assert_eq!(
        valid_committee,
        bcs::to_bytes(&MultisigCommittee::new(valid_members.to_vec(), 2).unwrap()).unwrap(),
        "the hand-built bytes must be those of a committee"
    );
    let passkey_address = PasskeyPublicKey::new(r1).derive_address();
    for (scheme, raw, sender) in [
        (
            SignatureScheme::Ed25519,
            bytes(&ed25519),
            ed25519.derive_address(),
        ),
        (SignatureScheme::Secp256k1, bytes(&k1), k1.derive_address()),
        (SignatureScheme::Secp256r1, bytes(&r1), r1.derive_address()),
        (
            SignatureScheme::PasskeyAuthenticator,
            bytes(&r1),
            passkey_address,
        ),
        (
            SignatureScheme::Multisig,
            valid_committee.clone(),
            MultisigCommittee::new(valid_members.to_vec(), 2)
                .unwrap()
                .derive_address(),
        ),
        (
            SignatureScheme::Multisig,
            committee_bytes(&ed25519_members, 1),
            MultisigCommittee::new(ed25519_members.to_vec(), 1)
                .unwrap()
                .derive_address(),
        ),
    ] {
        claim_tx(claim(scheme.to_u8(), raw), sender)
            .validity_check(&config)
            .unwrap_or_else(|error| panic!("a {scheme:?} claim must pass: {error:?}"));
    }
    assert_ne!(passkey_address, r1.derive_address());
    assert_eq!(
        claim_tx(
            claim(SignatureScheme::PasskeyAuthenticator.to_u8(), bytes(&r1)),
            r1.derive_address(),
        )
        .validity_check(&config),
        Err(UserInputError::IncorrectUserSignature {
            error: format!(
                "claimed public key derives {passkey_address} but the sender is {}",
                r1.derive_address()
            ),
        })
    );

    let mut with_trailing_byte = valid_committee;
    with_trailing_byte.push(0);
    let eleven_members: Vec<_> = (0..MULTISIG_COMMITTEE_SIZE_MAX + 1)
        .map(|_| {
            member(
                PublicKey::Secp256r1(Secp256r1PrivateKey::random().public_key()),
                1,
            )
        })
        .collect();
    let mut uncompressed = vec![0x04];
    uncompressed.extend([0x11; 64]);

    let refused = [
        (
            "uncompressed key",
            SignatureScheme::Secp256k1.to_u8(),
            uncompressed,
            "invalid claim account public key: Invalid public key bytes: 65 bytes, expected 33",
        ),
        (
            "BLS flag",
            SignatureScheme::Bls12381.to_u8(),
            bytes(&r1),
            "invalid claim account public key: Unsupported signature scheme for account public key: Bls12381",
        ),
        (
            "zkLogin flag",
            0x05,
            bytes(&r1),
            "invalid claim account public key scheme: invalid signature scheme: 0x05",
        ),
        (
            "MoveAuthenticator flag",
            SignatureScheme::MoveAuthenticator.to_u8(),
            bytes(&r1),
            "invalid claim account public key: Unsupported signature scheme for account public key: MoveAuthenticator",
        ),
        (
            "unknown flag",
            0xff,
            bytes(&r1),
            "invalid claim account public key scheme: invalid signature scheme: 0xff",
        ),
        (
            "Ed25519 key under the Secp256k1 flag",
            SignatureScheme::Secp256k1.to_u8(),
            bytes(&ed25519),
            "invalid claim account public key: Invalid public key bytes: 32 bytes, expected 33",
        ),
        (
            "zero weight",
            SignatureScheme::Multisig.to_u8(),
            committee_bytes(
                &[
                    member(PublicKey::Secp256k1(k1), 0),
                    member(PublicKey::Secp256r1(r1), 1),
                ],
                1,
            ),
            "invalid claim account public key: Invalid MultisigCommittee: Multisig committee contains a member with zero weight",
        ),
        (
            "threshold above the weights",
            SignatureScheme::Multisig.to_u8(),
            committee_bytes(&valid_members, 3),
            "invalid claim account public key: Invalid MultisigCommittee: Insufficient total weight 2 for threshold 3",
        ),
        (
            "zero threshold",
            SignatureScheme::Multisig.to_u8(),
            committee_bytes(&valid_members, 0),
            "invalid claim account public key: Invalid MultisigCommittee: Multisig threshold must be non-zero",
        ),
        (
            "duplicate member",
            SignatureScheme::Multisig.to_u8(),
            committee_bytes(
                &[
                    member(PublicKey::Secp256r1(r1), 1),
                    member(PublicKey::Secp256r1(r1), 1),
                ],
                1,
            ),
            "invalid claim account public key: Invalid MultisigCommittee: Duplicate public key",
        ),
        (
            "eleven members",
            SignatureScheme::Multisig.to_u8(),
            committee_bytes(&eleven_members, 1),
            "invalid claim account public key: Invalid MultisigCommittee: Multisig committee size 11 exceeds maximum size of 10 members",
        ),
        (
            "no member",
            SignatureScheme::Multisig.to_u8(),
            committee_bytes(&[], 1),
            "invalid claim account public key: Invalid MultisigCommittee: Multisig committee must have at least one member",
        ),
        (
            "Ed25519 member mixed with another scheme",
            SignatureScheme::Multisig.to_u8(),
            committee_bytes(
                &[
                    member(PublicKey::Ed25519(ed25519), 1),
                    member(PublicKey::Secp256r1(other_r1), 1),
                ],
                1,
            ),
            "invalid claim account public key: Invalid MultisigCommittee: Multisig committee mixes Ed25519 with other key schemes",
        ),
        (
            "trailing byte",
            SignatureScheme::Multisig.to_u8(),
            with_trailing_byte,
            "invalid claim account public key: Invalid MultisigCommittee: remaining input",
        ),
    ];
    let (sender, _): (Address, AccountPrivateKey) = get_key_pair();
    for (case, scheme, raw, error) in refused {
        assert_eq!(
            claim_tx(claim(scheme, raw), sender).validity_check(&config),
            Err(UserInputError::Unsupported(error.to_string())),
            "{case}"
        );
    }
}

/// A claim carries plain signatures only: a gas owner whose
/// `MoveAuthenticator` failed at execution would leave the claim kept without
/// its account. The rule that a transaction with a `MoveAuthenticator` is
/// programmable rejects it.
#[test]
fn claim_signed_with_a_move_authenticator_is_rejected() {
    use iota_sdk_types::{
        MoveAuthenticator, MoveAuthenticatorV1, SenderSignedTransaction, SharedObjectReference,
        UserSignature,
    };

    use crate::{
        error::IotaError,
        transaction::{SenderSignedTransactionAPI, TxValidityCheckContext},
    };

    let config = config();
    let (claim, sender) = ed25519_claim();
    let authenticator = MoveAuthenticatorV1::new(
        vec![],
        vec![],
        SharedObjectReference::new(sender.into(), Version::from(1), false),
    );
    let tx = SenderSignedTransaction::new(
        claim_tx(claim, sender),
        vec![UserSignature::MoveAuthenticator(MoveAuthenticator::from(
            authenticator,
        ))],
    );

    let error = tx
        .validity_check(&TxValidityCheckContext {
            config: &config,
            epoch: 0,
        })
        .unwrap_err();
    assert!(
        matches!(
            &error,
            IotaError::UserInput {
                error: UserInputError::Unsupported(message)
            } if message.contains("programmable")
        ),
        "{error:?}"
    );
}
