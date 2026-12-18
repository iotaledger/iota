// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Failure-mode coverage for the public `iota-vm-sdk` API: signature-status
//! reporting for standard signature schemes, missing input objects, store
//! lookups that fail during a run, and unsupported protocol versions.

use iota_sdk_types::{
    MoveStruct, ObjectId, Owner, Transaction, TransactionDigest, TypeTag, Version,
};
use iota_types::{
    crypto::{AccountPrivateKey, get_key_pair},
    object::{MoveStructExt, Object},
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE, TransactionAPI},
    utils::to_sender_signed_transaction,
};
#[cfg(feature = "tracing")]
use iota_vm_sdk::DebugConfig;
use iota_vm_sdk::{
    Address, Chain, ChainContext, ExecuteOptions, InMemoryStore, LocalVm, ProtocolVersion,
    SignatureStatus, Store, StoreError, VmSdkError,
};

const GAS_PRICE: u64 = 1000;
const GAS_COIN_VALUE: u64 = 1_000_000_000_000;
const TRANSFER_AMOUNT: u64 = 1000;

fn chain_context() -> ChainContext {
    ChainContext::new(ProtocolVersion::MAX, Chain::Unknown).with_reference_gas_price(GAS_PRICE)
}

fn gas_coin(owner: Address) -> Object {
    Object::new_move(
        MoveStruct::new_gas_coin(Version::from(1), ObjectId::random(), GAS_COIN_VALUE),
        Owner::Address(owner),
        TransactionDigest::ZERO,
    )
}

/// `transfer_iota(recipient, Some(amount))`: splits a fresh coin off gas and
/// transfers it.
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

#[test]
fn standard_signature_is_verified_on_success() {
    let (sender, key): (Address, AccountPrivateKey) = get_key_pair();
    let gas = gas_coin(sender);
    let recipient = Address::from(ObjectId::random());

    let tx = transfer_tx(sender, &gas, recipient, TRANSFER_AMOUNT);
    let signed = to_sender_signed_transaction(tx, &key).into_data();

    let mut store = InMemoryStore::with_framework();
    store.insert(gas);
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let result = vm
        .execute_signed(signed, ExecuteOptions::dry_run())
        .expect("signed dry-run must succeed");
    assert!(result.status.is_success(), "transfer must succeed");
    assert!(
        matches!(result.signature_status, SignatureStatus::Verified),
        "valid ed25519 signature must report Verified, got {:?}",
        result.signature_status
    );
}

/// A transaction signed with a standard scheme is traced like an unsigned one.
#[cfg(feature = "tracing")]
#[test]
fn standard_signature_run_is_traced() {
    use iota_sdk_types::Identifier;
    use iota_types::IOTA_FRAMEWORK_PACKAGE_ID;
    use iota_vm_sdk::TraceEvent;

    let (sender, key): (Address, AccountPrivateKey) = get_key_pair();
    let gas = gas_coin(sender);
    let recipient = Address::from(ObjectId::random());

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
    let signed = to_sender_signed_transaction(tx, &key).into_data();

    let mut store = InMemoryStore::with_framework();
    store.insert(gas);
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let result = vm
        .execute_signed(
            signed,
            ExecuteOptions::dry_run().with_debug(DebugConfig::default().with_tracing()),
        )
        .expect("signed dry-run must succeed");
    assert!(result.status.is_success(), "transfer must succeed");

    let trace = result
        .debug
        .expect("debug artifacts present when capture was requested")
        .trace
        .expect("a standard-signature run must capture a trace");
    assert!(
        trace
            .events()
            .expect("trace events should be readable")
            .any(|event| matches!(event, Ok(TraceEvent::Instruction { .. }))),
        "the trace must carry the Move call's instructions"
    );
}

