// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Store-commit semantics of the three `ExecutionMode`s against the public
//! `iota-vm-sdk` API: `Execute` commits writes and deletions on success;
//! `DevInspect` / `DryRun` leave the store untouched. Self-contained — uses
//! only the built-in framework, no Move compiler.

use iota_sdk_types::{
    GenesisTransaction, Identifier, MoveStruct, ObjectId, Owner, StructTag, Transaction,
    TransactionDigest, TransactionKind,
};
use iota_types::{
    effects::TransactionEffectsAPI,
    error::{IotaError, UserInputError},
    object::{MoveStructExt, OBJECT_START_VERSION, Object},
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{CallArg, TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE, TransactionAPI},
};
use iota_vm_sdk::{
    Address, Chain, ChainContext, ChainIdentifier, ExecuteOptions, InMemoryStore, LocalVm,
    ProtocolVersion, Store, TransactionDenyConfigBuilder, VmSdkError,
};
#[cfg(feature = "tracing")]
use iota_vm_sdk::{DebugConfig, ExecutionMode, TraceEvent};

const GAS_PRICE: u64 = 1000;
/// Mirrors `ProtocolConfig::base_tx_cost_fixed`, the floor an unset budget is
/// raised to when the gas coins hold less.
const BASE_TX_COST_FIXED: u64 = 1000;
const GAS_COIN_VALUE: u64 = 1_000_000_000_000;
const TRANSFER_AMOUNT: u64 = 1000;

fn chain_context() -> ChainContext {
    ChainContext::new(ProtocolVersion::MAX, ChainIdentifier::default())
        .with_reference_gas_price(GAS_PRICE)
}

/// A fresh, well-funded gas coin owned by `owner`.
fn gas_coin(owner: Address) -> Object {
    Object::new_move(
        MoveStruct::new_gas_coin(OBJECT_START_VERSION, ObjectId::random(), GAS_COIN_VALUE),
        Owner::Address(owner),
        TransactionDigest::ZERO,
    )
}

/// `transfer_iota(recipient, Some(amount))`: splits a fresh coin off gas and
/// transfers it. Mutates the gas coin and creates one new coin.
fn transfer_tx(sender: Address, gas: &Object, recipient: Address, amount: u64) -> Transaction {
    let mut b = ProgrammableTransactionBuilder::new();
    b.transfer_iota(recipient, Some(amount));
    Transaction::new_programmable(
        sender,
        vec![gas.object_ref()],
        b.finish(),
        TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * GAS_PRICE,
        GAS_PRICE,
    )
}

/// The same transfer PTB without any gas payment.
fn gasless_transfer_tx(sender: Address, recipient: Address, amount: u64) -> Transaction {
    let mut b = ProgrammableTransactionBuilder::new();
    b.transfer_iota(recipient, Some(amount));
    Transaction::new_programmable(
        sender,
        vec![],
        b.finish(),
        TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * GAS_PRICE,
        GAS_PRICE,
    )
}

#[test]
fn execute_commits_writes_to_store() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    let gas = gas_coin(sender);
    let gas_id = gas.id();
    let gas_version_before = gas.version();

    let mut store = InMemoryStore::with_framework();
    store.insert(gas.clone());

    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let result = vm
        .execute(
            transfer_tx(sender, &gas, recipient, TRANSFER_AMOUNT),
            ExecuteOptions::execute(),
        )
        .expect("execute must succeed");

    assert!(
        result.status.is_success(),
        "transfer must succeed, got {:?}",
        result.status
    );
    assert!(
        result.committed,
        "successful Execute must set committed = true"
    );

    // A new coin was created and is now committed to the store.
    let created = result.effects.created();
    assert_eq!(created.len(), 1, "transfer_iota creates exactly one coin");
    let new_coin_id = created[0].reference().object_id;
    assert!(
        vm.store()
            .get_object(&new_coin_id, None)
            .expect("store lookup")
            .is_some(),
        "created coin must be committed to the store"
    );

    // The gas coin was mutated: it is still present, at a higher version.
    let gas_after = vm
        .store()
        .get_object(&gas_id, None)
        .expect("store lookup")
        .expect("gas coin must remain in the store");
    assert!(
        gas_after.version() > gas_version_before,
        "gas coin version must advance after a committed mutation"
    );
}

