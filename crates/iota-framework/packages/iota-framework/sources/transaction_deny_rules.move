// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

/// This module holds the consensus-governed transaction deny rules: the
/// stake-weighted aggregate of the validators' deny rule proposals, mirrored
/// on-chain by `TransactionDenyRulesUpdate` and `TransactionDenyRulesUpdateV2`
/// system transactions carrying add/remove deltas.
module iota::transaction_deny_rules;

use iota::event;
use iota::linked_table::{Self, LinkedTable};
use iota::vec_set::{Self, VecSet};
use iota::versioned::{Self, Versioned};
use std::string::String;

/// Sender is not @0x0 the system address.
const ENotSystemAddress: u64 = 0;
const EWrongInnerVersion: u64 = 1;

const VERSION_V1: u64 = 1;
const VERSION_V2: u64 = 2;

// The names of the switches a `TransactionDenyRulesInnerV1` has fields for.
const PACKAGE_PUBLISH_DISABLED: vector<u8> = b"package_publish_disabled";
const PACKAGE_UPGRADE_DISABLED: vector<u8> = b"package_upgrade_disabled";
const SHARED_OBJECT_DISABLED: vector<u8> = b"shared_object_disabled";
const USER_TRANSACTION_DISABLED: vector<u8> = b"user_transaction_disabled";
const RECEIVING_OBJECTS_DISABLED: vector<u8> = b"receiving_objects_disabled";
const MOVE_AUTHENTICATOR_DISABLED: vector<u8> = b"move_authenticator_disabled";

/// Singleton shared object which stores the active transaction deny rules.
/// The actual state is stored in a versioned inner field.
public struct TransactionDenyRules has key {
    id: UID,
    inner: Versioned,
}

/// The deny lists are `LinkedTable` membership sets (the `bool` value is
/// always `true` and never read): each entry is its own child object, so
/// capacity is not bounded by the size of a single Move object, and updates
/// add and remove entries without touching the rest. The linked keys let any
/// reader enumerate the full set by walking `front` → `next` with plain
/// child-object reads, without a dynamic-field index — a plain `Table` cannot
/// be read back whole by a party that does not already know the keys.
public struct TransactionDenyRulesInnerV1 has store {
    version: u64,
    /// Addresses denied as transaction sender or gas sponsor.
    denied_addresses: LinkedTable<address, bool>,
    /// Objects denied as transaction inputs or receiving objects.
    denied_objects: LinkedTable<ID, bool>,
    /// Packages denied as a (transitive) dependency of any command.
    denied_packages: LinkedTable<ID, bool>,
    /// Denies all package publishing.
    package_publish_disabled: bool,
    /// Denies all package upgrades.
    package_upgrade_disabled: bool,
    /// Denies transactions that use shared objects as inputs.
    shared_object_disabled: bool,
    /// Denies all user transactions (kill switch).
    user_transaction_disabled: bool,
    /// Denies transactions that contain receiving objects.
    receiving_objects_disabled: bool,
    /// Denies transactions whose sender or sponsor signs with a Move
    /// authenticator, the built-in one included.
    move_authenticator_disabled: bool,
}

/// The deny lists as in `TransactionDenyRulesInnerV1`, with the switches that
/// are on named in one set, so a new switch needs no new version.
public struct TransactionDenyRulesInnerV2 has store {
    /// Addresses denied as transaction sender or gas sponsor.
    denied_addresses: LinkedTable<address, bool>,
    /// Objects denied as transaction inputs or receiving objects.
    denied_objects: LinkedTable<ID, bool>,
    /// Packages denied as a (transitive) dependency of any command.
    denied_packages: LinkedTable<ID, bool>,
    /// The names of the switches that are on, such as
    /// `claim_account_disabled`. The protocol version decides which names
    /// validators accept.
    switches: VecSet<String>,
}

