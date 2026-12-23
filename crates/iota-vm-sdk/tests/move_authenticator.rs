// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! End-to-end `MoveAuthenticator` flow against the public `iota-vm-sdk` API.
//!
//! Replays the committed `tests/fixtures/*.json` captures — each one a full
//! `MoveAuthenticator`-signed transaction plus every object the authenticator
//! and the PTB body touch — through [`LocalVm::execute_signed`]. No network, no
//! cluster, no live keys: the same in-process VM that runs the PTB body also
//! resolves the account's `AuthenticatorFunctionRefV1` dynamic field from the
//! store and runs the authenticator function.
//!
//! The fixtures stand in for the publish / create / switch-auth setup steps an
//! author would otherwise run via `ExecuteOptions::execute()`, leaving the
//! authenticator verification itself as the part under test.

use std::{fs, path::PathBuf};

use iota_sdk_types::{
    Input, ObjectDigest, ObjectId, ObjectReference, SenderSignedTransaction, Transaction,
    TransactionKind, UserSignature, Version,
};
use iota_types::{
    move_authenticator::MoveAuthenticatorExt,
    object::{Object, ObjectInner},
    transaction::TransactionAPI,
};
use iota_vm_sdk::{
    Chain, ChainContext, ExecuteOptions, ExecutionResult, InMemoryStore, LocalVm, ProtocolVersion,
    SignatureStatus, Store, VmSdkError,
};
#[cfg(feature = "tracing")]
use iota_vm_sdk::{DebugConfig, ProfileOutput, ProfileSink};
use serde::Deserialize;

#[derive(Deserialize)]
struct Fixture {
    protocol_version: u64,
    reference_gas_price: u64,
    epoch_id: u64,
    epoch_timestamp_ms: u64,
    tx_b64: String,
    signatures: Vec<String>,
    objects: Vec<FixtureObject>,
}

#[derive(Deserialize)]
struct FixtureObject {
    bcs_b64: String,
}

impl Fixture {
    fn transaction(&self) -> Transaction {
        Transaction::from_base64(&self.tx_b64).expect("decode tx")
    }

    fn decoded_signatures(&self) -> Vec<UserSignature> {
        self.signatures
            .iter()
            .map(|s| UserSignature::from_base64(s).expect("decode signature"))
            .collect()
    }

    fn signed(&self) -> SenderSignedTransaction {
        SenderSignedTransaction::new(self.transaction(), self.decoded_signatures())
    }

    fn objects(&self) -> Vec<Object> {
        self.objects
            .iter()
            .map(|obj| Object::from(ObjectInner::from_base64(&obj.bcs_b64).expect("decode object")))
            .collect()
    }

    fn store(&self) -> InMemoryStore {
        let mut store = InMemoryStore::with_framework();
        for obj in self.objects() {
            store.insert(obj);
        }
        store
    }

    fn vm(&self) -> LocalVm {
        LocalVm::new(chain_context(self), self.store()).expect("build LocalVm")
    }
}

/// The [`ChainContext`] described by a fixture.
fn chain_context(f: &Fixture) -> ChainContext {
    ChainContext::new(ProtocolVersion::new(f.protocol_version), Chain::Unknown)
        .with_reference_gas_price(f.reference_gas_price)
        .with_epoch_id(f.epoch_id)
        .with_epoch_timestamp_ms(f.epoch_timestamp_ms)
}

/// The fixture's `MoveAuthenticator` signature.
fn move_authenticator_sig(f: &Fixture) -> UserSignature {
    f.decoded_signatures()
        .into_iter()
        .find(|s| matches!(s, UserSignature::MoveAuthenticator(_)))
        .expect("fixture carries a MoveAuthenticator signature")
}

fn load(name: &str) -> Fixture {
    let path: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "fixtures", name]
        .iter()
        .collect();
    let raw = fs::read_to_string(&path).expect("read fixture");
    serde_json::from_str(&raw).expect("parse fixture")
}

/// Run a fixture's signed transaction in the given mode and return the full
/// result. The fixtures carry a real gas coin among their objects; the
/// `MoveAuthenticator` is verified inside the VM in every mode.
fn try_run(name: &str, opts: ExecuteOptions) -> Result<ExecutionResult, VmSdkError> {
    let f = load(name);
    let mut vm = f.vm();

    vm.execute_signed(f.signed(), opts)
}

fn run(name: &str, opts: ExecuteOptions) -> ExecutionResult {
    try_run(name, opts).expect("execute_signed returns Ok (auth outcome is carried in the result)")
}

