// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Tests for the verdict reached when an attested transaction's Move
//! authentication fails at execution, and for who pays for it.
//!
//! The effects carry the issuer's [`ExecutionError::MoveAuthentication`],
//! unless a check before the body replaces it, as for a deleted input; the
//! verdict is recorded separately as [`AttestationRecord::verdict`]. An
//! attestation is refuted when authentication failed at exactly the recorded
//! state, a recorded version is ahead of the executed one or was not superseded
//! this epoch, or the re-run rejects; a deleted authenticator input is judged
//! like a changed one. A refuted or undecided attestation charges nobody, and
//! the gas owner pays only when the account is at fault, because
//! authentication passes at the attested state; under
//! `charge_gas_owner_for_judge_rerun` it then pays for the judge's re-run too,
//! and the record is `ValidAfterRerun`. A gas owner that authorized the transaction
//! always pays without `refuted_attestation_charges_nobody`.
//! Most tests rotate the account after the transaction is built - its key or
//! its authenticator function - so the same transaction authenticates
//! differently at two versions of the same account. One test checks the
//! attestor's dry run instead: a transaction whose gas coin and authenticator
//! name one object at two versions is refused before any input is read.

use iota_protocol_config::{PerObjectCongestionControlMode, ProtocolConfig};
use iota_sdk_types::{ExecutionError, ExecutionStatus, GasCostSummary, Owner, TransactionEffects};
use iota_types::{
    account_abstraction::authenticator_function::derive_authenticator_function_ref_v1_dynamic_field_id,
    attestation::{Attestation, AttestationRecord, AttestationVerdict},
    crypto::{AccountPrivateKey, get_key_pair},
    effects::TransactionEffectsAPI,
    error::{ExecutionError as IotaExecutionError, IotaError, UserInputError},
    execution::is_cancellation,
    iota_system_state::epoch_start_iota_system_state::EpochStartSystemStateTrait,
    object::Object,
    transaction::{TransactionAPI, TransactionEnvelope},
};

use crate::{
    authority::{
        abstract_account_test_utils::{
            AA_AUTHENTICATE_ED25519_READING_TX_NONCE, AA_AUTHENTICATE_ED25519_THEN_LOOP,
            AA_AUTHENTICATE_ED25519_VIA_SIGNING_DIGEST, AA_LOOP_MODULE, AA_TX_NONCE_MODULE,
            AbstractAccountTestEnv,
        },
        pre_execution_failure_tests::{
            assert_moved_unchanged, assert_no_object_created_deleted_or_wrapped,
        },
    },
    execution_scheduler::transaction_manager::AttestationSource,
};

fn attestation_config(tolerance_percentage: Option<u64>) -> impl Drop {
    attestation_config_with(tolerance_percentage, |_| {})
}

/// Like [`attestation_config()`], with `adjust` applied on top.
fn attestation_config_with(
    tolerance_percentage: Option<u64>,
    adjust: impl Fn(&mut ProtocolConfig) + Send + Sync + 'static,
) -> impl Drop {
    ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
        config.set_enable_pcool_flow_for_testing(true);
        config.set_enable_validator_attestation_for_testing(true);
        config.set_checkpoint_summary_version_specific_data_for_testing(2);
        config.set_refuted_attestation_charges_nobody_for_testing(true);
        config.set_charge_gas_owner_for_judge_rerun_for_testing(true);
        // Every submission is a commit of its own, so the previous commit's
        // writes must already be visible to the next one.
        config.set_pcool_deterministic_validation_horizon_distance_for_testing(1);
        if let Some(tolerance) = tolerance_percentage {
            config.set_attestor_accuracy_tolerance_percentage_for_testing(tolerance);
        }
        adjust(&mut config);

        config
    })
}

/// [`attestation_config()`] with validator attestation off: the reachable
/// state for an unattested user transaction, since consensus requires an
/// attestation on every one while the flag is on.
fn unattested_config() -> impl Drop {
    attestation_config_with(None, |config| {
        config.set_enable_validator_attestation_for_testing(false);
    })
}

/// [`attestation_config()`] with one transaction per shared object and commit
/// and no deferral, so a second transaction on the account in one commit is
/// cancelled rather than deferred.
fn cancelling_config() -> impl Drop {
    attestation_config_with(None, |config| {
        config.set_per_object_congestion_control_mode_for_testing(
            PerObjectCongestionControlMode::TotalTxCount,
        );
        config.set_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing(1);
        config.set_max_congestion_limit_overshoot_per_commit_for_testing(0);
        config.set_max_deferral_rounds_for_congestion_control_for_testing(0);
    })
}

/// [`attestation_config()`] with `random_beacon_dkg_timeout_round` at 0 and the
/// protocol feature flag `allow_dkg_completion_after_timeout` on. The test
/// authority's DKG does not complete, so every commit finds DKG timed out and
/// cancels a transaction that uses `Random` instead of deferring it until
/// randomness is available.
fn dkg_timed_out_config() -> impl Drop {
    attestation_config_with(None, |config| {
        config.set_random_beacon_dkg_timeout_round_for_testing(0);
        config.set_allow_dkg_completion_after_timeout_for_testing(true);
    })
}

fn assert_move_authentication_error(effects: &TransactionEffects) {
    let ExecutionStatus::Failure { error, .. } = effects.status() else {
        panic!("expected an execution failure, got {:?}", effects.status());
    };
    assert!(
        matches!(error, ExecutionError::MoveAuthentication { .. }),
        "the effects carry the issuer's error regardless of the verdict, got {error:?}"
    );
}

/// The record is keyed by the block author, which
/// `SequencedConsensusTransaction::new_test` fixes at index 0.
fn assert_record(
    env: &AbstractAccountTestEnv,
    effects: &TransactionEffects,
    verdict: AttestationVerdict,
) {
    assert_eq!(
        env.attestation_record(effects.transaction_digest()),
        Some(AttestationRecord {
            attestor: 0,
            verdict,
        })
    );
}