/// Emitted on every update; the event stream is the audit history of the
/// network's deny rules. Carries the delta the update transaction requested
/// (tolerated no-ops included), the resulting switch states, and the
/// post-update size of each deny list.
public struct TransactionDenyRulesUpdated has copy, drop {
    /// The epoch in which the update was executed.
    epoch: u64,
    /// Addresses added to / removed from the sender-or-sponsor deny list.
    added_addresses: vector<address>,
    removed_addresses: vector<address>,
    /// Objects added to / removed from the input-or-receiving deny list.
    added_objects: vector<ID>,
    removed_objects: vector<ID>,
    /// Packages added to / removed from the dependency deny list.
    added_packages: vector<ID>,
    removed_packages: vector<ID>,
    /// Denies all package publishing.
    package_publish_disabled: bool,
    /// Denies all package upgrades.
    package_upgrade_disabled: bool,
    /// Denies transactions that use shared objects as inputs.
    shared_object_disabled: bool,
    /// Denies all user transactions (kill switch).
    user_transaction_disabled: bool,
    /// Denies transactions that contain receiving objects.
    receiving_objects_disabled: bool,
    /// Denies transactions whose sender or sponsor signs with a Move
    /// authenticator, the built-in one included.
    move_authenticator_disabled: bool,
    /// Deny list sizes after applying the delta.
    denied_addresses_len: u64,
    denied_objects_len: u64,
    denied_packages_len: u64,
}

/// Emitted on every `update_v2`. Carries what `TransactionDenyRulesUpdated`
/// does, with the switches that are on after the update named in one list.
public struct TransactionDenyRulesUpdatedV2 has copy, drop {
    /// The epoch in which the update was executed.
    epoch: u64,
    /// Addresses added to / removed from the sender-or-sponsor deny list.
    added_addresses: vector<address>,
    removed_addresses: vector<address>,
    /// Objects added to / removed from the input-or-receiving deny list.
    added_objects: vector<ID>,
    removed_objects: vector<ID>,
    /// Packages added to / removed from the dependency deny list.
    added_packages: vector<ID>,
    removed_packages: vector<ID>,
    /// The names of the switches that are on after the update.
    switches: vector<String>,
    /// Deny list sizes after applying the delta.
    denied_addresses_len: u64,
    denied_objects_len: u64,
    denied_packages_len: u64,
}

#[allow(unused_function)]
/// Create and share the TransactionDenyRules object with no rules active.
/// This function is called exactly once, by the `TransactionDenyRulesCreate`
/// end-of-epoch transaction that first creates the object.
fun create(ctx: &mut TxContext) {
    assert!(ctx.sender() == @0x0, ENotSystemAddress);

    let inner = TransactionDenyRulesInnerV2 {
        denied_addresses: linked_table::new(ctx),
        denied_objects: linked_table::new(ctx),
        denied_packages: linked_table::new(ctx),
        switches: vec_set::empty(),
    };

    let self = TransactionDenyRules {
        id: object::transaction_deny_rules(),
        inner: versioned::create(VERSION_V2, inner, ctx),
    };
    transfer::share_object(self);
}

#[allow(unused_function)]
/// Apply an add/remove delta to the deny lists and set the switch states.
/// Called when executing a `TransactionDenyRulesUpdate` system transaction;
/// a large delta arrives split across several such transactions. An object
/// still at the first inner version moves to the current one first.
///
/// The six switches are set by name and any other switch is left as it is.
fun update(
    self: &mut TransactionDenyRules,
    added_addresses: vector<address>,
    removed_addresses: vector<address>,
    added_objects: vector<ID>,
    removed_objects: vector<ID>,
    added_packages: vector<ID>,
    removed_packages: vector<ID>,
    package_publish_disabled: bool,
    package_upgrade_disabled: bool,
    shared_object_disabled: bool,
    user_transaction_disabled: bool,
    receiving_objects_disabled: bool,
    move_authenticator_disabled: bool,
    ctx: &TxContext,
) {
    // Validator will make a special system call with sender set as 0x0.
    assert!(ctx.sender() == @0x0, ENotSystemAddress);

    let inner = self.load_inner_mut();
    apply_delta(&mut inner.denied_addresses, &added_addresses, &removed_addresses);
    apply_delta(&mut inner.denied_objects, &added_objects, &removed_objects);
    apply_delta(&mut inner.denied_packages, &added_packages, &removed_packages);
    set_v1_switches(
        &mut inner.switches,
        package_publish_disabled,
        package_upgrade_disabled,
        shared_object_disabled,
        user_transaction_disabled,
        receiving_objects_disabled,
        move_authenticator_disabled,
    );
    let denied_addresses_len = inner.denied_addresses.length();
    let denied_objects_len = inner.denied_objects.length();
    let denied_packages_len = inner.denied_packages.length();

    event::emit(TransactionDenyRulesUpdated {
        epoch: ctx.epoch(),
        added_addresses,
        removed_addresses,
        added_objects,
        removed_objects,
        added_packages,
        removed_packages,
        package_publish_disabled,
        package_upgrade_disabled,
        shared_object_disabled,
        user_transaction_disabled,
        receiving_objects_disabled,
        move_authenticator_disabled,
        denied_addresses_len,
        denied_objects_len,
        denied_packages_len,
    });
}