/// `Execute` mode must also commit deletions: `pay` merges the second input
/// coin into the first, consuming (deleting) it — it must be removed from the
/// store.
#[test]
fn execute_commits_deletions_to_store() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    let gas = gas_coin(sender);
    // Two owned coins; `pay` merges the second into the first, deleting it.
    let primary = gas_coin(sender);
    let merged = gas_coin(sender);
    let merged_id = merged.id();

    let mut store = InMemoryStore::with_framework();
    store.insert(gas.clone());
    store.insert(primary.clone());
    store.insert(merged.clone());

    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let mut b = ProgrammableTransactionBuilder::new();
    b.pay(
        vec![primary.object_ref(), merged.object_ref()],
        vec![recipient],
        vec![TRANSFER_AMOUNT],
    )
    .expect("build pay PTB");
    let tx = Transaction::new_programmable(
        sender,
        vec![gas.object_ref()],
        b.finish(),
        TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * GAS_PRICE,
        GAS_PRICE,
    );

    let result = vm
        .execute(tx, ExecuteOptions::execute())
        .expect("execute must succeed");
    assert!(
        result.status.is_success(),
        "pay must succeed, got {:?}",
        result.status
    );
    assert!(
        result.committed,
        "successful Execute must set committed = true"
    );

    // The merged-in coin is reported deleted and is gone from the store.
    assert!(
        result
            .effects
            .deleted()
            .iter()
            .any(|o| o.object_id == merged_id),
        "merged coin must appear in effects.deleted()"
    );
    assert!(
        vm.store()
            .get_object(&merged_id, None)
            .expect("store lookup")
            .is_none(),
        "deleted coin must be removed from the store"
    );
}

/// A plain PTB — no `MoveAuthenticator` — is traced in every mode, and tracing
/// changes neither the commit behaviour nor the per-command results. The same
/// transaction yields the same trace in every mode.
#[cfg(feature = "tracing")]
#[test]
fn plain_ptb_is_traced_in_every_mode() {
    use iota_types::IOTA_FRAMEWORK_PACKAGE_ID;

    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());
    let gas = gas_coin(sender);

    // A Move call for frame and instruction events, then a split and a
    // transfer for PTB-level events.
    let mut b = ProgrammableTransactionBuilder::new();
    b.programmable_move_call(
        IOTA_FRAMEWORK_PACKAGE_ID,
        Identifier::from_static("address"),
        Identifier::from_static("length"),
        vec![],
        vec![],
    );
    b.transfer_iota(recipient, Some(TRANSFER_AMOUNT));
    let tx = Transaction::new_programmable(
        sender,
        vec![gas.object_ref()],
        b.finish(),
        TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * GAS_PRICE,
        GAS_PRICE,
    );

    let mut traces = Vec::new();
    for opts in [
        ExecuteOptions::dev_inspect(),
        ExecuteOptions::dry_run(),
        ExecuteOptions::execute(),
    ] {
        let mode = opts.mode;
        let run = |opts: ExecuteOptions| {
            let mut store = InMemoryStore::with_framework();
            store.insert(gas.clone());
            let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");
            let result = vm
                .execute(tx.clone(), opts)
                .unwrap_or_else(|e| panic!("{mode:?} must succeed: {e}"));
            let mut ids: Vec<_> = result.output_objects.iter().map(|o| o.id()).collect();
            ids.push(gas.id());
            let stored: Vec<_> = ids
                .iter()
                .map(|id| vm.store().get_object(id, None).expect("store lookup"))
                .collect();
            (result, stored)
        };

        let (untraced, untraced_store) = run(opts.clone());
        let (result, traced_store) = run(opts.with_debug(DebugConfig::default().with_tracing()));

        assert_eq!(result.status, untraced.status, "{mode:?}: status");
        assert_eq!(result.effects, untraced.effects, "{mode:?}: effects");
        assert_eq!(result.events, untraced.events, "{mode:?}: events");
        assert_eq!(
            result.command_results, untraced.command_results,
            "{mode:?}: per-command results"
        );
        assert_eq!(
            result.output_objects, untraced.output_objects,
            "{mode:?}: output objects"
        );
        assert_eq!(
            result.committed, untraced.committed,
            "{mode:?}: commit behaviour"
        );
        assert_eq!(
            traced_store, untraced_store,
            "{mode:?}: store after the run"
        );
        assert!(result.status.is_success(), "{mode:?} run must succeed");
        assert_eq!(
            result.committed,
            mode == ExecutionMode::Execute,
            "{mode:?}: commit behaviour must not depend on tracing"
        );
        assert!(
            !result.command_results.is_empty(),
            "{mode:?}: a traced run must still report per-command results"
        );

        let trace = result
            .debug
            .expect("debug artifacts present when capture was requested")
            .trace
            .unwrap_or_else(|| panic!("{mode:?} must capture a trace"));
        let events: Vec<TraceEvent> = trace
            .events()
            .expect("trace events should be readable")
            .collect::<Result<_, _>>()
            .expect("trace events should decode");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, TraceEvent::Instruction { .. })),
            "{mode:?}: the trace must carry the Move call's instructions"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, TraceEvent::External(_))),
            "{mode:?}: the trace must carry the PTB-level events"
        );
        traces.push((mode, events));
    }

    let (_, dev_inspect_events) = &traces[0];
    for (mode, events) in &traces[1..] {
        assert_eq!(
            events, dev_inspect_events,
            "{mode:?}: the trace must match the DevInspect trace"
        );
    }
}