/// The gas rounding step: every bucketized run is a whole number of these
/// units.
fn gas_rounding_step(env: &AbstractAccountTestEnv) -> u64 {
    env.authority
        .epoch_store_for_testing()
        .protocol_config()
        .gas_rounding_step()
}

/// The gas coin the transaction pays with, as the authority holds it now.
fn gas_coin(env: &AbstractAccountTestEnv, tx: &TransactionEnvelope) -> Object {
    env.object(&tx.data().transaction().gas()[0].object_id)
}

/// Asserts that the transaction's record is refuted and returns its units:
/// execution's own authentication run, whether or not the effects charge it,
/// plus the judge's re-run, both a whole number of rounding steps.
fn assert_refuted(env: &AbstractAccountTestEnv, effects: &TransactionEffects) -> u64 {
    let record = env
        .attestation_record(effects.transaction_digest())
        .expect("an attested transaction has a record");
    assert_eq!(record.attestor, 0);
    let AttestationVerdict::Refuted { units } = record.verdict else {
        panic!("expected a refuted record, got {:?}", record.verdict);
    };
    let step = gas_rounding_step(env);
    assert!(
        units > 0 && units % step == 0,
        "expected whole steps of {step} units, got {units}"
    );

    units
}

/// Asserts that the transaction's record is `ValidAfterRerun` and returns its units:
/// the judge's re-run, not rounded to the rounding step and within
/// `max_auth_gas`.
fn assert_valid_after_rerun(env: &AbstractAccountTestEnv, effects: &TransactionEffects) -> u64 {
    let record = env
        .attestation_record(effects.transaction_digest())
        .expect("an attested transaction has a record");
    assert_eq!(record.attestor, 0);
    let AttestationVerdict::ValidAfterRerun { units } = record.verdict else {
        panic!(
            "expected a ValidAfterRerun record, got {:?}",
            record.verdict
        );
    };
    let max_auth_units = env
        .authority
        .epoch_store_for_testing()
        .protocol_config()
        .max_auth_gas()
        / env.rgp();
    assert!(
        units > 0 && units <= max_auth_units,
        "expected a re-run within max_auth_gas, {max_auth_units} units, got {units}"
    );

    units
}

/// Asserts that `effects` charge nobody: the gas coin moves to its next
/// version with its contents unchanged, and the effects carry no charge.
fn assert_not_charged(
    effects: &TransactionEffects,
    gas_coin_before: &Object,
    gas_coin_after: &Object,
) {
    assert_eq!(effects.gas_cost_summary(), &GasCostSummary::default());
    assert_moved_unchanged(gas_coin_before, gas_coin_after, effects.lamport_version());
    assert_no_object_created_deleted_or_wrapped(effects, &[]);
}

/// Asserts that `effects` charge the gas owner, as for a failed transaction it
/// authorized.
fn assert_charged(effects: &TransactionEffects) {
    assert!(
        effects.gas_cost_summary().gas_used() > 0,
        "the gas owner must be charged for the failed authentication, got {:?}",
        effects.gas_cost_summary()
    );
}

/// Attests `tx`, rotates the account's key, and then submits `tx`, so its
/// authentication fails at execution and passes at the recorded version.
/// Returns its effects.
async fn submit_attested_before_key_rotation(
    env: &mut AbstractAccountTestEnv,
    tx: TransactionEnvelope,
) -> TransactionEffects {
    submit_attested_before_key_rotation_with_execution_error(env, tx)
        .await
        .0
}

/// Like [`submit_attested_before_key_rotation()`], but also returns the
/// execution error, whose source the effects do not carry.
async fn submit_attested_before_key_rotation_with_execution_error(
    env: &mut AbstractAccountTestEnv,
    tx: TransactionEnvelope,
) -> (TransactionEffects, Option<IotaExecutionError>) {
    // Attest while authentication still passes, so the attestation is genuine
    // and records the account at the version it authenticated against.
    let attestation = env.attest(&tx);
    let attested_version = env.account_ref().version();

    env.rotate_owner_key().await;
    assert_ne!(
        env.account_ref().version(),
        attested_version,
        "the rotation must supersede the attested version"
    );

    env.submit_with_execution_error(tx, Some(attestation)).await
}

/// An attestor that vouched for a transaction which authenticated at the time
/// is not accountable for a later key rotation: re-running authentication at
/// the recorded versions confirms the attestation, and the account, which
/// authorized the transaction at that state, pays for the failure.
#[tokio::test]
async fn honest_attestation_of_a_rotated_account_is_recorded_valid_after_rerun_and_charged() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction();
    let effects = submit_attested_before_key_rotation(&mut env, tx).await;

    assert_move_authentication_error(&effects);
    assert_valid_after_rerun(&env, &effects);
    assert_charged(&effects);
    assert_eq!(counted_verdicts(&env, "valid_after_rerun"), 1);
}

/// Executes an account transaction attested before a key rotation on
/// `validator` and `node`, two environments with the same state: judged on the
/// first, and on the second as a node executing from a checkpoint without a
/// record. The rotation also sets the account's authenticator back to the
/// plain Ed25519 one. Returns the effects of the first and the second.
async fn judged_and_unrecorded_effects(
    validator: &mut AbstractAccountTestEnv,
    node: &AbstractAccountTestEnv,
) -> (TransactionEffects, TransactionEffects) {
    let tx = validator.account_transaction();
    let attestation = validator.attest(&tx);
    let (_, new_key): (_, AccountPrivateKey) = get_key_pair();
    let rotation = validator.rotate_owner_key_transaction(&new_key);
    for env in [&*validator, node] {
        let effects = env.submit(rotation.clone(), None).await;
        assert!(
            effects.status().is_success(),
            "rotating the owner key must succeed, got {:?}",
            effects.status()
        );
    }

    let judged = validator
        .submit(tx.clone(), Some(attestation.clone()))
        .await;
    assert_move_authentication_error(&judged);
    let unrecorded = node
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(None)),
        )
        .await;
    assert_move_authentication_error(&unrecorded);

    (judged, unrecorded)
}