#[allow(unused_function)]
/// Apply an add/remove delta to the deny lists and set which switches are
/// on: exactly those `switches` names. Called when executing a
/// `TransactionDenyRulesUpdateV2` system transaction. An object still at the
/// first inner version moves to the current one first.
///
/// A name repeated in `switches` counts once, so a system transaction can
/// never abort here.
fun update_v2(
    self: &mut TransactionDenyRules,
    added_addresses: vector<address>,
    removed_addresses: vector<address>,
    added_objects: vector<ID>,
    removed_objects: vector<ID>,
    added_packages: vector<ID>,
    removed_packages: vector<ID>,
    switches: vector<String>,
    ctx: &TxContext,
) {
    // Validator will make a special system call with sender set as 0x0.
    assert!(ctx.sender() == @0x0, ENotSystemAddress);

    let inner = self.load_inner_mut();
    apply_delta(&mut inner.denied_addresses, &added_addresses, &removed_addresses);
    apply_delta(&mut inner.denied_objects, &added_objects, &removed_objects);
    apply_delta(&mut inner.denied_packages, &added_packages, &removed_packages);
    let mut new_switches = vec_set::empty();
    switches.do!(|name| set_switch(&mut new_switches, name, true));
    inner.switches = new_switches;

    event::emit(TransactionDenyRulesUpdatedV2 {
        epoch: ctx.epoch(),
        added_addresses,
        removed_addresses,
        added_objects,
        removed_objects,
        added_packages,
        removed_packages,
        switches: *inner.switches.keys(),
        denied_addresses_len: inner.denied_addresses.length(),
        denied_objects_len: inner.denied_objects.length(),
        denied_packages_len: inner.denied_packages.length(),
    });
}

/// The current inner value. An object still at the first inner version is
/// moved to the current one first: the deny lists move over as they are, and
/// each switch that was on is named.
fun load_inner_mut(self: &mut TransactionDenyRules): &mut TransactionDenyRulesInnerV2 {
    if (self.inner.version() == VERSION_V1) {
        let (old, cap) = self.inner.remove_value_for_upgrade<TransactionDenyRulesInnerV1>();
        let TransactionDenyRulesInnerV1 {
            version: _,
            denied_addresses,
            denied_objects,
            denied_packages,
            package_publish_disabled,
            package_upgrade_disabled,
            shared_object_disabled,
            user_transaction_disabled,
            receiving_objects_disabled,
            move_authenticator_disabled,
        } = old;
        let mut switches = vec_set::empty();
        set_v1_switches(
            &mut switches,
            package_publish_disabled,
            package_upgrade_disabled,
            shared_object_disabled,
            user_transaction_disabled,
            receiving_objects_disabled,
            move_authenticator_disabled,
        );
        let inner = TransactionDenyRulesInnerV2 {
            denied_addresses,
            denied_objects,
            denied_packages,
            switches,
        };
        self.inner.upgrade(VERSION_V2, inner, cap);
    };
    assert!(self.inner.version() == VERSION_V2, EWrongInnerVersion);
    self.inner.load_value_mut()
}