#[test]
fn dev_inspect_and_dry_run_leave_store_unchanged() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    for opts in [ExecuteOptions::dev_inspect(), ExecuteOptions::dry_run()] {
        let mode = opts.mode;

        let gas = gas_coin(sender);
        let gas_id = gas.id();
        let gas_version_before = gas.version();

        let mut store = InMemoryStore::with_framework();
        store.insert(gas.clone());

        let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

        let result = vm
            .execute(transfer_tx(sender, &gas, recipient, TRANSFER_AMOUNT), opts)
            .unwrap_or_else(|e| panic!("{mode:?} must succeed: {e}"));

        assert!(result.status.is_success(), "{mode:?} run must succeed");
        assert!(!result.committed, "{mode:?} must not commit");

        // The effects still report the created coin; it must not leak into the
        // store, and the gas coin is unchanged.
        let created = result.effects.created();
        assert_eq!(
            created.len(),
            1,
            "{mode:?}: effects must report the created coin"
        );
        assert!(
            vm.store()
                .get_object(&created[0].reference().object_id, None)
                .expect("store lookup")
                .is_none(),
            "{mode:?}: created object must NOT be committed"
        );
        let gas_after = vm
            .store()
            .get_object(&gas_id, None)
            .expect("store lookup")
            .expect("gas coin still present");
        assert_eq!(
            gas_after.version(),
            gas_version_before,
            "{mode:?}: gas coin version must be unchanged"
        );
    }
}

/// `Execute` requires a real gas payment: a gasless transaction is rejected
/// instead of being funded with the mock simulation coin and committed.
#[test]
fn execute_rejects_gasless_transaction() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    let mut vm =
        LocalVm::new(chain_context(), InMemoryStore::with_framework()).expect("build LocalVm");

    let err = vm
        .execute(
            gasless_transfer_tx(sender, recipient, TRANSFER_AMOUNT),
            ExecuteOptions::execute(),
        )
        .expect_err("gasless Execute must be rejected");
    assert!(matches!(err, VmSdkError::Validation(_)), "got {err:?}");
}