/// Like [`judged_and_unrecorded_effects()`], and asserts that the record is
/// `ValidAfterRerun`. Returns the computation units the first and the second
/// charged, and the re-run's units the judge recorded.
async fn judged_and_unrecorded_computation_units(
    validator: &mut AbstractAccountTestEnv,
    node: &AbstractAccountTestEnv,
) -> (u64, u64, u64) {
    let (judged, unrecorded) = judged_and_unrecorded_effects(validator, node).await;
    let rerun_units = assert_valid_after_rerun(validator, &judged);

    let units = |effects: &TransactionEffects| {
        effects.gas_cost_summary().computation_cost / validator.rgp()
    };
    (units(&judged), units(&unrecorded), rerun_units)
}

/// The gas owner pays for the judge's re-run the units the record certifies,
/// added to execution's run before the computation is rounded, so the sum is
/// rounded once.
#[tokio::test]
async fn valid_after_rerun_record_charges_the_gas_owner_for_the_rerun() {
    // Without rounding, the judged transaction costs the re-run's units more
    // than the same transaction without a record.
    let both_runs = {
        let _guard = attestation_config_with(None, |config| {
            config.set_gas_rounding_step_for_testing(1);
        });
        let (mut validator, node) = AbstractAccountTestEnv::new_pair().await;
        let (judged, execution_run, rerun_units) =
            judged_and_unrecorded_computation_units(&mut validator, &node).await;
        assert_eq!(
            judged,
            execution_run + rerun_units,
            "the gas owner must pay the re-run's {rerun_units} units on top"
        );
        judged
    };

    // With the usual rounding, both runs fit in the one rounding step that
    // execution's run alone is rounded up to.
    let _guard = attestation_config(None);
    let step = ProtocolConfig::get_for_max_version_UNSAFE().gas_rounding_step();
    assert!(
        both_runs < step,
        "both runs, {both_runs} units, must fit in one rounding step of {step} units"
    );
    let (mut validator, node) = AbstractAccountTestEnv::new_pair().await;
    let (judged, execution_run, _) =
        judged_and_unrecorded_computation_units(&mut validator, &node).await;
    assert_eq!(execution_run, step);
    assert_eq!(
        judged, step,
        "both runs must be rounded up once, to one step"
    );
}

/// Without `charge_gas_owner_for_judge_rerun`, as on mainnet and before
/// protocol version 44, a re-run that passes is recorded `Valid`, and the gas
/// owner pays for execution's run alone. No checkpoint certifies a `Valid`
/// record, so the judged transaction writes the same effects as a node
/// executing it without a record.
#[tokio::test]
async fn passing_rerun_is_recorded_valid_and_charges_execution_run_alone_without_the_flag() {
    // Without rounding, so a charge for the re-run would show.
    let _guard = attestation_config_with(None, |config| {
        config.set_gas_rounding_step_for_testing(1);
        config.set_charge_gas_owner_for_judge_rerun_for_testing(false);
    });

    let (mut validator, node) = AbstractAccountTestEnv::new_pair().await;
    let (judged, unrecorded) = judged_and_unrecorded_effects(&mut validator, &node).await;

    assert_record(&validator, &judged, AttestationVerdict::Valid);
    assert_charged(&judged);
    assert_eq!(
        judged.digest(),
        unrecorded.digest(),
        "the gas owner must pay for execution's run alone, as without a record, got {:?} and {:?}",
        judged.gas_cost_summary(),
        unrecorded.gas_cost_summary()
    );
}

/// An authenticator that loops after a signature that checks costs the judge's
/// re-run at the recorded versions far more than execution's run, which fails
/// at once under the rotated key. The gas owner pays for the re-run all the
/// same, so the work every validator does for the transaction is paid.
#[tokio::test]
async fn costly_rerun_of_a_cheap_authentication_failure_is_charged_to_the_gas_owner() {
    // Without rounding, so the charge shows every unit.
    let _guard = attestation_config_with(None, |config| {
        config.set_gas_rounding_step_for_testing(1);
    });

    let (mut validator, node) = AbstractAccountTestEnv::new_pair_with_loop_authenticator().await;
    let rotation = validator.rotate_authenticator_function_transaction(
        AA_LOOP_MODULE,
        AA_AUTHENTICATE_ED25519_THEN_LOOP,
    );
    for env in [&validator, &node] {
        let effects = env.submit(rotation.clone(), None).await;
        assert!(
            effects.status().is_success(),
            "rotating the authenticator function must succeed, got {:?}",
            effects.status()
        );
    }
    let (judged, execution_run, rerun_units) =
        judged_and_unrecorded_computation_units(&mut validator, &node).await;

    assert!(
        rerun_units > execution_run,
        "the re-run, {rerun_units} units, must cost more than all of execution's run, \
         {execution_run} units"
    );
    assert_eq!(
        judged,
        execution_run + rerun_units,
        "the gas owner must pay the re-run's {rerun_units} units on top"
    );
}

/// A budget that covers execution's run but not the judge's re-run on top runs
/// out of gas and is charged in full. The record still certifies the re-run's
/// units, so a node executing from the checkpoint charges the same. The source
/// of the error names the failed authentication and the re-run's units.
#[tokio::test]
async fn budget_below_both_runs_runs_out_of_gas() {
    // Without rounding and without a minimum budget, a budget can lie between
    // execution's run and both runs.
    let _guard = attestation_config_with(None, |config| {
        config.set_gas_rounding_step_for_testing(1);
        config.set_base_tx_cost_fixed_for_testing(1);
    });

    let mut env = AbstractAccountTestEnv::new().await;

    // The same transaction with the usual budget first, to learn what
    // execution's run costs.
    let tx = env.account_transaction();
    let effects = submit_attested_before_key_rotation(&mut env, tx).await;
    let rerun_units = assert_valid_after_rerun(&env, &effects);
    let execution_run = effects.gas_cost_summary().computation_cost - rerun_units * env.rgp();

    // Half the re-run above execution's run.
    let budget = execution_run + rerun_units / 2 * env.rgp();
    let tx = env.account_transaction_with_budget(budget);
    let (effects, error) =
        submit_attested_before_key_rotation_with_execution_error(&mut env, tx).await;

    assert!(
        matches!(
            effects.status(),
            ExecutionStatus::Failure {
                error: ExecutionError::InsufficientGas,
                command: None,
            }
        ),
        "expected running out of gas, got {:?}",
        effects.status()
    );
    assert_eq!(effects.gas_cost_summary().computation_cost, budget);
    let rerun_units = assert_valid_after_rerun(&env, &effects);

    let source = error
        .expect("the transaction failed")
        .source()
        .as_ref()
        .expect("running out of gas for the re-run has a source")
        .to_string();
    assert!(
        source.contains(&format!(
            "pays {rerun_units} computation units for the judge's re-run"
        )) && source.contains("MoveAuthentication"),
        "the source must name the failed authentication and the re-run's units, got {source:?}"
    );
}

