// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for executing a transaction authenticated by a Move account when
//! consensus has cancelled the transaction.

use std::collections::{BTreeMap, HashMap};

use iota_protocol_config::ProtocolConfig;
use iota_sdk_move_types::{iota_framework::object::ID, move_stdlib::ascii};
use iota_sdk_types::{
    Address, ExecutionStatus, GasCostSummary, Input, MoveAuthenticator, MoveAuthenticatorV1,
    MoveStruct, ObjectId, Owner, SharedObjectReference, StructTag, Transaction, TransactionDigest,
    TransactionEffects, TransactionExpiration, TransactionKind, UserSignature, Version,
    VersionAssignment,
};
use iota_types::{
    IOTA_FRAMEWORK_PACKAGE_ID,
    account_abstraction::authenticator_function::{
        AuthenticatorFunctionRefV1, AuthenticatorFunctionRefV1Ext,
        derive_authenticator_function_ref_v1_dynamic_field_id,
    },
    crypto::AccountPrivateKey,
    effects::TransactionEffectsAPI,
    error::ExecutionError,
    executable_transaction::VerifiedExecutableTransaction,
    object::{OBJECT_START_VERSION, Object},
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{CallArg, TEST_ONLY_GAS_UNIT_FOR_TRANSFER, TransactionAPI},
    utils::to_sender_signed_transaction_with_optional_sponsor,
};

use crate::authority::{
    ExecutionEnv,
    authority_per_epoch_store::CancelConsensusTransactionReason,
    shared_object_version_manager::{Schedulable, SharedObjVerManager},
    test_authority_builder::TestAuthorityBuilder,
};

/// Returns the dynamic field object holding `account`'s authenticator function
/// reference.
fn authenticator_function_ref_field(account: &Object) -> Object {
    let account_id = account.id();
    let field_id = derive_authenticator_function_ref_v1_dynamic_field_id(account_id).unwrap();
    let account_type = account.struct_tag().unwrap();
    let field_type = StructTag::new_dynamic_field(
        StructTag::new_authenticator_function_ref_v1_key(),
        AuthenticatorFunctionRefV1::type_(account_type),
    );
    let authenticator_function_ref = AuthenticatorFunctionRefV1::new(
        ID::new(IOTA_FRAMEWORK_PACKAGE_ID),
        ascii::String::new(b"authenticator".to_vec()),
        ascii::String::new(b"authenticate".to_vec()),
    );
    // `Field { id: UID, name: AuthenticatorFunctionRefV1Key, value }`, where the
    // key is an empty struct encoded as one `bool`.
    let contents = bcs::to_bytes(&(field_id, false, authenticator_function_ref)).unwrap();
    let field = MoveStruct::new(field_type.into(), OBJECT_START_VERSION, contents).unwrap();
    Object::new_move(
        field,
        Owner::Object(account_id),
        TransactionDigest::GENESIS_MARKER,
    )
}

/// Why the transaction is cancelled at sequencing.
enum Cancellation {
    /// Randomness is unavailable; the transaction uses `Random`.
    RandomnessUnavailable,
    /// Execution-worker congestion, with this suggested gas price; the
    /// account is the transaction's only shared input.
    ExecutionWorkerCongestion(u64),
    /// The transaction dependency is still pending; the account is the
    /// transaction's only shared input.
    PendingTransactionDependency,
}

