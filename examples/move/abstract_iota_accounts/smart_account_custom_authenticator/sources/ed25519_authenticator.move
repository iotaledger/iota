// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

/// A custom authenticator for `iota::smart_account::SmartAccount`: it checks an
/// Ed25519 signature over the transaction digest against a public key kept in
/// a field of the account.
///
/// The built-in authenticator keeps the account's key in a field that only
/// `iota::smart_account_builtin_authenticator` attaches and detaches, so this
/// authenticator keeps its own key in a field of its own.
module smart_account_custom_authenticator::ed25519_authenticator;

use iota::ed25519;
use iota::smart_account::SmartAccount;
use std::ascii;

// === Errors ===

#[error(code = 0)]
const EInvalidSignature: vector<u8> = b"The signature is not valid for the account's key.";
#[error(code = 1)]
const EKeyInUse: vector<u8> =
    b"The account still uses this authenticator, which needs the key to authenticate.";
#[error(code = 2)]
const EInvalidPublicKey: vector<u8> = b"The public key is not a valid Ed25519 public key.";

// === Structs ===

/// Name of the account field that holds the raw 32-byte Ed25519 public key.
public struct Ed25519PublicKeyFieldName has copy, drop, store {}

// === Public Functions ===

/// Adds the raw 32-byte Ed25519 `public_key` that `authenticate` checks to the
/// account. Aborts if `public_key` is not a valid Ed25519 public key: with
/// such a key, `authenticate` would refuse every transaction of the account.
/// Aborts if the transaction sender is not the account.
public fun add_public_key(account: &mut SmartAccount, public_key: vector<u8>, ctx: &TxContext) {
    assert!(ed25519::ed25519_validate_pubkey(&public_key), EInvalidPublicKey);
    account.add_field(Ed25519PublicKeyFieldName {}, public_key, ctx);
}

/// Removes the key that `add_public_key` added and returns it. Aborts if the
/// transaction sender is not the account, and while the account's
/// authenticator is this module's `authenticate`: without the key, it would
/// refuse every transaction, including the one that switches the account to
/// another authenticator. Switch first, then remove the key, for example in
/// the same transaction.
public fun remove_public_key(account: &mut SmartAccount, ctx: &TxContext): vector<u8> {
    account.ensure_tx_sender_is_smart_account(ctx);
    // The names are compared, not the package: an upgraded copy of this
    // package has another ID but the same function.
    let authenticator = account.borrow_auth_function_ref_v1();
    assert!(
        authenticator.module_name() != &ascii::string(b"ed25519_authenticator")
            || authenticator.function_name() != &ascii::string(b"authenticate"),
        EKeyInUse,
    );
    account.remove_field(Ed25519PublicKeyFieldName {}, ctx)
}

/// Returns the key that `add_public_key` added.
public fun public_key(account: &SmartAccount): &vector<u8> {
    account.borrow_field(Ed25519PublicKeyFieldName {})
}

#[test_only]
public fun field_name_for_testing(): Ed25519PublicKeyFieldName {
    Ed25519PublicKeyFieldName {}
}

// === Authenticators ===

/// Authenticates a transaction of `account` with `signature`, an Ed25519
/// signature over the transaction digest by the account's key.
#[authenticator]
public fun authenticate(
    account: &SmartAccount,
    signature: vector<u8>,
    _: &AuthContext,
    ctx: &TxContext,
) {
    assert!(
        ed25519::ed25519_verify(&signature, public_key(account), ctx.digest()),
        EInvalidSignature,
    );
}