/// Gasless dev-inspect and dry-run runs are funded with the one-shot mock
/// coin, which is never persisted.
#[test]
fn dev_inspect_and_dry_run_fund_gasless_transactions_with_mock_coin() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    for opts in [ExecuteOptions::dev_inspect(), ExecuteOptions::dry_run()] {
        let mode = opts.mode;
        let mut vm =
            LocalVm::new(chain_context(), InMemoryStore::with_framework()).expect("build LocalVm");

        let result = vm
            .execute(
                gasless_transfer_tx(sender, recipient, TRANSFER_AMOUNT),
                opts,
            )
            .unwrap_or_else(|e| panic!("{mode:?} gasless run must succeed: {e}"));

        assert!(
            result.status.is_success(),
            "{mode:?} gasless run must succeed, got {:?}",
            result.status
        );
        assert!(!result.committed, "{mode:?} must not commit");
        let mock_gas_id = result.mock_gas_id.expect("mock gas coin must be minted");
        assert!(
            vm.store()
                .get_object(&mock_gas_id, None)
                .expect("store lookup")
                .is_none(),
            "{mode:?}: mock gas coin must not be persisted"
        );
    }
}

/// A zero budget is filled in from the epoch even when a real gas coin is
/// supplied, so a dev inspect whose gas is not yet settled still runs. The coin
/// is used as-is rather than being replaced by a mock one.
#[test]
fn dev_inspect_with_real_gas_coin_fills_in_a_zero_budget() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    let gas = gas_coin(sender);
    let mut store = InMemoryStore::with_framework();
    store.insert(gas.clone());
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let mut tx = transfer_tx(sender, &gas, recipient, TRANSFER_AMOUNT);
    tx.gas_data_mut().budget = 0;

    let result = vm
        .execute(tx, ExecuteOptions::dev_inspect())
        .expect("dev-inspect must not error");
    assert!(
        result.status.is_success(),
        "zero-budget dev-inspect with a real gas coin must succeed, got {:?}",
        result.status
    );
    assert!(
        result.mock_gas_id.is_none(),
        "a supplied gas coin must be used as-is"
    );
}

/// A budget the caller does declare is metered against, rather than being
/// replaced by `max_tx_gas`: a budget too small for the transfer runs out of
/// gas.
#[test]
fn dev_inspect_meters_against_a_declared_budget() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    let gas = gas_coin(sender);
    let mut store = InMemoryStore::with_framework();
    store.insert(gas.clone());
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let mut tx = transfer_tx(sender, &gas, recipient, TRANSFER_AMOUNT);
    tx.gas_data_mut().budget = GAS_PRICE;

    let result = vm
        .execute(tx, ExecuteOptions::dev_inspect())
        .expect("dev-inspect must not error");
    assert!(
        !result.status.is_success(),
        "a budget too small for the transfer should not succeed, got {:?}",
        result.status
    );
}

/// A gas coin that cannot back the budget is rejected up front, the same way
/// the node rejects it.
///
/// An unset budget is capped at what the coins hold, so it takes a coin holding
/// less than the smallest budget a transaction may declare to get here: the cap
/// is raised back to that minimum, and the coin cannot cover even that.
#[test]
fn dev_inspect_rejects_a_gas_coin_that_cannot_back_the_budget() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    let underfunded_balance = GAS_PRICE;
    let gas = Object::new_move(
        MoveStruct::new_gas_coin(
            OBJECT_START_VERSION,
            ObjectId::random(),
            underfunded_balance,
        ),
        Owner::Address(sender),
        TransactionDigest::ZERO,
    );
    let mut store = InMemoryStore::with_framework();
    store.insert(gas.clone());
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    // Left at zero, so the budget is filled in: capped at the coin's balance,
    // then raised to `base_tx_cost_fixed * gas_price`, which the coin above still
    // cannot cover.
    let mut tx = transfer_tx(sender, &gas, recipient, TRANSFER_AMOUNT);
    tx.gas_data_mut().budget = 0;
    let min_gas_budget = u128::from(BASE_TX_COST_FIXED) * u128::from(GAS_PRICE);
    assert!(u128::from(underfunded_balance) < min_gas_budget);

    let err = vm
        .execute(tx, ExecuteOptions::dev_inspect())
        .expect_err("a gas coin that cannot back the budget must be rejected");
    assert!(
        matches!(
            &err,
            VmSdkError::Validation(e)
                if matches!(
                    &e.source,
                    IotaError::UserInput {
                        error: UserInputError::GasBalanceTooLow { gas_balance, needed_gas_amount },
                    } if *gas_balance == u128::from(underfunded_balance)
                        && *needed_gas_amount == min_gas_budget
                )
        ),
        "got {err:?}"
    );
}