/// Sets the six switches a `TransactionDenyRulesInnerV1` has fields for, and
/// leaves every other name as it is.
fun set_v1_switches(
    switches: &mut VecSet<String>,
    package_publish_disabled: bool,
    package_upgrade_disabled: bool,
    shared_object_disabled: bool,
    user_transaction_disabled: bool,
    receiving_objects_disabled: bool,
    move_authenticator_disabled: bool,
) {
    set_switch(switches, PACKAGE_PUBLISH_DISABLED.to_string(), package_publish_disabled);
    set_switch(switches, PACKAGE_UPGRADE_DISABLED.to_string(), package_upgrade_disabled);
    set_switch(switches, SHARED_OBJECT_DISABLED.to_string(), shared_object_disabled);
    set_switch(switches, USER_TRANSACTION_DISABLED.to_string(), user_transaction_disabled);
    set_switch(switches, RECEIVING_OBJECTS_DISABLED.to_string(), receiving_objects_disabled);
    set_switch(switches, MOVE_AUTHENTICATOR_DISABLED.to_string(), move_authenticator_disabled);
}

fun set_switch(switches: &mut VecSet<String>, name: String, on: bool) {
    if (on && !switches.contains(&name)) {
        switches.insert(name);
    } else if (!on && switches.contains(&name)) {
        switches.remove(&name);
    };
}

/// Remove `removed` from `list`, then add `added`. Both are tolerant — keys
/// already absent or already present are skipped — so a system transaction
/// can never abort here and re-applying a delta is a no-op.
fun apply_delta<Key: copy + drop + store>(
    list: &mut LinkedTable<Key, bool>,
    added: &vector<Key>,
    removed: &vector<Key>,
) {
    let mut i = 0;
    while (i < removed.length()) {
        let key = removed[i];
        if (list.contains(key)) {
            list.remove(key);
        };
        i = i + 1;
    };
    let mut i = 0;
    while (i < added.length()) {
        let key = added[i];
        if (!list.contains(key)) {
            list.push_back(key, true);
        };
        i = i + 1;
    };
}

#[test_only]
public fun create_for_testing(ctx: &mut TxContext) {
    create(ctx);
}

#[test_only]
/// Create and share a TransactionDenyRules object at the first inner
/// version, as an earlier framework did, holding the given deny lists and
/// switch values. Its id is a fresh one, not the reserved id `create` uses.
public fun create_v1_for_testing(
    denied_addresses: vector<address>,
    denied_objects: vector<ID>,
    denied_packages: vector<ID>,
    package_publish_disabled: bool,
    package_upgrade_disabled: bool,
    shared_object_disabled: bool,
    user_transaction_disabled: bool,
    receiving_objects_disabled: bool,
    move_authenticator_disabled: bool,
    ctx: &mut TxContext,
) {
    assert!(ctx.sender() == @0x0, ENotSystemAddress);
    let mut inner = TransactionDenyRulesInnerV1 {
        version: VERSION_V1,
        denied_addresses: linked_table::new(ctx),
        denied_objects: linked_table::new(ctx),
        denied_packages: linked_table::new(ctx),
        package_publish_disabled,
        package_upgrade_disabled,
        shared_object_disabled,
        user_transaction_disabled,
        receiving_objects_disabled,
        move_authenticator_disabled,
    };
    apply_delta(&mut inner.denied_addresses, &denied_addresses, &vector[]);
    apply_delta(&mut inner.denied_objects, &denied_objects, &vector[]);
    apply_delta(&mut inner.denied_packages, &denied_packages, &vector[]);
    transfer::share_object(TransactionDenyRules {
        id: object::new(ctx),
        inner: versioned::create(VERSION_V1, inner, ctx),
    });
}