/// As above, with an authenticator that reads the transaction nonce: the
/// judge's re-run reads the nonce of the transaction's gas coin, as the
/// attestor's dry run did, so it passes at the recorded versions and the
/// account pays.
#[tokio::test]
async fn honest_attestation_of_a_rotated_account_whose_authenticator_reads_the_nonce_is_recorded_valid_after_rerun_and_charged()
 {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new_with_tx_nonce_authenticator().await;
    env.rotate_authenticator_function_in(
        AA_TX_NONCE_MODULE,
        AA_AUTHENTICATE_ED25519_READING_TX_NONCE,
    )
    .await;
    let tx = env.account_transaction();

    let attestation = env.attest(&tx);
    let attested_version = env.account_ref().version();

    env.rotate_owner_key().await;
    assert_ne!(
        env.account_ref().version(),
        attested_version,
        "the rotation must supersede the attested version"
    );

    let effects = env.submit(tx, Some(attestation)).await;

    assert_move_authentication_error(&effects);
    assert_valid_after_rerun(&env, &effects);
    assert_charged(&effects);
}

/// An attestation at the very versions execution ran against: the failure
/// reproduces at the recorded state, so nothing is re-run, nobody is charged,
/// and the record carries the units of execution's own authentication run,
/// which the effects do not charge.
#[tokio::test]
async fn attestation_that_fails_at_the_executed_versions_is_recorded_refuted_and_not_charged() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;

    // Signed with a key the account has never held, so authentication fails
    // at the one version the attestor recorded, the account's current one.
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let gas_coin_before = gas_coin(&env, &tx);
    let effects = env.submit(tx, Some(attestation)).await;

    assert_move_authentication_error(&effects);
    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
    let units = assert_refuted(&env, &effects);
    assert!(
        units <= env.budget() / env.rgp(),
        "the units of one failed run cannot exceed the budget, got {units}"
    );
}

/// An attestor that vouched for a transaction which fails authentication at the
/// very versions it recorded is accountable for it, even though the account
/// moved on in the meantime: the re-run at the recorded versions fails as the
/// execution run did, and the record carries the units of both.
#[tokio::test]
async fn attestation_that_fails_at_its_own_versions_is_recorded_refuted_and_not_charged() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();

    // The same failure at the executed versions first, to learn what one
    // failed authentication run costs.
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let effects = env.submit(tx, Some(attestation)).await;
    let one_run_units = assert_refuted(&env, &effects);

    // The version the attestor will claim, superseded by the rotation below so
    // the drift is real and the recorded version is still re-runnable.
    let claimed_version = env.account_ref().version();
    env.rotate_owner_key().await;

    // Signed with a key the account has never held, so authentication fails
    // both at the current version and at the claimed one.
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(claimed_version);
    let gas_coin_before = gas_coin(&env, &tx);
    let effects = env.submit(tx, Some(attestation)).await;

    assert_move_authentication_error(&effects);
    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
    assert_eq!(
        assert_refuted(&env, &effects),
        2 * one_run_units,
        "the record must count the execution run and the re-run, each the cost of one failed run"
    );
}

/// The account can rotate to a different authenticator, not just a new key. An
/// attestor that vouched for the transaction under the previous authenticator
/// is not accountable for the rotation: the re-run resolves the authenticator
/// at the account version recorded in the attestation rather than the one the
/// account switched to, so authentication still passes there, and the account
/// pays. The record needs no entry for the account's authenticator function
/// reference: rotating it gives the account a new version.
#[tokio::test]
async fn honest_attestation_of_a_rotated_authenticator_is_recorded_valid_after_rerun_and_charged() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction();

    let attestation = env.attest(&tx);

    // Rotate to an authenticator that rejects the signature the transaction
    // carries, so the live authentication run fails and triggers the re-run.
    env.rotate_authenticator_function(AA_AUTHENTICATE_ED25519_VIA_SIGNING_DIGEST)
        .await;

    let effects = env.submit(tx, Some(attestation)).await;

    assert_move_authentication_error(&effects);
    assert_valid_after_rerun(&env, &effects);
    assert_charged(&effects);
}

/// The account can be at a higher version than its authenticator function
/// reference when the attestor dry-runs, after a transaction that changed the
/// account and not the reference. A rotation after the dry run writes the
/// reference above the recorded account version, so the re-run, which reads
/// the reference at or below that version, still resolves the previous
/// authenticator: the attestation is honest, and the account pays.
#[tokio::test]
async fn honest_attestation_of_rotated_authenticator_older_than_its_account_is_valid_after_rerun() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let field_id =
        derive_authenticator_function_ref_v1_dynamic_field_id(env.account_ref().object_id).unwrap();

    // Write another dynamic field of the account: the account moves to a new
    // version, and its authenticator function reference is not written.
    let tx = env.account_transaction();
    let effects = env.submit(tx, None).await;
    assert!(
        effects.status().is_success(),
        "changing the account must succeed, got {:?}",
        effects.status()
    );

    let tx = env.account_transaction();
    let attestation = env.attest(&tx);
    let attested_version = env.account_ref().version();
    assert!(
        env.object(&field_id).version() < attested_version,
        "the account must be at a higher version than its authenticator function reference"
    );

    // Rotate to an authenticator that rejects the signature the transaction
    // carries, so the live authentication run fails and triggers the re-run.
    env.rotate_authenticator_function(AA_AUTHENTICATE_ED25519_VIA_SIGNING_DIGEST)
        .await;
    assert!(
        env.object(&field_id).version() > attested_version,
        "the rotation must write the reference above the attested account version"
    );

    let effects = env.submit(tx, Some(attestation)).await;

    assert_move_authentication_error(&effects);
    assert_valid_after_rerun(&env, &effects);
    assert_charged(&effects);
}