/// Run a fixture in dev-inspect mode and return the status / signature-status
/// pair.
fn replay(name: &str) -> (iota_sdk_types::ExecutionStatus, SignatureStatus) {
    let result = run(name, ExecuteOptions::dev_inspect());
    (result.status, result.signature_status)
}

/// Run a fixture's signed transaction through the pre-consensus signing check
/// and return the reported signature status.
fn signing_check(name: &str) -> SignatureStatus {
    let f = load(name);
    let vm = f.vm();

    vm.check_signing_authentication(f.signed())
        .expect("check_signing_authentication returns Ok (outcome carried in status)")
}

/// `authenticate_free_access`: the authenticator function unconditionally
/// accepts, so the run succeeds and the signature is reported `Verified`.
#[test]
fn move_authenticator_accepts() {
    let (status, signature_status) = replay("move_auth_free_access_valid.json");
    assert!(
        status.is_success(),
        "free-access authenticator must succeed, got {status:?}"
    );
    assert!(
        matches!(signature_status, SignatureStatus::Verified),
        "expected SignatureStatus::Verified, got {signature_status:?}"
    );
}

/// An accepting `MoveAuthenticator` paired with a transaction body that aborts
/// must still report `SignatureStatus::Verified` — a body failure is not an
/// authentication failure. Run the free-access fixture once (the
/// `add_field` body succeeds), seed the created dynamic field back into the
/// store, then replay the identical transaction so `add_field` aborts on the
/// now-existing field while the free-access authenticator still accepts.
#[test]
fn move_authenticator_accepts_but_aborting_body_stays_verified() {
    let f = load("move_auth_free_access_valid.json");
    let mut vm = f.vm();

    // First run: the free-access authenticator accepts and `add_field` succeeds.
    let first = vm
        .execute_signed(f.signed(), ExecuteOptions::dev_inspect())
        .expect("first run returns Ok");
    assert!(
        first.status.is_success(),
        "the first add_field must succeed, got {:?}",
        first.status
    );

    // Seed the objects the run produced (the new dynamic field) so the same
    // `add_field` aborts the second time around.
    for obj in first.output_objects {
        vm.store_mut().insert(obj);
    }

    // Second run: the body aborts (field already exists) but the free-access
    // authenticator still accepts.
    let second = vm
        .execute_signed(f.signed(), ExecuteOptions::dev_inspect())
        .expect("second run returns Ok (the abort is carried in the status)");
    assert!(
        !second.status.is_success(),
        "re-adding the field must abort the transaction body"
    );
    assert!(
        matches!(second.signature_status, SignatureStatus::Verified),
        "an accepting authenticator with an aborting body must stay Verified, got {:?}",
        second.signature_status
    );
}

/// A sponsored transaction whose **sponsor** authorizes via a
/// `MoveAuthenticator` must have that authenticator executed too — not just the
/// sender's. Here the sender uses the accepting free-access authenticator while
/// the sponsor uses the rejecting bogus-ed25519 one (both fixtures are reused
/// as the two signers of one sponsored transaction). The sponsor's rejection
/// must surface as `SignatureStatus::Failed`.
#[test]
fn sponsor_move_authenticator_is_executed_and_can_reject() {
    let sender_fx = load("move_auth_free_access_valid.json"); // sender: accepts
    let sponsor_fx = load("move_auth_ed25519_invalid.json"); // sponsor: rejects

    let sender_auth = move_authenticator_sig(&sender_fx);
    let sponsor_auth = move_authenticator_sig(&sponsor_fx);
    let sponsor = match &sponsor_auth {
        UserSignature::MoveAuthenticator(a) => a.address(),
        _ => unreachable!("move_authenticator_sig returns a MoveAuthenticator"),
    };

    // Take the sender fixture's transaction and re-point its gas to the sponsor:
    // dropping the gas payment mints a mock gas coin for the sponsor, and
    // sender != gas owner makes it a sponsored transaction. The free-access
    // authenticator ignores the message, so the mutated tx still authenticates.
    let mut tx = sender_fx.transaction();
    {
        let gas = tx.gas_data_mut();
        gas.objects = vec![];
        gas.owner = sponsor;
    }
    assert!(
        tx.is_sponsored_tx(),
        "tx must be sponsored (sender != sponsor)"
    );

    let signed = SenderSignedTransaction::new(tx, vec![sender_auth, sponsor_auth]);

    // The store needs both accounts' objects (each authenticator resolves its
    // own `AuthenticatorFunctionRefV1` dynamic field).
    let mut store = sender_fx.store();
    for obj in sponsor_fx.objects() {
        store.insert(obj);
    }

    let mut vm = LocalVm::new(chain_context(&sender_fx), store).expect("build LocalVm");

    let result = vm
        .execute_signed(signed, ExecuteOptions::dev_inspect())
        .expect("execute_signed returns Ok (the rejection is carried in the status)");
    assert!(
        matches!(result.signature_status, SignatureStatus::Failed(_)),
        "the sponsor's rejecting authenticator must surface as Failed, got {:?}",
        result.signature_status
    );
}