#[test_only]
public fun update_for_testing(
    self: &mut TransactionDenyRules,
    added_addresses: vector<address>,
    removed_addresses: vector<address>,
    added_objects: vector<ID>,
    removed_objects: vector<ID>,
    added_packages: vector<ID>,
    removed_packages: vector<ID>,
    package_publish_disabled: bool,
    package_upgrade_disabled: bool,
    shared_object_disabled: bool,
    user_transaction_disabled: bool,
    receiving_objects_disabled: bool,
    move_authenticator_disabled: bool,
    ctx: &TxContext,
) {
    self.update(
        added_addresses,
        removed_addresses,
        added_objects,
        removed_objects,
        added_packages,
        removed_packages,
        package_publish_disabled,
        package_upgrade_disabled,
        shared_object_disabled,
        user_transaction_disabled,
        receiving_objects_disabled,
        move_authenticator_disabled,
        ctx,
    );
}

#[test_only]
public fun update_v2_for_testing(
    self: &mut TransactionDenyRules,
    added_addresses: vector<address>,
    removed_addresses: vector<address>,
    added_objects: vector<ID>,
    removed_objects: vector<ID>,
    added_packages: vector<ID>,
    removed_packages: vector<ID>,
    switches: vector<String>,
    ctx: &TxContext,
) {
    self.update_v2(
        added_addresses,
        removed_addresses,
        added_objects,
        removed_objects,
        added_packages,
        removed_packages,
        switches,
        ctx,
    );
}

#[test_only]
public fun inner_version_for_testing(self: &TransactionDenyRules): u64 {
    self.inner.version()
}

#[test_only]
/// Assert that the stored state equals the expected full state: exact deny
/// list membership (the expected vectors must be duplicate-free) and every
/// switch value. The six switches must be the only names in the set.
public fun assert_state_for_testing(
    self: &TransactionDenyRules,
    denied_addresses: vector<address>,
    denied_objects: vector<ID>,
    denied_packages: vector<ID>,
    package_publish_disabled: bool,
    package_upgrade_disabled: bool,
    shared_object_disabled: bool,
    user_transaction_disabled: bool,
    receiving_objects_disabled: bool,
    move_authenticator_disabled: bool,
) {
    let mut expected = vec_set::empty();
    set_v1_switches(
        &mut expected,
        package_publish_disabled,
        package_upgrade_disabled,
        shared_object_disabled,
        user_transaction_disabled,
        receiving_objects_disabled,
        move_authenticator_disabled,
    );
    self.assert_state_v2_for_testing(
        denied_addresses,
        denied_objects,
        denied_packages,
        expected.into_keys(),
    );
}

#[test_only]
/// Assert that the object is at the current inner version and holds exactly
/// the given deny lists and switches (all duplicate-free).
public fun assert_state_v2_for_testing(
    self: &TransactionDenyRules,
    denied_addresses: vector<address>,
    denied_objects: vector<ID>,
    denied_packages: vector<ID>,
    switches: vector<String>,
) {
    assert!(self.inner.version() == VERSION_V2, EWrongInnerVersion);
    let inner: &TransactionDenyRulesInnerV2 = self.inner.load_value();
    assert_members(&inner.denied_addresses, &denied_addresses);
    assert_members(&inner.denied_objects, &denied_objects);
    assert_members(&inner.denied_packages, &denied_packages);
    assert!(inner.switches.size() == switches.length());
    switches.do_ref!(|name| assert!(inner.switches.contains(name)));
}

#[test_only]
/// Returns (switches, denied_addresses_len) of a `TransactionDenyRulesUpdatedV2`
/// event.
public fun event_v2_switches_for_testing(
    event: &TransactionDenyRulesUpdatedV2,
): (vector<String>, u64) {
    (event.switches, event.denied_addresses_len)
}

#[test_only]
/// Returns (added_addresses, removed_addresses, denied_addresses_len) of an
/// update event.
public fun event_addresses_for_testing(
    event: &TransactionDenyRulesUpdated,
): (vector<address>, vector<address>, u64) {
    (event.added_addresses, event.removed_addresses, event.denied_addresses_len)
}

#[test_only]
fun assert_members<Key: copy + drop + store>(
    list: &LinkedTable<Key, bool>,
    expected: &vector<Key>,
) {
    assert!(list.length() == expected.length());
    let mut i = 0;
    while (i < expected.length()) {
        assert!(list.contains(expected[i]));
        i = i + 1;
    };
}