/// Submits `tx`, attested with `attestation`, in one commit right after a
/// transaction that deletes the account, the authenticator's input, so that
/// the attested transaction fails on the deleted input. Returns its effects.
/// A deletion at or below the horizon of the commit is seen by post-consensus
/// validation instead, which drops the transaction before execution.
async fn submit_after_deleting_the_account(
    env: &mut AbstractAccountTestEnv,
    tx: TransactionEnvelope,
    attestation: Attestation,
) -> TransactionEffects {
    let delete_account = env.delete_account_transaction();

    let [deletion_effects, effects]: [TransactionEffects; 2] = env
        .submit_in_one_commit(vec![
            (delete_account, None, None),
            (tx, Some(attestation), None),
        ])
        .await
        .try_into()
        .expect("the effects of both transactions");
    assert!(
        deletion_effects.status().is_success(),
        "deleting the account must succeed, got {:?}",
        deletion_effects.status()
    );
    assert_eq!(
        effects.status(),
        &ExecutionStatus::Failure {
            error: ExecutionError::InputObjectDeleted,
            command: None,
        }
    );

    effects
}

/// An authenticator input deleted after an honest attestation is a changed
/// one: the deletion superseded the recorded version, so the judge re-runs
/// authentication there, where it passes. The account pays, as for a failure
/// it authorized, and the record is `ValidAfterRerun`.
#[tokio::test]
async fn deleted_authenticator_input_is_charged_and_recorded_valid_after_rerun() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction();

    // Attested while the account, the authenticator's input, still exists.
    let attestation = env.attest(&tx);
    let effects = submit_after_deleting_the_account(&mut env, tx, attestation).await;

    assert_charged(&effects);
    assert_valid_after_rerun(&env, &effects);
}

/// The same deletion, but the transaction fails authentication at the recorded
/// version too: the re-run there fails, so the attestor is refuted with the
/// re-run's units and nobody is charged.
#[tokio::test]
async fn deleted_authenticator_input_failing_at_the_recorded_version_is_recorded_refuted() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();

    // Signed with a key the account has never held, so authentication fails
    // at the recorded version, which the attestor claims it passed at.
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let gas_coin_before = gas_coin(&env, &tx);
    let effects = submit_after_deleting_the_account(&mut env, tx, attestation).await;

    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
    assert_refuted(&env, &effects);
}

/// A sponsor that signed with its key is charged no more than an account
/// would be: the authentication fails at the recorded versions, so the
/// attestation is refuted, nobody pays, and the record carries the units of
/// one failed authentication run.
#[tokio::test]
async fn sponsored_failed_authentication_charges_nobody_and_is_recorded_refuted() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();

    // The same failure without a sponsor first, to learn what one failed
    // authentication run costs.
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let effects = env.submit(tx, Some(attestation)).await;
    let one_run_units = assert_refuted(&env, &effects);

    let tx = env.sponsored_account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let gas_coin_before = gas_coin(&env, &tx);
    let effects = env.submit(tx, Some(attestation)).await;

    assert_move_authentication_error(&effects);
    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
    assert_eq!(assert_refuted(&env, &effects), one_run_units);
}

/// Without `refuted_attestation_charges_nobody`, the engine charges such a
/// sponsor without asking the judge, which is asked afterwards for the record
/// alone.
#[tokio::test]
async fn sponsored_failed_authentication_charges_the_sponsor_without_the_flag() {
    let _guard = attestation_config_with(None, |config| {
        config.set_refuted_attestation_charges_nobody_for_testing(false);
    });

    let mut env = AbstractAccountTestEnv::new().await;

    // Signed with a key the account has never held, so authentication fails
    // at the one version the attestor recorded, the account's current one.
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();
    let tx = env.sponsored_account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let effects = env.submit(tx, Some(attestation)).await;

    assert_move_authentication_error(&effects);
    assert_charged(&effects);
    assert_eq!(
        effects.gas_object().owner(),
        &Owner::Address(env.funder()),
        "the sponsor's coin pays"
    );
    assert_refuted(&env, &effects);
}

/// A sponsor that signed with its key pays when the account is at fault: the
/// attestation was honest and a key rotation made the authentication fail
/// afterwards, so the judge's re-run passes at the recorded versions.
#[tokio::test]
async fn sponsored_honest_attestation_of_a_rotated_account_is_recorded_valid_after_rerun_and_charged()
 {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.sponsored_account_transaction();
    let attestation = env.attest(&tx);
    env.rotate_owner_key().await;

    let effects = env.submit(tx, Some(attestation)).await;

    assert_move_authentication_error(&effects);
    assert_valid_after_rerun(&env, &effects);
    assert_charged(&effects);
    assert_eq!(
        effects.gas_object().owner(),
        &Owner::Address(env.funder()),
        "the sponsor's coin pays"
    );
}

/// Under [`cancelling_config()`], submits two account transactions in one
/// commit, so the second one, attested and executed with `source` when given,
/// is cancelled. Returns the environment, the cancelled transaction's effects
/// and its gas coin as it was before.
async fn submit_cancelled_attested_transaction(
    source: Option<AttestationSource>,
) -> (AbstractAccountTestEnv, TransactionEffects, Object) {
    let mut env = AbstractAccountTestEnv::new().await;
    let first = env.account_transaction();
    let tx = env.account_transaction();
    let attestation = env.attest(&tx);
    let gas_coin_before = gas_coin(&env, &tx);

    // Both touch the account, so the second one is cancelled.
    let [first_effects, effects]: [TransactionEffects; 2] = env
        .submit_in_one_commit(vec![(first, None, None), (tx, Some(attestation), source)])
        .await
        .try_into()
        .expect("the effects of both transactions");
    assert!(
        first_effects.status().is_success(),
        "the first transaction must run, got {:?}",
        first_effects.status()
    );
    let ExecutionStatus::Failure { error, .. } = effects.status() else {
        panic!("expected a cancellation, got {:?}", effects.status());
    };
    assert!(
        is_cancellation(error),
        "expected a cancellation, got {error:?}"
    );

    (env, effects, gas_coin_before)
}