/// A standard-scheme signature authored by the wrong key must be rejected up
/// front with [`VmSdkError::SignatureVerification`], never run as if valid.
#[test]
fn invalid_standard_signature_is_rejected() {
    let sender = Address::random();
    let wrong_key = AccountPrivateKey::random();
    let gas = gas_coin(sender);
    let recipient = Address::from(ObjectId::random());

    let tx = transfer_tx(sender, &gas, recipient, TRANSFER_AMOUNT);
    // Sign with a key that does not own `sender`: the signature is well-formed
    // but authored by the wrong address.
    let signed = to_sender_signed_transaction(tx, &wrong_key).into_data();

    let mut store = InMemoryStore::with_framework();
    store.insert(gas);
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let err = vm
        .execute_signed(signed, ExecuteOptions::dry_run())
        .expect_err("a signature from the wrong key must be rejected");
    assert!(
        matches!(err, VmSdkError::SignatureVerification(_)),
        "expected SignatureVerification, got {err:?}"
    );
}

/// A failure in the transaction body must not be misreported as a signature
/// failure: the ed25519 signature verified fine.
#[test]
fn standard_signature_stays_verified_when_body_aborts() {
    let (sender, key): (Address, AccountPrivateKey) = get_key_pair();
    let gas = gas_coin(sender);
    let recipient = Address::from(ObjectId::random());

    // Try to split off more than the gas coin holds: the body aborts.
    let tx = transfer_tx(sender, &gas, recipient, GAS_COIN_VALUE * 2);
    let signed = to_sender_signed_transaction(tx, &key).into_data();

    let mut store = InMemoryStore::with_framework();
    store.insert(gas);
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let result = vm
        .execute_signed(signed, ExecuteOptions::dry_run())
        .expect("the run itself returns Ok; the abort is carried in the status");
    assert!(
        !result.status.is_success(),
        "overspending transfer must abort"
    );
    assert!(
        matches!(result.signature_status, SignatureStatus::Verified),
        "a body abort must not be reported as a signature failure, got {:?}",
        result.signature_status
    );
}

#[test]
fn missing_input_object_is_reported_with_its_id() {
    let gas = gas_coin(Address::ZERO);
    let phantom_id = gas.id();
    let recipient = Address::from(ObjectId::random());
    let tx = transfer_tx(Address::ZERO, &gas, recipient, TRANSFER_AMOUNT);

    // The store never saw the gas coin.
    let store = InMemoryStore::with_framework();
    let mut vm = LocalVm::new(chain_context(), store).expect("build LocalVm");

    let Err(err) = vm.execute(tx, ExecuteOptions::dry_run()) else {
        panic!("a missing gas object must fail preparation");
    };
    match err {
        VmSdkError::MissingObject { id, .. } => assert_eq!(id, phantom_id),
        other => panic!("expected MissingObject, got {other:?}"),
    }
}

/// The message of every lookup that fails in an [`UnreachableNodeStore`].
const NODE_UNREACHABLE: &str = "node unreachable";

/// An [`InMemoryStore`] that fails the lookup of every object it does not
/// hold, as a networked store does when its node cannot be reached.
struct UnreachableNodeStore(InMemoryStore);

impl Store for UnreachableNodeStore {
    fn get_object(
        &self,
        id: &ObjectId,
        version: Option<Version>,
    ) -> Result<Option<Object>, StoreError> {
        self.0
            .get_object(id, version)?
            .ok_or_else(|| StoreError::new(format!("fetch object {id}"), NODE_UNREACHABLE))
            .map(Some)
    }

    fn get_child_object(
        &self,
        parent: &ObjectId,
        child: &ObjectId,
        version_upper_bound: Version,
    ) -> Result<Option<Object>, StoreError> {
        self.0
            .get_child_object(parent, child, version_upper_bound)?
            .ok_or_else(|| StoreError::new(format!("fetch object {child}"), NODE_UNREACHABLE))
            .map(Some)
    }

    fn insert(&mut self, object: Object) {
        self.0.insert(object);
    }