/// `authenticate_ed25519` with a bogus signature: the authenticator function
/// aborts inside the VM. `execute_signed` still returns `Ok` — the rejection is
/// surfaced as a failed status and `SignatureStatus::Failed`, not as a
/// top-level error.
#[test]
fn move_authenticator_rejects() {
    let (status, signature_status) = replay("move_auth_ed25519_invalid.json");
    assert!(
        !status.is_success(),
        "authenticator must reject the bogus signature, got success: {status:?}"
    );
    assert!(
        matches!(signature_status, SignatureStatus::Failed(_)),
        "expected SignatureStatus::Failed, got {signature_status:?}"
    );
}

/// In `DryRun`/`Execute`, the body of a `MoveAuthenticator`-signed transaction
/// must be metered at the full transaction gas budget, not the much smaller
/// authenticator budget (`max_auth_gas`). The free-access authenticator accepts
/// and the `add_field` body costs more than `max_auth_gas`, so the run succeeds
/// only when the body is given the full budget.
#[test]
fn move_authenticator_dry_run_meters_body_at_full_budget() {
    let result = run(
        "move_auth_free_access_valid.json",
        ExecuteOptions::dry_run(),
    );
    assert!(
        result.status.is_success(),
        "the body must be metered at the full budget in dry-run, got {:?}",
        result.status
    );
    assert!(
        matches!(result.signature_status, SignatureStatus::Verified),
        "free-access authenticator must report Verified, got {:?}",
        result.signature_status
    );
}

/// The authenticator path threads a trace builder and a gas profiler through
/// the engine, so a run with both enabled returns the captured artifacts.
#[cfg(feature = "tracing")]
#[test]
fn move_authenticator_run_captures_trace_and_profile() {
    let opts = ExecuteOptions::dev_inspect().with_debug(
        DebugConfig::default()
            .with_tracing()
            .with_profiling(ProfileSink::Capture),
    );
    let result = run("move_auth_free_access_valid.json", opts);
    let debug = result
        .debug
        .expect("debug artifacts present when capture was requested");
    let trace = debug.trace.expect("authenticator run must capture a trace");
    assert!(
        trace.event_count() > 0,
        "a captured trace must hold the events the VM emitted"
    );
    assert!(
        !trace.bytes().is_empty(),
        "a captured trace must also carry the encoded trace"
    );
    let decoded: Vec<_> = trace
        .events()
        .expect("encoded trace must be readable back")
        .collect::<Result<_, _>>()
        .expect("every encoded event must decode");
    assert_eq!(
        decoded.len(),
        trace.event_count(),
        "the decoded events must match the count taken during the run"
    );
    assert!(
        matches!(debug.profile, Some(ProfileOutput::Json(ref bytes)) if !bytes.is_empty()),
        "capture sink must yield non-empty profile JSON, got {:?}",
        debug.profile
    );
}

/// A `MoveAuthenticator`-signed transaction against a store missing the objects
/// it references must surface a clean [`VmSdkError::MissingObject`], not a
/// panic.
#[test]
fn move_authenticator_missing_object_is_reported() {
    let f = load("move_auth_free_access_valid.json");

    // Only the framework is present — none of the fixture's objects.
    let store = InMemoryStore::with_framework();
    let mut vm = LocalVm::new(chain_context(&f), store).expect("build LocalVm");

    let err = vm
        .execute_signed(f.signed(), ExecuteOptions::dev_inspect())
        .expect_err("a missing referenced object must fail");
    assert!(
        matches!(err, VmSdkError::MissingObject { .. }),
        "expected MissingObject, got {err:?}"
    );
}

/// The deny checks see the transaction's signatures: with
/// `move_authenticator_disabled`, a `MoveAuthenticator`-signed transaction is
/// rejected during preparation, as on a node with that configuration.
#[test]
fn deny_config_disabled_move_authenticator_is_rejected() {
    let deny_config = iota_vm_sdk::TransactionDenyConfigBuilder::new()
        .disable_move_authenticator()
        .build();
    let err = try_run(
        "move_auth_free_access_valid.json",
        ExecuteOptions::dev_inspect().with_deny_config(deny_config),
    )
    .expect_err("a denied MoveAuthenticator signature must be rejected");
    assert!(matches!(err, VmSdkError::Validation(_)), "got {err:?}");
}