/// A transaction cancelled at the consensus commit never runs its
/// authenticators, and the cancellation is reported in their place. The engine
/// asks nobody about a cancellation, so nobody pays, and the judge, asked
/// afterwards for the record, blames nobody: the attestation stays valid.
#[tokio::test]
async fn cancelled_attested_transaction_charges_nobody_and_is_recorded_valid() {
    let _guard = cancelling_config();

    let (env, effects, gas_coin_before) = submit_cancelled_attested_transaction(None).await;

    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
    assert_record(&env, &effects, AttestationVerdict::Valid);
}

/// A cancelled attested transaction is counted under its attestor's hostname,
/// as not charged when its gas owner is a Move account.
#[tokio::test]
async fn cancelled_attested_transaction_counts_for_its_attestor() {
    let _guard = cancelling_config();

    let (env, _, _) = submit_cancelled_attested_transaction(None).await;

    let epoch_store = env.authority.epoch_store_for_testing();
    let attestor = epoch_store.committee().authority_by_index(0).unwrap();
    let hostnames = epoch_store
        .epoch_start_state()
        .get_authority_names_to_hostnames();
    assert_eq!(
        env.authority
            .metrics
            .cancelled_attested_transactions
            .with_label_values(&[
                hostnames[attestor].as_str(),
                "false",
                "shared_object_congestion",
            ])
            .get(),
        1
    );
}

/// With DKG timed out, a transaction that uses `Random` is cancelled at
/// sequencing without any congestion. It is counted under its attestor's
/// hostname and `randomness_unavailable`, as not charged since its gas owner is
/// a Move account.
#[tokio::test]
async fn attested_transaction_cancelled_for_unavailable_randomness_counts_for_its_attestor() {
    let _guard = dkg_timed_out_config();

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction_using_randomness();
    let attestation = env.attest(&tx);
    let effects = env.submit(tx, Some(attestation)).await;

    assert!(
        matches!(
            effects.status(),
            ExecutionStatus::Failure {
                error: ExecutionError::ExecutionCanceledDueToRandomnessUnavailable,
                ..
            }
        ),
        "expected a cancellation for unavailable randomness, got {:?}",
        effects.status()
    );
    assert_eq!(
        env.authority
            .metrics
            .cancelled_attested_transactions
            .with_label_values(&[
                attestor_hostname(&env).as_str(),
                "false",
                "randomness_unavailable",
            ])
            .get(),
        1
    );
}

/// The hostname of the attestor at index 0, which every attestation of these
/// tests names.
fn attestor_hostname(env: &AbstractAccountTestEnv) -> String {
    let epoch_store = env.authority.epoch_store_for_testing();
    let attestor = epoch_store.committee().authority_by_index(0).unwrap();
    let hostnames = epoch_store
        .epoch_start_state()
        .get_authority_names_to_hostnames();

    hostnames[attestor].clone()
}

/// The number of verdicts of the kind `verdict` counted for the attestor of
/// these tests.
fn counted_verdicts(env: &AbstractAccountTestEnv, verdict: &str) -> u64 {
    env.authority
        .metrics
        .attestation_verdicts_total
        .with_label_values(&[attestor_hostname(env).as_str(), verdict])
        .get()
}

/// The units of refuted verdicts counted for the attestor of these tests.
fn counted_refuted_units(env: &AbstractAccountTestEnv) -> u64 {
    env.authority
        .metrics
        .attestation_refuted_units
        .with_label_values(&[attestor_hostname(env).as_str()])
        .get()
}

/// A valid attestation is counted as a `valid` verdict under its attestor's
/// hostname, and adds no refuted units.
#[tokio::test]
async fn valid_attestation_counts_for_its_attestor() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction();
    let attestation = env.attest(&tx);
    let valid_before = counted_verdicts(&env, "valid");
    let effects = env.submit(tx, Some(attestation)).await;

    assert_record(&env, &effects, AttestationVerdict::Valid);
    assert_eq!(counted_verdicts(&env, "valid"), valid_before + 1);
    assert_eq!(counted_verdicts(&env, "refuted"), 0);
    assert_eq!(counted_refuted_units(&env), 0);
}

/// A refuted attestation is counted as a `refuted` verdict under its
/// attestor's hostname, with the units of its record.
#[tokio::test]
async fn refuted_attestation_counts_for_its_attestor_with_its_units() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;

    // Signed with a key the account has never held, so authentication fails
    // at the one version the attestor recorded, the account's current one.
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let effects = env.submit(tx, Some(attestation)).await;

    let units = assert_refuted(&env, &effects);
    assert_eq!(counted_verdicts(&env, "refuted"), 1);
    assert_eq!(counted_refuted_units(&env), units);
}

/// A node executing from a checkpoint counts the certified record of a
/// transaction, and nothing for a transaction without one.
#[tokio::test]
async fn certified_record_counts_for_its_attestor() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();

    let record = AttestationRecord {
        attestor: 0,
        verdict: AttestationVerdict::Refuted { units: 7 },
    };
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let effects = env
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(Some(record))),
        )
        .await;

    assert_eq!(
        env.attestation_record(effects.transaction_digest()),
        Some(record)
    );
    assert_eq!(counted_verdicts(&env, "refuted"), 1);
    assert_eq!(counted_refuted_units(&env), 7);

    let valid_before = counted_verdicts(&env, "valid");
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let effects = env
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(None)),
        )
        .await;

    assert_eq!(env.attestation_record(effects.transaction_digest()), None);
    assert_eq!(counted_verdicts(&env, "valid"), valid_before);
    assert_eq!(counted_verdicts(&env, "refuted"), 1);
    assert_eq!(counted_refuted_units(&env), 7);
}