/// A gas payment naming an object that is not a gas coin is rejected, even when
/// another coin in the payment covers the budget on its own.
#[test]
fn dev_inspect_rejects_a_gas_payment_that_is_not_a_gas_coin() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    let funded_coin = gas_coin(sender);
    let not_a_coin = Object::new_move(
        MoveStruct::new(
            StructTag::new(
                Address::FRAMEWORK,
                Identifier::from_static("object_basics"),
                Identifier::from_static("Object"),
                vec![],
            )
            .into(),
            OBJECT_START_VERSION,
            // A Move object's contents lead with its own id.
            bcs::to_bytes(&(ObjectId::random(), 7u64)).unwrap(),
        )
        .unwrap(),
        Owner::Address(sender),
        TransactionDigest::ZERO,
    );

    let mut store = InMemoryStore::with_framework();
    store.insert(funded_coin.clone());
    store.insert(not_a_coin.clone());
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let mut tx = transfer_tx(sender, &funded_coin, recipient, TRANSFER_AMOUNT);
    tx.gas_data_mut().objects = vec![funded_coin.object_ref(), not_a_coin.object_ref()];

    let err = vm
        .execute(tx, ExecuteOptions::dev_inspect())
        .expect_err("a gas payment that is not a gas coin must be rejected");
    assert!(matches!(err, VmSdkError::Validation(_)), "got {err:?}");
}

#[test]
fn dev_inspect_rejects_more_gas_coins_than_the_protocol_allows() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    let funded_coin = gas_coin(sender);
    let mut store = InMemoryStore::with_framework();
    store.insert(funded_coin.clone());

    let max_gas_payment_objects =
        iota_protocol_config::ProtocolConfig::get_for_version(ProtocolVersion::MAX, Chain::Unknown)
            .max_gas_payment_objects() as usize;
    let extra_coins: Vec<Object> = (0..max_gas_payment_objects)
        .map(|_| gas_coin(sender))
        .collect();
    for coin in &extra_coins {
        store.insert(coin.clone());
    }
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let mut tx = transfer_tx(sender, &funded_coin, recipient, TRANSFER_AMOUNT);
    tx.gas_data_mut().objects = std::iter::once(funded_coin.object_ref())
        .chain(extra_coins.iter().map(|coin| coin.object_ref()))
        .collect();

    let err = vm
        .execute(tx, ExecuteOptions::dev_inspect())
        .expect_err("a gas payment over the protocol cap must be rejected");
    assert!(matches!(err, VmSdkError::Validation(_)), "got {err:?}");
}

/// System transactions are rejected in every mode.
#[test]
fn system_transactions_are_rejected() {
    let sender = Address::ZERO;

    for opts in [
        ExecuteOptions::dev_inspect(),
        ExecuteOptions::dry_run(),
        ExecuteOptions::execute(),
    ] {
        let mode = opts.mode;
        let mut vm =
            LocalVm::new(chain_context(), InMemoryStore::with_framework()).expect("build LocalVm");

        let tx = Transaction::new_with_gas_coins(
            TransactionKind::Genesis(GenesisTransaction {
                objects: vec![],
                events: vec![],
            }),
            sender,
            vec![],
            TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * GAS_PRICE,
            GAS_PRICE,
        );

        let err = vm
            .execute(tx, opts)
            .expect_err("system transaction must be rejected");
        assert!(
            matches!(err, VmSdkError::Validation(_)),
            "{mode:?}: got {err:?}"
        );
    }
}