    fn remove(&mut self, id: &ObjectId) {
        self.0.remove(id);
    }
}

/// A `Coin<u64>` owned by `owner`. It needs no package besides the framework,
/// and it is not a gas coin, so the coin deny list check at execution looks up
/// the deny list entry of `u64` when the coin is transferred.
fn u64_coin(owner: Address) -> Object {
    Object::new_move(
        MoveStruct::new_coin(
            TypeTag::U64,
            Version::from(1),
            ObjectId::random(),
            TRANSFER_AMOUNT,
        ),
        Owner::Address(owner),
        TransactionDigest::ZERO,
    )
}

/// `transfer_object(recipient, coin)`: transfers the whole `coin`.
fn coin_transfer_tx(
    sender: Address,
    gas: &Object,
    coin: &Object,
    recipient: Address,
) -> Transaction {
    let mut b = ProgrammableTransactionBuilder::new();
    b.transfer_object(recipient, coin.object_ref())
        .expect("add the transfer");
    Transaction::new_programmable(
        sender,
        vec![gas.object_ref()],
        b.finish(),
        TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * GAS_PRICE,
        GAS_PRICE,
    )
}

/// The deny list entry of `u64` is the only object the run looks up that the
/// store does not hold, so the failed lookup is the one the coin deny list
/// check makes at execution. On a node, that check panics on such a failure.
#[test]
fn failed_deny_list_lookup_in_dry_run_returns_store_error() {
    let sender = Address::random();
    let gas = gas_coin(sender);
    let coin = u64_coin(sender);
    let tx = coin_transfer_tx(sender, &gas, &coin, Address::random());

    let mut store = InMemoryStore::with_framework();
    store.insert(gas);
    store.insert(coin);
    let mut vm = LocalVm::new(chain_context(), UnreachableNodeStore(store)).expect("build LocalVm");

    let err = vm
        .execute(tx, ExecuteOptions::dry_run())
        .expect_err("a failed lookup must fail the call");
    assert!(
        matches!(&err, VmSdkError::Store(error) if error.message == NODE_UNREACHABLE),
        "expected the store's error, got {err:?}"
    );
}

/// The call returns the store's error, as a dry run does, before it commits
/// anything: the store keeps the coin and the gas coin as they were.
#[test]
fn failed_deny_list_lookup_in_execute_commits_nothing() {
    let sender = Address::random();
    let gas = gas_coin(sender);
    let coin = u64_coin(sender);
    let tx = coin_transfer_tx(sender, &gas, &coin, Address::random());

    let mut store = InMemoryStore::with_framework();
    store.insert(gas.clone());
    store.insert(coin.clone());
    let mut vm = LocalVm::new(chain_context(), UnreachableNodeStore(store)).expect("build LocalVm");

    let err = vm
        .execute(tx, ExecuteOptions::execute())
        .expect_err("a failed lookup must fail the call");
    assert!(
        matches!(&err, VmSdkError::Store(error) if error.message == NODE_UNREACHABLE),
        "expected the store's error, got {err:?}"
    );
    for object in [gas, coin] {
        assert_eq!(
            vm.store()
                .get_object(&object.id(), None)
                .expect("the store holds the object"),
            Some(object),
            "the failed call must leave the object unchanged"
        );
    }
}

#[test]
fn unsupported_protocol_version_is_an_error_not_a_panic() {
    let ctx = ChainContext::new(ProtocolVersion::new(u64::MAX), Chain::Unknown)
        .with_reference_gas_price(GAS_PRICE);
    let err = LocalVm::new(ctx, InMemoryStore::new())
        .map(|_| ())
        .expect_err("a future protocol version must be rejected");
    assert!(
        matches!(
            err,
            VmSdkError::UnsupportedProtocolVersion { version, feature: None }
                if version.as_u64() == u64::MAX
        ),
        "expected UnsupportedProtocolVersion, got {err:?}"
    );
}