/// Executes a transaction sent by a Move account, which also pays for gas,
/// with the versions `SharedObjVerManager` assigns it when it is cancelled
/// for `cancellation`.
async fn execute_cancelled_move_account_transaction(
    cancellation: Cancellation,
) -> (TransactionEffects, Option<ExecutionError>) {
    let account = Object::shared_for_testing();
    let account_id = account.id();
    let sender: Address = account_id.into();
    let gas_id = ObjectId::random();
    let objects = vec![
        authenticator_function_ref_field(&account),
        account,
        Object::with_id_owner_for_testing(gas_id, sender),
    ];
    let authority = TestAuthorityBuilder::new()
        .with_starting_objects(&objects)
        .build()
        .await;
    let epoch_store = authority.epoch_store_for_testing();
    let rgp = authority.reference_gas_price_for_testing().unwrap();

    let gas_ref = authority.get_object(&gas_id).unwrap().object_ref();

    let mut builder = ProgrammableTransactionBuilder::new();
    let has_dependency = matches!(cancellation, Cancellation::PendingTransactionDependency);
    let (cancellation_reason, expected_versions) = match cancellation {
        Cancellation::RandomnessUnavailable => {
            let randomness_state = authority.get_object(&ObjectId::RANDOMNESS_STATE).unwrap();
            let Owner::Shared(randomness_initial_version) = randomness_state.owner else {
                panic!("the randomness state must be a shared object");
            };
            builder
                .input(CallArg::Shared(SharedObjectReference::new(
                    ObjectId::RANDOMNESS_STATE,
                    randomness_initial_version,
                    false,
                )))
                .unwrap();
            (
                CancelConsensusTransactionReason::DkgFailed,
                vec![
                    VersionAssignment::new(
                        ObjectId::RANDOMNESS_STATE,
                        Version::RANDOMNESS_UNAVAILABLE,
                    ),
                    VersionAssignment::new(account_id, Version::CANCELED_READ),
                ],
            )
        }
        Cancellation::ExecutionWorkerCongestion(suggested_gas_price) => (
            CancelConsensusTransactionReason::ExecutionWorkerCongestion {
                suggested_gas_price: Some(suggested_gas_price),
            },
            vec![
                VersionAssignment::new(account_id, Version::CANCELED_READ),
                VersionAssignment::new(
                    gas_id,
                    Version::new_congested_with_suggested_gas_price(suggested_gas_price).unwrap(),
                ),
            ],
        ),
        Cancellation::PendingTransactionDependency => (
            CancelConsensusTransactionReason::PendingTransactionDependency,
            vec![
                VersionAssignment::new(account_id, Version::CANCELED_READ),
                VersionAssignment::new(gas_id, Version::TRANSACTION_DEPENDENCY_PENDING),
            ],
        ),
    };
    let mut tx = Transaction::new_programmable_allow_sponsor(
        sender,
        vec![gas_ref],
        builder.finish(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10,
        rgp,
        sender,
    );
    if has_dependency {
        // A dependency this node does not have.
        let TransactionKind::Programmable(programmable) = tx.kind_mut() else {
            panic!("the transaction is programmable");
        };
        programmable
            .inputs
            .push(Input::TransactionDependency(TransactionDigest::random()));
        *tx.expiration_mut_for_testing() = TransactionExpiration::Epoch(epoch_store.epoch());
    }
    let authenticator = MoveAuthenticatorV1::new(
        vec![],
        vec![],
        SharedObjectReference::new(account_id, OBJECT_START_VERSION, false),
    );
    let authenticator = UserSignature::MoveAuthenticator(MoveAuthenticator::from(authenticator));
    let tx = to_sender_signed_transaction_with_optional_sponsor(
        tx,
        authenticator,
        None::<&AccountPrivateKey>,
    );
    let verified = epoch_store.verify_transaction(tx).unwrap();
    let executable =
        VerifiedExecutableTransaction::new_from_checkpoint(verified, epoch_store.epoch(), 1);

    let assigned_versions = SharedObjVerManager::assign_versions_for_transaction(
        &epoch_store,
        &Schedulable::Transaction(&executable),
        &mut HashMap::new(),
        &BTreeMap::from([(*executable.digest(), cancellation_reason)]),
        epoch_store
            .protocol_config()
            .congestion_control_gas_price_feedback_mechanism(),
    );
    assert_eq!(assigned_versions, expected_versions);

    let env = ExecutionEnv::new().with_assigned_versions(assigned_versions);
    // With the P-COOL flow, a committee validator executes only
    // transactions of commits its consensus handler assigned.
    epoch_store.assign_commit_to_transactions(1, vec![executable.key()]);
    authority
        .try_execute_immediately(&executable, env, &epoch_store)
        .unwrap()
}

/// Without the P-COOL flow, as on Mainnet and Testnet, a transaction that uses
/// `Random` and is sent by a Move account gets the usual cancellation effects
/// when consensus cancels it because randomness is unavailable.
#[tokio::test]
async fn cancelled_move_account_transaction_gets_cancellation_effects() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_pcool_flow_for_testing(false);
        config
    });
    let (effects, execution_error) =
        execute_cancelled_move_account_transaction(Cancellation::RandomnessUnavailable).await;
    assert!(
        matches!(
            effects.status(),
            ExecutionStatus::Failure { error, .. }
                if error.is_execution_canceled_due_to_randomness_unavailable()
        ),
        "expected cancellation effects, got {:?}",
        effects.status()
    );
    assert!(execution_error.is_some());
}

/// With the P-COOL flow, the account's authenticator does not run for
/// a cancelled transaction either, so the account, which pays for gas, did not
/// authorize it: the transaction gets the cancellation effects and nobody is
/// charged.
#[tokio::test]
async fn cancelled_move_account_transaction_charges_nobody_with_the_pcool_flow() {
    let (effects, _) =
        execute_cancelled_move_account_transaction(Cancellation::RandomnessUnavailable).await;

    assert!(
        matches!(
            effects.status(),
            ExecutionStatus::Failure { error, .. }
                if error.is_execution_canceled_due_to_randomness_unavailable()
        ),
        "expected cancellation effects, got {:?}",
        effects.status()
    );
    assert_eq!(effects.gas_cost_summary(), &GasCostSummary::default());
}

/// With the P-COOL flow, a transaction cancelled for execution-worker
/// congestion charges nobody either when a Move account pays for its gas. The
/// effects report execution-worker congestion and name no object, although the
/// account is a shared input.
#[tokio::test]
async fn worker_congestion_cancelled_move_account_transaction_charges_nobody_with_the_pcool_flow() {
    let suggested_gas_price = 2_000;
    let (effects, _) = execute_cancelled_move_account_transaction(
        Cancellation::ExecutionWorkerCongestion(suggested_gas_price),
    )
    .await;

    assert!(
        matches!(
            effects.status(),
            ExecutionStatus::Failure {
                error: iota_sdk_types::ExecutionError::ExecutionCanceledDueToExecutionWorkerCongestion {
                    suggested_gas_price: price,
                },
                ..
            } if *price == suggested_gas_price
        ),
        "expected execution-worker congestion cancellation effects, got {:?}",
        effects.status()
    );
    assert_eq!(effects.gas_cost_summary(), &GasCostSummary::default());
}

/// With the P-COOL flow, a transaction cancelled because its transaction
/// dependency was still pending charges nobody either when a Move account pays
/// for its gas. The effects report the pending dependency.
#[tokio::test]
async fn pending_dependency_cancelled_move_account_transaction_charges_nobody_with_the_pcool_flow()
{
    let (effects, _) =
        execute_cancelled_move_account_transaction(Cancellation::PendingTransactionDependency)
            .await;

    assert!(
        matches!(
            effects.status(),
            ExecutionStatus::Failure {
                error: iota_sdk_types::ExecutionError::ExecutionCanceledDueToPendingTransactionDependency,
                ..
            }
        ),
        "expected the cancellation for a pending transaction dependency, got {:?}",
        effects.status()
    );
    assert_eq!(effects.gas_cost_summary(), &GasCostSummary::default());
}