/// The deny-list configuration on `ExecuteOptions` is enforced.
#[test]
fn deny_config_rejects_denied_sender() {
    let sender = Address::ZERO;
    let recipient = Address::from(ObjectId::random());

    let gas = gas_coin(sender);
    let mut store = InMemoryStore::with_framework();
    store.insert(gas.clone());
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let deny_config = TransactionDenyConfigBuilder::new()
        .add_denied_address(sender)
        .build();
    let err = vm
        .execute(
            transfer_tx(sender, &gas, recipient, TRANSFER_AMOUNT),
            ExecuteOptions::dry_run().with_deny_config(deny_config),
        )
        .expect_err("a denied sender must be rejected");
    assert!(matches!(err, VmSdkError::Validation(_)), "got {err:?}");
}

/// A committed run must report the pre-transaction versions of the objects it
/// loaded at runtime, such as a dynamic-field child, even though committing
/// replaces those versions in the store.
#[test]
fn execute_reports_runtime_loaded_inputs_at_their_pre_transaction_versions() {
    use iota_sdk_types::{Argument, Command, ObjectChange, SplitCoins, TypeTag};
    use iota_types::IOTA_FRAMEWORK_PACKAGE_ID;

    let sender = Address::ZERO;
    let gas = gas_coin(sender);
    let coin_type =
        MoveStruct::new_gas_coin(OBJECT_START_VERSION, ObjectId::random(), 0).type_tag();
    let key_type = TypeTag::U64;
    let object_bag = Identifier::from_static("object_bag");

    let mut store = InMemoryStore::with_framework();
    store.insert(gas.clone());
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    // Store a coin in an object bag owned by the sender.
    let mut b = ProgrammableTransactionBuilder::new();
    let bag = b.programmable_move_call(
        IOTA_FRAMEWORK_PACKAGE_ID,
        object_bag.clone(),
        Identifier::from_static("new"),
        vec![],
        vec![],
    );
    let amount = b.pure(TRANSFER_AMOUNT).expect("pure amount");
    let coin = b.command(Command::SplitCoins(SplitCoins {
        coin: Argument::Gas,
        amounts: vec![amount],
    }));
    let key = b.pure(7u64).expect("pure key");
    b.programmable_move_call(
        IOTA_FRAMEWORK_PACKAGE_ID,
        object_bag.clone(),
        Identifier::from_static("add"),
        vec![key_type.clone(), coin_type.clone()],
        vec![bag, key, coin],
    );
    b.transfer_arg(sender, bag);
    let result = vm
        .execute(
            Transaction::new_programmable(
                sender,
                vec![gas.object_ref()],
                b.finish(),
                TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * GAS_PRICE,
                GAS_PRICE,
            ),
            ExecuteOptions::execute(),
        )
        .expect("execute must succeed");
    assert!(result.status.is_success(), "got {:?}", result.status);

    let created = result.effects.created();
    let bag_ref = created
        .iter()
        .find(|created| created.owner() == &Owner::Address(sender))
        .expect("the bag is created and owned by the sender");
    // A dynamic object field child is owned by its `Field` wrapper, which the
    // bag owns.
    let field = created
        .iter()
        .find(|created| created.owner() == &Owner::Object(bag_ref.reference().object_id))
        .expect("the field wrapper is created as a child of the bag");
    let stored_coin = created
        .iter()
        .find(|created| created.owner() == &Owner::Object(field.reference().object_id))
        .expect("the coin is created as a child of the field wrapper")
        .reference();

    // Take the coin back out: the bag is an input, the coin is loaded at
    // runtime.
    let gas = vm
        .store()
        .get_object(&gas.id(), None)
        .expect("store lookup")
        .expect("gas coin remains");
    let bag = vm
        .store()
        .get_object(&bag_ref.reference().object_id, None)
        .expect("store lookup")
        .expect("bag is committed");
    let mut b = ProgrammableTransactionBuilder::new();
    let bag = b
        .obj(CallArg::ImmutableOrOwned(bag.object_ref()))
        .expect("bag input");
    let key = b.pure(7u64).expect("pure key");
    let coin = b.programmable_move_call(
        IOTA_FRAMEWORK_PACKAGE_ID,
        object_bag,
        Identifier::from_static("remove"),
        vec![key_type, coin_type],
        vec![bag, key],
    );
    b.transfer_arg(sender, coin);
    let result = vm
        .execute(
            Transaction::new_programmable(
                sender,
                vec![gas.object_ref()],
                b.finish(),
                TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * GAS_PRICE,
                GAS_PRICE,
            ),
            ExecuteOptions::execute(),
        )
        .expect("execute must succeed");
    assert!(result.status.is_success(), "got {:?}", result.status);
    assert!(result.committed);

    assert!(
        result
            .input_objects
            .iter()
            .any(|object| object.object_ref() == *stored_coin),
        "the coin must be reported at the version it was loaded at, got {:?}",
        result
            .input_objects
            .iter()
            .map(|object| object.object_ref())
            .collect::<Vec<_>>()
    );
    let changes = result.object_changes().expect("derive object changes");
    assert!(
        changes.iter().any(|change| matches!(
            change,
            ObjectChange::Mutated { object_id, previous_version, .. }
                if *object_id == stored_coin.object_id && *previous_version == stored_coin.version
        )),
        "the coin must be reported as mutated from its stored version, got {changes:#?}"
    );
}