/// The pre-consensus signing check admits the free-access authenticator: it
/// does trivial work, so it accepts within the signing gas cap
/// (`max_auth_gas`).
#[test]
fn check_signing_authentication_admits_free_access() {
    let status = signing_check("move_auth_free_access_valid.json");
    assert!(
        matches!(status, SignatureStatus::Verified),
        "free-access authenticator must be admitted at signing, got {status:?}"
    );
}

/// The pre-consensus signing check rejects the bogus-ed25519 authenticator: it
/// aborts inside the VM, so the transaction would not be admitted for signing.
#[test]
fn check_signing_authentication_rejects_bogus_ed25519() {
    let status = signing_check("move_auth_ed25519_invalid.json");
    assert!(
        matches!(status, SignatureStatus::Failed(_)),
        "a rejecting authenticator must fail the signing check, got {status:?}"
    );
}

/// The fixture's signed transaction with `receiving` added as an unused
/// receiving input. The free-access authenticator accepts any transaction, so
/// its signature still holds.
fn signed_with_receiving_input(f: &Fixture, receiving: ObjectReference) -> SenderSignedTransaction {
    let Transaction::V1(mut transaction) = f.transaction() else {
        panic!("the fixture transaction is a V1 transaction");
    };
    let TransactionKind::Programmable(ptb) = &mut transaction.kind else {
        panic!("the fixture transaction is programmable");
    };
    ptb.inputs.push(Input::Receiving(receiving));
    SenderSignedTransaction::new(Transaction::V1(transaction), f.decoded_signatures())
}

/// The signing check runs the authenticators without the transaction body,
/// which alone reads the receiving references, so one at a version no object
/// can have does not stop it. A validator refuses such a reference with its
/// input checks, which the signing check does not model.
#[test]
fn check_signing_authentication_does_not_read_a_receiving_reference_at_an_invalid_version() {
    let f = load("move_auth_free_access_valid.json");
    let receiving = ObjectReference::new(
        ObjectId::random(),
        Version::from(u64::MAX),
        ObjectDigest::ZERO,
    );

    let status = f
        .vm()
        .check_signing_authentication(signed_with_receiving_input(&f, receiving))
        .expect("the signing check must run the authenticators");

    assert!(
        matches!(status, SignatureStatus::Verified),
        "the free-access authenticator must pass, got {status:?}"
    );
}

/// Nor does a receiving reference to the account the authenticator checks
/// stop the signing check.
#[test]
fn check_signing_authentication_does_not_read_a_receiving_reference_to_an_authenticator_input() {
    let f = load("move_auth_free_access_valid.json");
    let UserSignature::MoveAuthenticator(authenticator) = move_authenticator_sig(&f) else {
        unreachable!("move_authenticator_sig returns a MoveAuthenticator signature");
    };
    let (account_id, _, _) = authenticator
        .object_to_authenticate_components()
        .expect("the authenticator names its account");
    let account = f
        .objects()
        .into_iter()
        .find(|object| object.id() == account_id)
        .expect("the fixture holds the account object");

    let status = f
        .vm()
        .check_signing_authentication(signed_with_receiving_input(&f, account.object_ref()))
        .expect("the signing check must run the authenticators");

    assert!(
        matches!(status, SignatureStatus::Verified),
        "the free-access authenticator must pass, got {status:?}"
    );
}

/// `sender_fx`'s transaction, sponsored by the account of `sponsor_fx`, signed
/// by both accounts' `MoveAuthenticator`s, the sender's first.
fn sponsored_by(sender_fx: &Fixture, sponsor_fx: &Fixture) -> SenderSignedTransaction {
    let sponsor_auth = move_authenticator_sig(sponsor_fx);
    let UserSignature::MoveAuthenticator(sponsor) = &sponsor_auth else {
        unreachable!("move_authenticator_sig returns a MoveAuthenticator signature");
    };
    let mut tx = sender_fx.transaction();
    let gas = tx.gas_data_mut();
    gas.objects = vec![];
    gas.owner = sponsor.address();
    SenderSignedTransaction::new(tx, vec![move_authenticator_sig(sender_fx), sponsor_auth])
}

