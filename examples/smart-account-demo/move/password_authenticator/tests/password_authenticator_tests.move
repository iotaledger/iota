// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

#[test_only]
module password_authenticator::password_authenticator_tests;

use iota::authenticator_function;
use iota::hash::blake2b256;
use iota::smart_account::{Self, SmartAccount};
use iota::test_scenario::{Self, Scenario};
use iota::test_utils::assert_eq;
use password_authenticator::password_authenticator;
use std::ascii;

const PASSWORD: vector<u8> = b"correct horse battery staple";

#[test]
fun authenticate_accepts_the_password() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario, b"authenticate");

    scenario.next_tx(account_address);
    let account = scenario.take_shared<SmartAccount>();
    password_authenticator::authenticate(
        &account,
        PASSWORD.to_string(),
        &auth_context(),
        scenario.ctx(),
    );

    test_scenario::return_shared(account);
    scenario.end();
}

#[test]
#[expected_failure(abort_code = password_authenticator::EWrongPassword)]
fun authenticate_rejects_a_wrong_password() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario, b"authenticate");

    scenario.next_tx(account_address);
    let account = scenario.take_shared<SmartAccount>();
    password_authenticator::authenticate(
        &account,
        b"wrong".to_string(),
        &auth_context(),
        scenario.ctx(),
    );

    abort
}

#[test]
fun set_password_hash_replaces_the_hash() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario, b"authenticate");

    scenario.next_tx(account_address);
    let mut account = scenario.take_shared<SmartAccount>();
    let new_password = b"another password";
    password_authenticator::set_password_hash(
        &mut account,
        blake2b256(&new_password),
        scenario.ctx(),
    );
    password_authenticator::authenticate(
        &account,
        new_password.to_string(),
        &auth_context(),
        scenario.ctx(),
    );

    test_scenario::return_shared(account);
    scenario.end();
}

#[test]
#[expected_failure(abort_code = smart_account::ETransactionSenderIsNotTheSmartAccount)]
fun set_password_hash_rejects_another_sender() {
    let mut scenario = test_scenario::begin(@0x0);
    create_account(&mut scenario, b"authenticate");

    scenario.next_tx(@0xbad);
    let mut account = scenario.take_shared<SmartAccount>();
    password_authenticator::set_password_hash(&mut account, vector[], scenario.ctx());

    abort
}

#[test]
fun remove_password_hash_returns_the_hash_after_a_switch() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario, b"authenticate_v2");

    scenario.next_tx(account_address);
    let mut account = scenario.take_shared<SmartAccount>();
    let hash = password_authenticator::remove_password_hash(&mut account, scenario.ctx());
    assert_eq(hash, password_hash());
    assert_eq(account.has_field(password_authenticator::field_name_for_testing()), false);

    test_scenario::return_shared(account);
    scenario.end();
}

#[test]
#[expected_failure(abort_code = password_authenticator::EPasswordInUse)]
fun remove_password_hash_rejects_while_the_hash_is_in_use() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario, b"authenticate");

    scenario.next_tx(account_address);
    let mut account = scenario.take_shared<SmartAccount>();
    password_authenticator::remove_password_hash(&mut account, scenario.ctx());

    abort
}

#[test]
#[expected_failure(abort_code = smart_account::ETransactionSenderIsNotTheSmartAccount)]
fun remove_password_hash_rejects_another_sender() {
    let mut scenario = test_scenario::begin(@0x0);
    create_account(&mut scenario, b"authenticate_v2");

    scenario.next_tx(@0xbad);
    let mut account = scenario.take_shared<SmartAccount>();
    password_authenticator::remove_password_hash(&mut account, scenario.ctx());

    abort
}

/// Creates a `SmartAccount` whose authenticator is `function` of this package's
/// `password_authenticator` module, with the hash of `PASSWORD` stored, and returns its
/// address.
fun create_account(scenario: &mut Scenario, function: vector<u8>): address {
    let authenticator = authenticator_function::create_auth_function_ref_v1_for_testing<
        SmartAccount,
    >(
        @password_authenticator,
        ascii::string(b"password_authenticator"),
        ascii::string(function),
    );
    let account_address = smart_account::builder_v1(authenticator, scenario.ctx())
        .with_field(password_authenticator::field_name_for_testing(), password_hash())
        .build_v1();
    scenario.next_tx(account_address);
    account_address
}

/// The Blake2b-256 hash of `PASSWORD`, as the account stores it.
fun password_hash(): vector<u8> {
    let password = PASSWORD;
    blake2b256(&password)
}

fun auth_context(): AuthContext {
    auth_context::new_for_testing(
        b"00000000000000000000000000000000",
        vector[],
        vector[],
        vector[],
        b"00000000000000000000000000000000",
        option::none(),
        option::none(),
        option::none(),
    )
}