/// A node executing from a checkpoint has no record for a valid attestation,
/// and its answer for no record is that the gas owner pays; the engine never
/// asks about a cancellation, so nobody pays there either.
#[tokio::test]
async fn cancelled_attested_transaction_charges_nobody_without_a_judge() {
    let _guard = cancelling_config();

    let (env, effects, gas_coin_before) =
        submit_cancelled_attested_transaction(Some(AttestationSource::Certified(None))).await;

    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
    assert_eq!(env.attestation_record(effects.transaction_digest()), None);
}

/// A node executing from a checkpoint applies the certified record and never
/// judges: a refuted record charges nobody, although the re-run would have
/// passed here.
#[tokio::test]
async fn certified_refuted_record_charges_nobody_without_a_judge() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction();
    let attestation = env.attest(&tx);
    env.rotate_owner_key().await;

    let record = AttestationRecord {
        attestor: 0,
        verdict: AttestationVerdict::Refuted { units: 0 },
    };
    let gas_coin_before = gas_coin(&env, &tx);
    let effects = env
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(Some(record))),
        )
        .await;

    assert_move_authentication_error(&effects);
    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
    assert_eq!(
        env.attestation_record(effects.transaction_digest()),
        Some(record),
        "the certified record is stored as is"
    );
}

/// A node executing from a checkpoint applies a certified undecided record as
/// the validators did when their judge could not decide: nobody is charged,
/// although the re-run would have passed here.
#[tokio::test]
async fn certified_undecided_record_charges_nobody_without_a_judge() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction();
    let attestation = env.attest(&tx);
    env.rotate_owner_key().await;

    let record = AttestationRecord {
        attestor: 0,
        verdict: AttestationVerdict::Undecided,
    };
    let gas_coin_before = gas_coin(&env, &tx);
    let effects = env
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(Some(record))),
        )
        .await;

    assert_move_authentication_error(&effects);
    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
    assert_eq!(
        env.attestation_record(effects.transaction_digest()),
        Some(record),
        "the certified record is stored as is"
    );
}

/// As above, with a sponsor that signed: a certified undecided record charges
/// the sponsor nothing either.
#[tokio::test]
async fn certified_undecided_record_charges_no_sponsor_without_a_judge() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.sponsored_account_transaction();
    let attestation = env.attest(&tx);
    env.rotate_owner_key().await;

    let record = AttestationRecord {
        attestor: 0,
        verdict: AttestationVerdict::Undecided,
    };
    let gas_coin_before = gas_coin(&env, &tx);
    let effects = env
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(Some(record))),
        )
        .await;

    assert_move_authentication_error(&effects);
    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
}

/// Only the records other than [`AttestationVerdict::Valid`] are certified, so
/// a checkpoint without a record for the transaction means a valid
/// attestation: the account is charged, although the judge would have refuted
/// the attestation here.
#[tokio::test]
async fn certified_valid_attestation_charges_the_gas_owner_without_a_judge() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());

    let effects = env
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(None)),
        )
        .await;

    assert_move_authentication_error(&effects);
    assert_charged(&effects);
    assert_eq!(env.attestation_record(effects.transaction_digest()), None);
}

/// As above, with a sponsor that signed: without a certified record the
/// sponsor is charged.
#[tokio::test]
async fn certified_valid_attestation_charges_the_sponsor_without_a_judge() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();
    let tx = env.sponsored_account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());

    let effects = env
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(None)),
        )
        .await;

    assert_move_authentication_error(&effects);
    assert_charged(&effects);
    assert_eq!(
        effects.gas_object().owner(),
        &Owner::Address(env.funder()),
        "the sponsor's coin pays"
    );
}

/// A node executing from a checkpoint applies a certified `ValidAfterRerun` record
/// without a judge: the gas owner pays the re-run's units the record carries,
/// on top of what it pays without a record.
#[tokio::test]
async fn certified_valid_after_rerun_record_charges_the_rerun_without_a_judge() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();

    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let without_record = env
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(None)),
        )
        .await;

    // Whole rounding steps, so the sum rounds as execution's run alone does.
    let units = 3 * gas_rounding_step(&env);
    let record = AttestationRecord {
        attestor: 0,
        verdict: AttestationVerdict::ValidAfterRerun { units },
    };
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let attestation = env.attest_with_account_version(env.account_ref().version());
    let effects = env
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(Some(record))),
        )
        .await;

    assert_move_authentication_error(&effects);
    assert_eq!(
        effects.gas_cost_summary().computation_cost,
        without_record.gas_cost_summary().computation_cost + units * env.rgp(),
        "the gas owner must pay the certified re-run's {units} units on top"
    );
    assert_eq!(
        env.attestation_record(effects.transaction_digest()),
        Some(record),
        "the certified record is stored as is"
    );
}

/// Executes `tx` judged on `validator`, then on `node` with the record the
/// validator stored, as a checkpoint certifies it, and asserts the same
/// effects digest.
async fn assert_certified_record_reproduces_the_judged_effects(
    validator: &AbstractAccountTestEnv,
    node: &AbstractAccountTestEnv,
    tx: TransactionEnvelope,
    attestation: Attestation,
) {
    let judged = validator
        .submit(tx.clone(), Some(attestation.clone()))
        .await;
    assert_move_authentication_error(&judged);
    // Only the records other than `Valid` are certified.
    let record = validator
        .attestation_record(judged.transaction_digest())
        .filter(|record| !record.verdict.is_valid());
    let certified = node
        .submit_with_source(
            tx,
            Some(attestation),
            Some(AttestationSource::Certified(record)),
        )
        .await;

    assert_eq!(
        judged.digest(),
        certified.digest(),
        "a node executing from the checkpoint must write the validator's effects, record {record:?}"
    );
}