/// Runs the signing check on `signed` at the latest protocol version, with the
/// P-COOL flow and validator attestation on or off as given and, when given,
/// `max_auth_gas`. The store holds the objects of `fixtures`. Returns the error
/// the check failed with.
fn latest_signing_failure(
    signed: SenderSignedTransaction,
    fixtures: &[&Fixture],
    pcool_flow: bool,
    validator_attestation: bool,
    max_auth_gas: Option<u64>,
) -> iota_types::error::ExecutionError {
    use iota_vm_sdk::ProtocolConfig;

    let mut store = InMemoryStore::with_framework();
    for fixture in fixtures {
        for obj in fixture.objects() {
            store.insert(obj);
        }
    }
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
        config.set_enable_pcool_flow_for_testing(pcool_flow);
        config.set_enable_validator_attestation_for_testing(validator_attestation);
        if let Some(max_auth_gas) = max_auth_gas {
            config.set_max_auth_gas_for_testing(max_auth_gas);
        }
        config
    });
    let ctx = ChainContext::new(ProtocolVersion::MAX, Chain::Unknown)
        .with_reference_gas_price(fixtures[0].reference_gas_price)
        .with_epoch_id(fixtures[0].epoch_id)
        .with_epoch_timestamp_ms(fixtures[0].epoch_timestamp_ms);
    let vm = LocalVm::new(ctx, store).expect("build LocalVm");

    match vm
        .check_signing_authentication(signed)
        .expect("the signing check must run the authenticators")
    {
        SignatureStatus::Failed(error) => error.source,
        status => panic!("the signing check must fail, got {status:?}"),
    }
}

/// The package of the Move function that aborted with `error`.
fn aborting_package(error: &iota_types::error::ExecutionError) -> ObjectId {
    use iota_types::{error::ExecutionErrorKind, execution::unwrap_move_authentication_error};

    match unwrap_move_authentication_error(error.kind()) {
        ExecutionErrorKind::MoveAbort { location, .. } => location.package,
        kind => panic!("expected a Move abort, got {kind:?}"),
    }
}

/// At the latest protocol version, the signing check runs the
/// `MoveAuthenticator`s as execution does: with the P-COOL flow, the gas
/// owner's first, with or without validator attestation, and within
/// `max_auth_gas`, which the error names when attestation is on.
#[test]
fn check_signing_authentication_runs_the_authenticators_as_execution_does() {
    use iota_types::{error::ExecutionErrorKind, execution::unwrap_move_authentication_error};

    // Both accounts' `authenticate_ed25519` abort on a transaction they did not
    // sign, each from its own package.
    let first = load("move_auth_ed25519_invalid.json");
    let second = load("move_auth_ed25519_valid.json");
    let fixtures = [&first, &second];

    // Without the P-COOL flow the authenticators run in the order of the
    // signatures, so the sender's failure is reported.
    let first_package = aborting_package(&latest_signing_failure(
        sponsored_by(&first, &second),
        &fixtures,
        false,
        false,
        None,
    ));
    let second_package = aborting_package(&latest_signing_failure(
        sponsored_by(&second, &first),
        &fixtures,
        false,
        false,
        None,
    ));
    assert_ne!(first_package, second_package);

    for validator_attestation in [false, true] {
        let failure = latest_signing_failure(
            sponsored_by(&first, &second),
            &fixtures,
            true,
            validator_attestation,
            None,
        );
        assert_eq!(
            aborting_package(&failure),
            second_package,
            "with attestation {validator_attestation}, the gas owner's failure must be reported"
        );

        let free_access = load("move_auth_free_access_valid.json");
        let out_of_gas = latest_signing_failure(
            free_access.signed(),
            &[&free_access],
            true,
            validator_attestation,
            Some(1),
        );
        assert_eq!(
            unwrap_move_authentication_error(out_of_gas.kind()),
            &ExecutionErrorKind::InsufficientGas
        );
        let source = out_of_gas
            .source()
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        assert_eq!(
            source.contains("max_auth_gas (1)"),
            validator_attestation,
            "{source}"
        );
    }
}

/// With the coin deny-list check enabled but no on-chain `DenyList` in the
/// store, an ordinary `MoveAuthenticator` transaction (no regulated coins) is
/// unaffected — the check is a no-op over both the transaction and the
/// authenticator inputs.
#[test]
fn coin_deny_list_check_is_a_noop_without_a_deny_list() {
    let result = run(
        "move_auth_free_access_valid.json",
        ExecuteOptions::dry_run().with_coin_deny_list_check(),
    );
    assert!(
        result.status.is_success(),
        "no regulated coins, so the deny-list check must not block the run, got {:?}",
        result.status
    );
    assert!(
        matches!(result.signature_status, SignatureStatus::Verified),
        "expected Verified, got {:?}",
        result.signature_status
    );
}