/// A dry run never commits, so a package it publishes is not in the store. The
/// run's module resolver still resolves its modules, and falls back to the
/// store for everything else.
#[test]
fn module_resolver_resolves_modules_a_dry_run_published() {
    use move_binary_format::file_format::empty_module;
    use move_bytecode_utils::module_cache::GetModule;
    use move_core_types::{
        account_address::AccountAddress, identifier::Identifier as MoveIdentifier,
        language_storage::ModuleId,
    };

    let sender = Address::ZERO;
    let gas = gas_coin(sender);
    let mut store = InMemoryStore::with_framework();
    store.insert(gas.clone());
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let mut module = empty_module();
    module.identifiers[0] = MoveIdentifier::new("published").unwrap();
    let mut bytes = Vec::new();
    module
        .serialize_with_version(module.version, &mut bytes)
        .expect("serialize module");

    let mut b = ProgrammableTransactionBuilder::new();
    b.publish_immutable(vec![bytes], vec![]);
    let result = vm
        .execute(
            Transaction::new_programmable(
                sender,
                vec![gas.object_ref()],
                b.finish(),
                TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * GAS_PRICE,
                GAS_PRICE,
            ),
            ExecuteOptions::dry_run(),
        )
        .expect("dry run must succeed");
    assert!(result.status.is_success(), "got {:?}", result.status);
    assert!(!result.committed);

    let package_id = result
        .effects
        .created()
        .iter()
        .find(|created| created.owner() == &Owner::Immutable)
        .expect("the package is created immutable")
        .reference()
        .object_id;
    let published = ModuleId::new(
        AccountAddress::new(package_id.into_bytes()),
        MoveIdentifier::new("published").unwrap(),
    );
    let framework = ModuleId::new(AccountAddress::TWO, MoveIdentifier::new("coin").unwrap());

    assert!(
        vm.get_module_by_id(&published)
            .expect("store lookup")
            .is_none(),
        "an uncommitted package must not be in the store"
    );

    let resolver = result.module_resolver(&vm);
    let module = resolver
        .get_module_by_id(&published)
        .expect("resolve")
        .expect("the published module must resolve through the run's resolver");
    assert_eq!(module.self_id(), published);
    assert!(
        resolver
            .get_module_by_id(&framework)
            .expect("resolve")
            .is_some(),
        "framework modules must still resolve from the store"
    );
}