/// A node executing from a checkpoint must write the effects the validators
/// wrote. Two environments with the same state execute the same attested
/// transaction, the first judging it and the second applying the record the
/// first one stored: once with the account at fault, where the gas owner pays,
/// also for the judge's re-run the record certifies, and once with the
/// attestor at fault, where nobody pays, and the same with a sponsor.
#[tokio::test]
async fn certified_record_reproduces_the_judged_effects() {
    let _guard = attestation_config(None);

    let (mut validator, node) = AbstractAccountTestEnv::new_pair().await;

    // The account at fault: attested before a key rotation, which both
    // environments apply alike. Once paid by the account, and once by a
    // sponsor that signed.
    let tx = validator.account_transaction();
    let attestation = validator.attest(&tx);
    let sponsored_tx = validator.sponsored_account_transaction();
    let sponsored_attestation = validator.attest(&sponsored_tx);
    let (_, new_key): (_, AccountPrivateKey) = get_key_pair();
    let rotation = validator.rotate_owner_key_transaction(&new_key);
    for env in [&validator, &node] {
        let effects = env.submit(rotation.clone(), None).await;
        assert!(
            effects.status().is_success(),
            "rotating the owner key must succeed, got {:?}",
            effects.status()
        );
    }
    assert_certified_record_reproduces_the_judged_effects(&validator, &node, tx, attestation).await;
    assert_certified_record_reproduces_the_judged_effects(
        &validator,
        &node,
        sponsored_tx,
        sponsored_attestation,
    )
    .await;

    // The attestor at fault: signed with a key the account has never held and
    // attested at the current version.
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();
    let tx = validator.account_transaction_signed_with(&unrelated_key);
    let attestation = validator.attest_with_account_version(validator.account_ref().version());
    assert_certified_record_reproduces_the_judged_effects(&validator, &node, tx, attestation).await;

    // The attestor at fault again, with a sponsor that signed.
    let tx = validator.sponsored_account_transaction_signed_with(&unrelated_key);
    let attestation = validator.attest_with_account_version(validator.account_ref().version());
    assert_certified_record_reproduces_the_judged_effects(&validator, &node, tx, attestation).await;
}

/// The transaction authenticates and runs, but the attestation claims the
/// largest computation estimate consensus accepts for a trivial transaction, so
/// it is recorded inaccurate rather than valid.
#[tokio::test]
async fn overclaimed_units_are_recorded_inaccurate() {
    let _guard = attestation_config(Some(10));

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction();
    let attestation = env.attest_with_account_version(env.account_ref().version());

    let effects = env.submit(tx, Some(attestation)).await;

    assert!(
        matches!(effects.status(), ExecutionStatus::Success),
        "got {:?}",
        effects.status()
    );
    assert_record(&env, &effects, AttestationVerdict::Inaccurate);
}

/// The same overclaim on a transaction whose authentication fails after an
/// honest attestation is not assessed: the body never ran, so the executed
/// units measure only the authenticator and say nothing about the claim. The
/// judge's re-run confirms the attestation rather than finding it inaccurate,
/// and the account still pays for the failure.
#[tokio::test]
async fn overclaim_is_not_assessed_when_the_body_never_ran() {
    let _guard = attestation_config(Some(10));

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction();
    let attestation = env.attest_with_account_version(env.account_ref().version());
    env.rotate_owner_key().await;

    let effects = env.submit(tx, Some(attestation)).await;

    assert_move_authentication_error(&effects);
    assert_valid_after_rerun(&env, &effects);
    assert_charged(&effects);
}

/// Without validator attestation nothing is attested, so nothing is recorded.
#[tokio::test]
async fn unattested_submission_leaves_no_record() {
    let _guard = unattested_config();

    let mut env = AbstractAccountTestEnv::new().await;
    let tx = env.account_transaction();

    let effects = env.submit(tx, None).await;

    assert!(
        matches!(effects.status(), ExecutionStatus::Success),
        "got {:?}",
        effects.status()
    );
    assert_eq!(env.attestation_record(effects.transaction_digest()), None);
}

/// Without validator attestation there is no judge to ask, so a gas owner
/// whose authenticator fails is not charged, as before the flag.
#[tokio::test]
async fn unattested_failed_authentication_charges_nobody() {
    let _guard = unattested_config();

    let mut env = AbstractAccountTestEnv::new().await;
    let (_, unrelated_key): (_, AccountPrivateKey) = get_key_pair();
    let tx = env.account_transaction_signed_with(&unrelated_key);
    let gas_coin_before = gas_coin(&env, &tx);

    let effects = env.submit(tx, None).await;

    assert_move_authentication_error(&effects);
    let gas_coin_after = env.object(&gas_coin_before.id());
    assert_not_charged(&effects, &gas_coin_before, &gas_coin_after);
    assert_eq!(env.attestation_record(effects.transaction_digest()), None);
}

/// A Move account freezes one of its coins, then sends a transaction that pays
/// gas with the coin's version from before the freeze, while its authenticator
/// names the frozen version. The attestor's dry run refuses it with
/// [`UserInputError::InconsistentInput`] when it lists the inputs, before it
/// reads any, so the two versions do not reach
/// [`iota_transaction_checks::checked_input_objects_union()`]. The
/// authenticator does not accept the extra argument either, but that check
/// comes later.
#[tokio::test]
async fn dry_run_refuses_gas_coin_named_at_another_version_by_authenticator() {
    let _guard = attestation_config(None);

    let mut env = AbstractAccountTestEnv::new().await;
    let (owned_coin, frozen_coin) = env.freeze_account_coin().await;
    assert_ne!(owned_coin.version, frozen_coin.version);
    let tx = env.account_transaction_with_authenticator_input(owned_coin, frozen_coin);

    let error = env
        .try_attest(&tx)
        .expect_err("the dry run must refuse the transaction");

    assert!(
        matches!(
            &error,
            IotaError::UserInput {
                error: UserInputError::InconsistentInput { object_id }
            } if *object_id == owned_coin.object_id
        ),
        "expected InconsistentInput for the coin, got {error:?}"
    );
}
