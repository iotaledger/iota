// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

/// A hello-world authenticator for `SmartAccount`: the account stores the hash of a password,
/// and a transaction is accepted when it carries the password.
///
/// Do not use it to protect funds. The password is an argument of the transaction, so everyone
/// who sees one transaction of the account can take the account over.
module password_authenticator::password_authenticator;

use iota::hash::blake2b256;
use iota::smart_account::SmartAccount;
use std::ascii;
use std::string::String;

#[error(code = 0)]
const EWrongPassword: vector<u8> = b"Wrong password.";
#[error(code = 1)]
const EPasswordInUse: vector<u8> =
    b"The account still uses this authenticator, which needs the password hash.";

/// Name of the account field that holds the Blake2b-256 hash of the password.
public struct PasswordHashFieldName has copy, drop, store {}

/// Stores `password_hash`, the Blake2b-256 hash of the password, on the account. Replaces the
/// hash stored before, if any.
///
/// Aborts if the transaction sender is not the account.
public fun set_password_hash(
    account: &mut SmartAccount,
    password_hash: vector<u8>,
    ctx: &TxContext,
) {
    let name = PasswordHashFieldName {};
    if (account.has_field(name)) {
        account.rotate_field<_, vector<u8>>(name, password_hash, ctx);
    } else {
        account.add_field(name, password_hash, ctx);
    }
}

/// Removes the password hash from the account and returns it.
///
/// Aborts if the transaction sender is not the account, or if no hash is stored. Aborts too
/// while the account's authenticator is this module's `authenticate`: without the hash, it
/// would refuse every transaction, including the one that switches the account to another
/// authenticator. Switch first, then remove the hash.
public fun remove_password_hash(account: &mut SmartAccount, ctx: &TxContext): vector<u8> {
    account.ensure_tx_sender_is_smart_account(ctx);
    let authenticator = account.borrow_auth_function_ref_v1();
    assert!(
        authenticator.module_name() != &ascii::string(b"password_authenticator")
            || authenticator.function_name() != &ascii::string(b"authenticate"),
        EPasswordInUse,
    );
    account.remove_field(PasswordHashFieldName {}, ctx)
}

#[test_only]
public fun field_name_for_testing(): PasswordHashFieldName {
    PasswordHashFieldName {}
}

/// Accepts the transaction if `password` hashes to the hash stored on the account.
///
/// Aborts with `EWrongPassword` otherwise, and if no hash is stored.
#[authenticator]
public fun authenticate(account: &SmartAccount, password: String, _: &AuthContext, _: &TxContext) {
    let expected: &vector<u8> = account.borrow_field(PasswordHashFieldName {});
    assert!(blake2b256(password.as_bytes()) == *expected, EWrongPassword);
}
