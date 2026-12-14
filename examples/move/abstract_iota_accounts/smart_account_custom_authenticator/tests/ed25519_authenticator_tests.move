// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

#[test_only]
module smart_account_custom_authenticator::ed25519_authenticator_tests;

use iota::authenticator_function;
use iota::smart_account::{Self, SmartAccount};
use iota::test_scenario::{Self, Scenario};
use iota::test_utils::assert_eq;
use smart_account_custom_authenticator::ed25519_authenticator::{Self, Ed25519PublicKeyFieldName};
use std::ascii;

/// An Ed25519 key, a transaction digest and the key's signature over it.
const PUBLIC_KEY: vector<u8> = x"cc62332e34bb2d5cd69f60efbb2a36cb916c7eb458301ea36636c4dbb012bd88";
const DIGEST: vector<u8> = x"315f5bdb76d078c43b8ac0064e4a0164612b1fce77c869345bfc94c75894edd3";
const SIGNATURE: vector<u8> =
    x"cce72947906dbae4c166fc01fd096432784032be43db540909bc901dbc057992b4d655ca4f4355cf0868e1266baacf6919902969f063e74162f8f04bc4056105";
const WRONG_SIGNATURE: vector<u8> =
    x"cce72947906dbae4c166fc01fd096432784032be43db540909bc901dbc057992b4d655ca4f4355cf0868e1266baacf6919902969f063e74162f8f04bc40561aa";

#[test]
fun add_public_key_stores_the_key() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario);

    scenario.next_tx(account_address);
    let account = scenario.take_shared<SmartAccount>();
    assert_eq(*ed25519_authenticator::public_key(&account), PUBLIC_KEY);

    test_scenario::return_shared(account);
    scenario.end();
}

#[test]
fun authenticate_accepts_the_key_signature() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario);

    scenario.next_tx(account_address);
    let account = scenario.take_shared<SmartAccount>();
    let ctx = tx_context::new(account_address, DIGEST, 0, 0, 0);
    ed25519_authenticator::authenticate(&account, SIGNATURE, &auth_context(), &ctx);

    test_scenario::return_shared(account);
    scenario.end();
}

#[test]
#[expected_failure(abort_code = ed25519_authenticator::EInvalidSignature)]
fun authenticate_rejects_a_wrong_signature() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario);

    scenario.next_tx(account_address);
    let account = scenario.take_shared<SmartAccount>();
    let ctx = tx_context::new(account_address, DIGEST, 0, 0, 0);
    ed25519_authenticator::authenticate(&account, WRONG_SIGNATURE, &auth_context(), &ctx);

    abort
}

#[test]
fun remove_public_key_returns_the_key_after_a_switch() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account_with_authenticator(&mut scenario, b"authenticate_v2");

    scenario.next_tx(account_address);
    let mut account = scenario.take_shared<SmartAccount>();
    let public_key = ed25519_authenticator::remove_public_key(&mut account, scenario.ctx());
    assert_eq(public_key, PUBLIC_KEY);
    assert_eq(account.has_field(ed25519_authenticator_field_name()), false);

    test_scenario::return_shared(account);
    scenario.end();
}

#[test]
#[expected_failure(abort_code = ed25519_authenticator::EKeyInUse)]
fun remove_public_key_rejects_while_the_key_is_in_use() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario);

    scenario.next_tx(account_address);
    let mut account = scenario.take_shared<SmartAccount>();
    ed25519_authenticator::remove_public_key(&mut account, scenario.ctx());

    abort
}

#[test]
#[expected_failure(abort_code = smart_account::ETransactionSenderIsNotTheSmartAccount)]
fun remove_public_key_rejects_another_sender() {
    let mut scenario = test_scenario::begin(@0x0);
    create_account_with_authenticator(&mut scenario, b"authenticate_v2");

    scenario.next_tx(@0xbad);
    let mut account = scenario.take_shared<SmartAccount>();
    ed25519_authenticator::remove_public_key(&mut account, scenario.ctx());

    abort
}

#[test]
#[expected_failure(abort_code = smart_account::ETransactionSenderIsNotTheSmartAccount)]
fun add_public_key_rejects_another_sender() {
    let mut scenario = test_scenario::begin(@0x0);
    create_account(&mut scenario);

    scenario.next_tx(@0xbad);
    let mut account = scenario.take_shared<SmartAccount>();
    ed25519_authenticator::add_public_key(&mut account, PUBLIC_KEY, scenario.ctx());

    abort
}

#[test]
#[expected_failure(abort_code = ed25519_authenticator::EInvalidPublicKey)]
fun add_public_key_rejects_an_invalid_key() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account_with_authenticator(&mut scenario, b"authenticate_v2");

    scenario.next_tx(account_address);
    let mut account = scenario.take_shared<SmartAccount>();
    ed25519_authenticator::remove_public_key(&mut account, scenario.ctx());
    ed25519_authenticator::add_public_key(&mut account, b"not a key", scenario.ctx());

    abort
}

#[test]
#[expected_failure(abort_code = 0, location = iota::dynamic_field)]
fun add_public_key_rejects_a_second_key() {
    let mut scenario = test_scenario::begin(@0x0);
    let account_address = create_account(&mut scenario);

    scenario.next_tx(account_address);
    let mut account = scenario.take_shared<SmartAccount>();
    ed25519_authenticator::add_public_key(&mut account, PUBLIC_KEY, scenario.ctx());

    abort
}

/// Creates a `SmartAccount` that `ed25519_authenticator::authenticate`
/// authenticates, with `PUBLIC_KEY` added, and returns its address.
fun create_account(scenario: &mut Scenario): address {
    create_account_with_authenticator(scenario, b"authenticate")
}

/// Creates a `SmartAccount` whose authenticator is `function` of this
/// package's `ed25519_authenticator` module, with `PUBLIC_KEY` added, and
/// returns its address.
fun create_account_with_authenticator(scenario: &mut Scenario, function: vector<u8>): address {
    let authenticator = authenticator_function::create_auth_function_ref_v1_for_testing<
        SmartAccount,
    >(
        @smart_account_custom_authenticator,
        ascii::string(b"ed25519_authenticator"),
        ascii::string(function),
    );
    let account_address = smart_account::builder_v1(authenticator, scenario.ctx())
        .with_field(ed25519_authenticator_field_name(), PUBLIC_KEY)
        .build_v1();
    scenario.next_tx(account_address);
    account_address
}

fun ed25519_authenticator_field_name(): Ed25519PublicKeyFieldName {
    ed25519_authenticator::field_name_for_testing()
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
