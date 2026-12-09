// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for failing a transaction with effects when a check before
//! execution fails, instead of halting the validator. They cover a Move
//! authenticator whose account cannot be resolved, both when a sponsor pays gas
//! and when the account pays its own, and the executor handling a resolution
//! failure. With the P-COOL flow, they also cover who pays: nobody,
//! when the gas owner is an account that did not authorize the transaction.

use std::{
    cell::Cell, collections::HashSet, path::PathBuf, str::FromStr, sync::Arc, time::Duration,
};

use iota_execution::executor::AuthenticatedTransaction;
use iota_move_build::BuildConfig;
use iota_protocol_config::{OverrideGuard, ProtocolConfig};
use iota_sdk_types::{
    Address, ExecutionStatus, GasCostSummary, GasPayment, Identifier, MoveAuthenticator,
    MoveAuthenticatorV1, ObjectId, OwnedObjectReference, Owner, ProgrammableTransaction,
    SharedObjectReference, Transaction, TransactionDigest, TransactionEffects, TransactionKind,
    TypeTag, UnchangedSharedKind, UserSignature, Version, VersionAssignment, crypto::Intent,
};
use iota_types::{
    IOTA_FRAMEWORK_PACKAGE_ID,
    account_abstraction::authenticator_function::{
        MoveAuthenticatorForExecution, MoveAuthenticatorsForExecution, extract_auth_fun_refs,
    },
    attestation::{
        Attestation, AttestationData, AttestationRecord, AttestationVerdict, SharedInputIndex,
    },
    auth_context::AuthContextData,
    crypto::{AccountPrivateKey, get_key_pair},
    effects::{TransactionEffectsAPI, TransactionEffectsExt},
    error::{ExecutionError, ExecutionErrorKind, IotaError, IotaResult},
    executable_transaction::VerifiedExecutableTransaction,
    execution::AuthenticateThenExecuteOutput,
    gas::{IotaGasStatus, IotaGasStatusAPI},
    move_package,
    object::{OBJECT_START_VERSION, Object},
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{
        CallArg, CheckedInputObjects, InputObjectKind, InputObjects, ObjectReadResult,
        ObjectReadResultKind, TEST_ONLY_GAS_UNIT_FOR_PUBLISH, TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        TransactionAPI, TransactionEnvelope,
    },
    utils::{to_sender_signed_transaction, to_sender_signed_transaction_with_optional_sponsor},
};

use crate::{
    authority::{
        AuthorityState, ExecutionEnv, ValidationOutputs,
        authority_per_epoch_store::{AuthorityPerEpochStore, ExecutionIndices},
        shared_object_version_manager::Schedulable,
        test_authority_builder::TestAuthorityBuilder,
    },
    execution_scheduler::{ExecutionSchedulerAPI, transaction_manager::AttestationSource},
};

/// Who pays gas for the transfer of an [`UnresolvedAccountSetup`].
#[derive(Clone, Copy)]
enum GasPayer<'a> {
    /// The account, which sends the transfer.
    Account,
    /// A sponsor that signs, for the account sending the transfer.
    Sponsor(&'a (Address, AccountPrivateKey)),
    /// The account, as the sponsor of a sender that signs.
    AccountAsSponsorOf(&'a (Address, AccountPrivateKey)),
}

/// An authority and a transaction whose Move authenticator names an object
/// the account check rejects: a shared object with no authenticator function
/// field, which fails with `MoveAuthenticatorNotFound`.
///
/// The P-COOL consensus handler cannot keep this check because it answers from
/// its own load of the account, which can differ between validators. Once the
/// check leaves the handler, the transaction reaches execution, where the
/// failure to resolve the account produces failure effects instead of halting
/// the validator. The setup skips the consensus handler and hands the
/// transaction straight to execution, so execution is the first place the
/// account is checked.
struct UnresolvedAccountSetup {
    authority: Arc<AuthorityState>,
    account_id: ObjectId,
    transfer_id: ObjectId,
    gas_id: ObjectId,
    shared_id: Option<ObjectId>,
    /// The version consensus assigns to the shared input.
    shared_version: Version,
    sender: Address,
    executable: VerifiedExecutableTransaction,
}

impl UnresolvedAccountSetup {
    /// Builds the authority and the transfer that `account` authenticates, with
    /// gas paid as `gas_payer` says. A `shared` object becomes a mutable input
    /// that no command uses.
    async fn new(
        account: Object,
        transfer_id: ObjectId,
        gas_id: ObjectId,
        recipient: Address,
        gas_payer: GasPayer<'_>,
        shared: Option<Object>,
    ) -> Self {
        Self::new_with_second_gas_coin(
            account,
            transfer_id,
            gas_id,
            None,
            recipient,
            gas_payer,
            shared,
        )
        .await
    }

    /// Like [`Self::new`], with `second_gas_id`, when given, as a second gas
    /// coin of the same owner, which gas charging merges into the first.
    async fn new_with_second_gas_coin(
        account: Object,
        transfer_id: ObjectId,
        gas_id: ObjectId,
        second_gas_id: Option<ObjectId>,
        recipient: Address,
        gas_payer: GasPayer<'_>,
        shared: Option<Object>,
    ) -> Self {
        let account_id = account.id();
        let account_address: Address = account_id.into();
        let sender = match gas_payer {
            GasPayer::Account | GasPayer::Sponsor(_) => account_address,
            GasPayer::AccountAsSponsorOf((sender, _)) => *sender,
        };
        let gas_owner = match gas_payer {
            GasPayer::Account | GasPayer::AccountAsSponsorOf(_) => account_address,
            GasPayer::Sponsor((sponsor, _)) => *sponsor,
        };
        let shared_id = shared.as_ref().map(|shared| shared.id());
        let mut objects = vec![
            account,
            Object::with_id_owner_for_testing(transfer_id, sender),
            Object::with_id_owner_for_testing(gas_id, gas_owner),
        ];
        objects.extend(second_gas_id.map(|id| Object::with_id_owner_for_testing(id, gas_owner)));
        objects.extend(shared);
        let authority = TestAuthorityBuilder::new()
            .with_starting_objects(&objects)
            .build()
            .await;
        let epoch_store = authority.epoch_store_for_testing();
        let rgp = authority.reference_gas_price_for_testing().unwrap();

        let transfer_ref = authority.get_object(&transfer_id).unwrap().object_ref();
        let gas_refs = std::iter::once(gas_id)
            .chain(second_gas_id)
            .map(|id| authority.get_object(&id).unwrap().object_ref())
            .collect();

        let mut builder = ProgrammableTransactionBuilder::new();
        builder.transfer_object(recipient, transfer_ref).unwrap();
        if let Some(shared_id) = shared_id {
            builder
                .obj(CallArg::Shared(SharedObjectReference::new(
                    shared_id,
                    OBJECT_START_VERSION,
                    true,
                )))
                .unwrap();
        }
        let tx = Transaction::new_programmable_allow_sponsor(
            sender,
            gas_refs,
            builder.finish(),
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10,
            rgp,
            gas_owner,
        );
        let authenticator = MoveAuthenticatorV1::new(
            vec![],
            vec![],
            SharedObjectReference::new(account_id, OBJECT_START_VERSION, false),
        );
        let authenticator =
            UserSignature::MoveAuthenticator(MoveAuthenticator::from(authenticator));
        let tx = match gas_payer {
            GasPayer::Account => to_sender_signed_transaction_with_optional_sponsor(
                tx,
                authenticator,
                None::<&AccountPrivateKey>,
            ),
            GasPayer::Sponsor((_, sponsor_key)) => {
                to_sender_signed_transaction_with_optional_sponsor(
                    tx,
                    authenticator,
                    Some(sponsor_key),
                )
            }
            GasPayer::AccountAsSponsorOf((_, sender_key)) => {
                let sender_signature = TransactionEnvelope::signature_from_signer(
                    tx.clone(),
                    Intent::iota_transaction(),
                    sender_key,
                );
                TransactionEnvelope::from_user_sig_data(
                    tx,
                    vec![sender_signature.into(), authenticator],
                )
            }
        };
        let verified = epoch_store.verify_transaction(tx).unwrap();
        let executable =
            VerifiedExecutableTransaction::new_from_checkpoint(verified, epoch_store.epoch(), 1);

        Self {
            authority,
            account_id,
            transfer_id,
            gas_id,
            shared_id,
            shared_version: OBJECT_START_VERSION,
            sender,
            executable,
        }
    }

    /// Executes the transfer on the authority, skipping the consensus handler.
    fn execute(&self) -> IotaResult<(TransactionEffects, Option<ExecutionError>)> {
        self.execute_with_attestation(AttestationSource::Unattested)
    }

    /// Like [`Self::execute`], with `attestation` as what consensus delivered
    /// with the transfer.
    fn execute_with_attestation(
        &self,
        attestation: AttestationSource,
    ) -> IotaResult<(TransactionEffects, Option<ExecutionError>)> {
        // Shared inputs, the account included, need the versions consensus
        // would have assigned them.
        let assigned_versions = std::iter::once(VersionAssignment::new(
            self.account_id,
            OBJECT_START_VERSION,
        ))
        .chain(
            self.shared_id
                .map(|id| VersionAssignment::new(id, self.shared_version)),
        )
        .collect();
        let env = ExecutionEnv::new()
            .with_assigned_versions(assigned_versions)
            .with_attestation(attestation);

        // With the bookkeeping on, an execution belongs to a commit the
        // consensus handler assigned; here the test assigns it.
        let epoch_store = self.authority.epoch_store_for_testing();
        if epoch_store.pcool_bookkeeping_enabled() {
            epoch_store.assign_commit_to_transactions(1, vec![self.executable.key()]);
        }
        self.authority
            .try_execute_immediately(&self.executable, env, &epoch_store)
    }
}

/// Turns the P-COOL flow off, as on Mainnet and Testnet, for authorities built
/// while the returned guard lives.
fn disable_pcool_flow() -> OverrideGuard {
    ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_pcool_flow_for_testing(false);
        config
    })
}

/// Without the P-COOL flow, as on Mainnet and Testnet, a sender's account that
/// cannot be resolved fails the transaction, with gas charged to the sponsor.
#[tokio::test]
async fn unresolved_authenticator_account_fails_with_effects() {
    let _guard = disable_pcool_flow();
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let sponsor: (Address, AccountPrivateKey) = get_key_pair();
    let setup = UnresolvedAccountSetup::new(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        recipient,
        GasPayer::Sponsor(&sponsor),
        None,
    )
    .await;

    let (effects, execution_error) = setup.execute().unwrap();

    // The execution engine wraps the status in `MoveAuthentication`, as it
    // does any other authenticator failure; the status inside names the
    // account that failed.
    let expected = ExecutionErrorKind::MoveAuthentication {
        error: Box::new(ExecutionErrorKind::AuthenticatorFunctionNotFound {
            object_id: setup.account_id,
        }),
    };
    assert_eq!(
        effects.status(),
        &ExecutionStatus::Failure {
            error: expected.clone(),
            command: None,
        },
        "the failure must happen before any command runs",
    );
    assert_eq!(
        execution_error
            .expect("execution must report the failure")
            .kind(),
        &expected
    );
    assert!(
        effects.gas_cost_summary().gas_used() > 0,
        "the failed transaction must be charged gas"
    );
    assert!(
        effects.created().is_empty(),
        "a failed transaction must not create objects"
    );
    assert_eq!(
        effects.gas_object().owner(),
        &Owner::Address(sponsor.0),
        "the sponsor must be the one charged"
    );
    let transfer = setup.authority.get_object(&setup.transfer_id).unwrap();
    assert_eq!(
        transfer.owner,
        Owner::Address(setup.sender),
        "the transfer must not have run"
    );
    // Without the P-COOL flow, a failed transaction charges gas as usual: the
    // gas coin is charged and the other owned inputs move to their next
    // versions.
    assert!(
        effects
            .old_object_metadata()
            .iter()
            .any(|old| old.reference().object_id == setup.transfer_id),
        "the account's owned input must move to its next version"
    );
}

/// Two validators write the same effects for the same failing transaction.
#[tokio::test]
async fn unresolved_authenticator_account_effects_are_the_same_on_every_validator() {
    let account = Object::shared_for_testing();
    let (transfer_id, gas_id) = (ObjectId::random(), ObjectId::random());
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let sponsor: (Address, AccountPrivateKey) = get_key_pair();
    let first = UnresolvedAccountSetup::new(
        account.clone(),
        transfer_id,
        gas_id,
        recipient,
        GasPayer::Sponsor(&sponsor),
        None,
    )
    .await;
    let second = UnresolvedAccountSetup::new(
        account,
        transfer_id,
        gas_id,
        recipient,
        GasPayer::Sponsor(&sponsor),
        None,
    )
    .await;
    assert_eq!(
        first.executable.digest(),
        second.executable.digest(),
        "both validators must execute the same transaction"
    );

    let (first_effects, _) = first.execute().unwrap();
    let (second_effects, _) = second.execute().unwrap();

    assert_eq!(
        first_effects.digest(),
        second_effects.digest(),
        "both validators must write the same failure effects"
    );
}

/// Without the P-COOL flow, as on Mainnet and Testnet, the gas payer's own
/// account that cannot be resolved fails the transaction too, with gas charged
/// to that account, as for any account whose authentication fails at
/// execution.
#[tokio::test]
async fn unresolved_gas_payer_account_fails_with_effects() {
    let _guard = disable_pcool_flow();
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let setup = UnresolvedAccountSetup::new(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        recipient,
        GasPayer::Account,
        None,
    )
    .await;

    let (effects, _) = setup.execute().unwrap();

    assert_eq!(
        effects.status(),
        &ExecutionStatus::Failure {
            error: ExecutionErrorKind::MoveAuthentication {
                error: Box::new(ExecutionErrorKind::AuthenticatorFunctionNotFound {
                    object_id: setup.account_id,
                }),
            },
            command: None,
        },
    );
    assert!(
        effects.gas_cost_summary().gas_used() > 0,
        "the failed transaction must be charged gas"
    );
    assert_eq!(
        effects.gas_object().owner(),
        &Owner::Address(setup.sender),
        "the account must be the one charged"
    );
}

/// The status of a transaction whose account `account_id` has no authenticator
/// function.
fn authenticator_function_not_found(account_id: ObjectId) -> ExecutionStatus {
    ExecutionStatus::Failure {
        error: ExecutionErrorKind::MoveAuthentication {
            error: Box::new(ExecutionErrorKind::AuthenticatorFunctionNotFound {
                object_id: account_id,
            }),
        },
        command: None,
    }
}

/// Asserts that `effects` create, delete and wrap no object, other than
/// deleting `merged_gas_coins`, the gas coins merged into the first one when a
/// gas owner that authorized the transaction pays.
pub(crate) fn assert_no_object_created_deleted_or_wrapped(
    effects: &TransactionEffects,
    merged_gas_coins: &[ObjectId],
) {
    assert!(effects.created().is_empty(), "{:?}", effects.created());
    assert!(effects.wrapped().is_empty(), "{:?}", effects.wrapped());
    assert!(effects.unwrapped().is_empty(), "{:?}", effects.unwrapped());
    assert!(
        effects.unwrapped_then_deleted().is_empty(),
        "{:?}",
        effects.unwrapped_then_deleted()
    );
    let mut deleted: Vec<ObjectId> = effects
        .deleted()
        .iter()
        .map(|reference| reference.object_id)
        .collect();
    deleted.sort();
    let mut expected = merged_gas_coins.to_vec();
    expected.sort();
    assert_eq!(deleted, expected, "only merged gas coins may be deleted");
}

/// Asserts that `after` is the object `before` moved to `version`, with its
/// owner and contents unchanged.
pub(crate) fn assert_moved_unchanged(before: &Object, after: &Object, version: Version) {
    let contents = |object: &Object| object.data.as_opt_struct().unwrap().contents().to_vec();
    assert_eq!(after.version(), version, "{} must move", before.id());
    assert_eq!(
        (after.owner, contents(after)),
        (before.owner, contents(before)),
        "{} must keep its owner and contents",
        before.id()
    );
}

/// With the P-COOL flow, a gas owner whose account cannot be
/// resolved did not authorize the transaction, so nobody is charged. Owned
/// inputs, the gas coin included, move to their next versions with their
/// contents unchanged, so the account can use them again. A mutable shared
/// input moves to the version consensus assigned, with its contents unchanged.
#[tokio::test]
async fn unresolved_gas_payer_account_is_not_charged_with_the_pcool_flow() {
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let setup = UnresolvedAccountSetup::new(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        recipient,
        GasPayer::Account,
        Some(Object::shared_for_testing()),
    )
    .await;
    let shared_id = setup.shared_id.unwrap();
    let object = |id: &ObjectId| setup.authority.get_object(id).unwrap();
    let (gas_before, transfer_before, shared_before) = (
        object(&setup.gas_id),
        object(&setup.transfer_id),
        object(&shared_id),
    );

    let (effects, _) = setup.execute().unwrap();

    assert_eq!(
        effects.status(),
        &authenticator_function_not_found(setup.account_id)
    );
    assert_eq!(
        effects.gas_cost_summary(),
        &GasCostSummary::default(),
        "nobody may be charged"
    );
    assert_no_object_created_deleted_or_wrapped(&effects, &[]);
    assert_eq!(
        effects.as_v1().gas_object(),
        Some(OwnedObjectReference::new(
            object(&setup.gas_id).object_ref(),
            Owner::Address(setup.sender),
        )),
        "the effects must name the gas coin at its next version as the gas object"
    );
    let mut changed: Vec<ObjectId> = effects
        .old_object_metadata()
        .iter()
        .map(|old| old.reference().object_id)
        .collect();
    changed.sort();
    let mut inputs = vec![setup.gas_id, setup.transfer_id, shared_id];
    inputs.sort();
    assert_eq!(changed, inputs, "every mutable input must move");
    let version = effects.lamport_version();
    assert_moved_unchanged(&gas_before, &object(&setup.gas_id), version);
    assert_moved_unchanged(&transfer_before, &object(&setup.transfer_id), version);
    assert_moved_unchanged(&shared_before, &object(&shared_id), version);
    assert_eq!(
        [setup.gas_id, setup.transfer_id, shared_id].map(|id| object(&id).storage_rebate),
        [gas_before, transfer_before, shared_before].map(|before| before.storage_rebate),
        "storage rebates must not change without a charge"
    );
}

/// An attested transaction whose gas owner's account cannot be resolved
/// refutes its attestor. No authenticator runs and nobody is charged, and the
/// record still carries one gas rounding step, so it counts towards the
/// attestor's cut-off.
#[tokio::test]
async fn unresolved_gas_payer_account_refutes_the_attestation_with_one_step() {
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let setup = UnresolvedAccountSetup::new(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        recipient,
        GasPayer::Account,
        None,
    )
    .await;
    let epoch_store = setup.authority.epoch_store_for_testing();
    // The attestor records the account at the version execution reads, so the
    // failure reproduces there and the judge re-runs nothing.
    let attestation = Attestation::Authority {
        payload: AttestationData::V1 {
            computation_units: TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10,
            shared_object_versions: vec![(
                SharedInputIndex::AuthenticatorAccount { authenticator: 0 },
                OBJECT_START_VERSION,
            )],
        },
        authority_index: 0,
    };

    let (effects, _) = setup
        .execute_with_attestation(AttestationSource::Attestation {
            attestation,
            sequenced_at: ExecutionIndices::default(),
        })
        .unwrap();

    assert_eq!(
        effects.status(),
        &authenticator_function_not_found(setup.account_id)
    );
    assert_eq!(
        effects.gas_cost_summary(),
        &GasCostSummary::default(),
        "nobody may be charged"
    );
    let record = setup
        .authority
        .get_transaction_cache_reader()
        .multi_get_attestation_records_in_epoch(
            epoch_store.epoch(),
            &[*effects.transaction_digest()],
        )
        .pop()
        .expect("one result per digest");
    assert_eq!(
        record,
        Some(AttestationRecord {
            attestor: 0,
            verdict: AttestationVerdict::Refuted {
                units: epoch_store.protocol_config().gas_rounding_step(),
            },
        })
    );
}

/// A transaction whose gas owner did not authorize it and whose shared input
/// was cancelled for congestion charges nobody either. The cancelled object is
/// recorded as cancelled and the gas coin stays usable at its next version.
#[tokio::test]
async fn unauthorized_transaction_with_a_cancelled_shared_input_is_not_charged() {
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let mut setup = UnresolvedAccountSetup::new(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        recipient,
        GasPayer::Account,
        Some(Object::shared_for_testing()),
    )
    .await;
    setup.shared_version = Version::new_congested_with_suggested_gas_price(1_000).unwrap();
    let shared_id = setup.shared_id.unwrap();
    let gas_before = setup.authority.get_object(&setup.gas_id).unwrap();

    let (effects, _) = setup.execute().unwrap();

    assert!(effects.status().is_failure(), "{:?}", effects.status());
    assert_eq!(
        effects.gas_cost_summary(),
        &GasCostSummary::default(),
        "nobody may be charged"
    );
    assert_no_object_created_deleted_or_wrapped(&effects, &[]);
    assert!(
        effects
            .unchanged_shared_objects()
            .iter()
            .any(|(id, kind)| *id == shared_id
                && matches!(kind, UnchangedSharedKind::Canceled { .. })),
        "{:?}",
        effects.unchanged_shared_objects()
    );
    let gas_after = setup.authority.get_object(&setup.gas_id).unwrap();
    assert_moved_unchanged(&gas_before, &gas_after, effects.lamport_version());
    setup
        .authority
        .get_object_cache_reader()
        .try_check_owned_objects_are_live(&[gas_after.object_ref()])
        .expect("the gas coin must stay usable");
}

/// An account that pays with two gas coins but did not authorize the
/// transaction keeps both: nothing is merged, so no coin is deleted, and each
/// moves to its next version with its balance unchanged. The effects name the
/// first coin as the gas object.
#[tokio::test]
async fn unauthorized_transaction_merges_no_gas_coin() {
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let second_gas_id = ObjectId::random();
    let setup = UnresolvedAccountSetup::new_with_second_gas_coin(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        Some(second_gas_id),
        recipient,
        GasPayer::Account,
        None,
    )
    .await;
    let object = |id: &ObjectId| setup.authority.get_object(id).unwrap();
    let coins_before = [object(&setup.gas_id), object(&second_gas_id)];

    let (effects, _) = setup.execute().unwrap();

    assert_eq!(
        effects.gas_cost_summary(),
        &GasCostSummary::default(),
        "nobody may be charged"
    );
    assert_no_object_created_deleted_or_wrapped(&effects, &[]);
    let coins_after = [object(&setup.gas_id), object(&second_gas_id)];
    for (before, after) in coins_before.iter().zip(&coins_after) {
        assert_moved_unchanged(before, after, effects.lamport_version());
    }
    assert_eq!(
        effects.as_v1().gas_object(),
        Some(OwnedObjectReference::new(
            coins_after[0].object_ref(),
            Owner::Address(setup.sender),
        )),
        "the effects must name the first gas coin as the gas object"
    );
    assert!(
        effects
            .mutated_excluding_gas()
            .iter()
            .any(|mutated| mutated.reference() == &coins_after[1].object_ref()),
        "the second gas coin must be mutated as an ordinary input: {:?}",
        effects.mutated_excluding_gas()
    );
    setup
        .authority
        .get_object_cache_reader()
        .try_check_owned_objects_are_live(&coins_after.map(|coin| coin.object_ref()))
        .expect("both gas coins must stay usable");
}

/// A signing sponsor that pays with two gas coins for a sender account that
/// cannot be resolved is charged, which merges its second coin into the
/// first. That is the only object the failed transaction deletes; the
/// account's owned input moves to its next version with its contents
/// unchanged.
#[tokio::test]
async fn paying_sponsor_loses_only_its_merged_gas_coin() {
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let sponsor: (Address, AccountPrivateKey) = get_key_pair();
    let second_gas_id = ObjectId::random();
    let setup = UnresolvedAccountSetup::new_with_second_gas_coin(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        Some(second_gas_id),
        recipient,
        GasPayer::Sponsor(&sponsor),
        None,
    )
    .await;
    let transfer_before = setup.authority.get_object(&setup.transfer_id).unwrap();

    let (effects, _) = setup.execute().unwrap();

    assert!(
        effects.gas_cost_summary().gas_used() > 0,
        "the sponsor that signed must be charged"
    );
    assert_no_object_created_deleted_or_wrapped(&effects, &[second_gas_id]);
    let mut changed: Vec<ObjectId> = effects
        .old_object_metadata()
        .iter()
        .map(|old| old.reference().object_id)
        .collect();
    changed.sort();
    let mut inputs = vec![setup.gas_id, second_gas_id, setup.transfer_id];
    inputs.sort();
    assert_eq!(changed, inputs, "every owned input must move");
    assert_moved_unchanged(
        &transfer_before,
        &setup.authority.get_object(&setup.transfer_id).unwrap(),
        effects.lamport_version(),
    );
}

/// Two validators write the same effects for a transaction that charges
/// nobody.
#[tokio::test]
async fn effects_without_a_gas_charge_are_the_same_on_every_validator() {
    let (account, shared) = (Object::shared_for_testing(), Object::shared_for_testing());
    let (transfer_id, gas_id) = (ObjectId::random(), ObjectId::random());
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let first = UnresolvedAccountSetup::new(
        account.clone(),
        transfer_id,
        gas_id,
        recipient,
        GasPayer::Account,
        Some(shared.clone()),
    )
    .await;
    let second = UnresolvedAccountSetup::new(
        account,
        transfer_id,
        gas_id,
        recipient,
        GasPayer::Account,
        Some(shared),
    )
    .await;

    let (first_effects, _) = first.execute().unwrap();
    let (second_effects, _) = second.execute().unwrap();

    assert_eq!(first_effects.gas_cost_summary(), &GasCostSummary::default());
    assert_eq!(
        first_effects.digest(),
        second_effects.digest(),
        "both validators must write the same effects"
    );
}

/// With the P-COOL flow, a sponsor that signed the transaction
/// authorized paying for it, so it is still charged when the sender's account
/// cannot be resolved.
#[tokio::test]
async fn signing_sponsor_is_charged_with_the_pcool_flow() {
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let sponsor: (Address, AccountPrivateKey) = get_key_pair();
    let setup = UnresolvedAccountSetup::new(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        recipient,
        GasPayer::Sponsor(&sponsor),
        None,
    )
    .await;

    let (effects, execution_error) = setup.execute().unwrap();

    let expected = authenticator_function_not_found(setup.account_id);
    assert_eq!(effects.status(), &expected);
    assert_eq!(
        ExecutionStatus::Failure {
            error: execution_error
                .expect("execution must report the failure")
                .kind()
                .clone(),
            command: None,
        },
        expected
    );
    assert!(
        effects.gas_cost_summary().gas_used() > 0,
        "the sponsor that signed must be charged"
    );
    assert!(
        effects.created().is_empty(),
        "a failed transaction must not create objects"
    );
    assert_eq!(effects.gas_object().owner(), &Owner::Address(sponsor.0));
}

/// With the P-COOL flow, a signing sponsor pays for a sender
/// account that cannot be resolved, but the account authorized nothing, so its
/// owned inputs move to their next versions with their contents unchanged and
/// stay usable.
#[tokio::test]
async fn unresolved_sender_accounts_owned_inputs_stay_usable_when_a_sponsor_pays() {
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let sponsor: (Address, AccountPrivateKey) = get_key_pair();
    let setup = UnresolvedAccountSetup::new(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        recipient,
        GasPayer::Sponsor(&sponsor),
        None,
    )
    .await;
    let transfer_before = setup.authority.get_object(&setup.transfer_id).unwrap();

    let (effects, _) = setup.execute().unwrap();

    assert!(
        effects.gas_cost_summary().gas_used() > 0,
        "the sponsor that signed must be charged"
    );
    let transfer_after = setup.authority.get_object(&setup.transfer_id).unwrap();
    assert_moved_unchanged(&transfer_before, &transfer_after, effects.lamport_version());
    setup
        .authority
        .get_object_cache_reader()
        .try_check_owned_objects_are_live(&[transfer_after.object_ref()])
        .expect("the account's owned input must stay usable");
}

/// With the P-COOL flow, the gas owner decides who pays, not the
/// sender: an account sponsoring a sender that signs is not charged when the
/// account cannot be resolved.
#[tokio::test]
async fn unresolved_sponsoring_account_is_not_charged_with_the_pcool_flow() {
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
    let sender: (Address, AccountPrivateKey) = get_key_pair();
    let setup = UnresolvedAccountSetup::new(
        Object::shared_for_testing(),
        ObjectId::random(),
        ObjectId::random(),
        recipient,
        GasPayer::AccountAsSponsorOf(&sender),
        None,
    )
    .await;
    let gas_before = setup.authority.get_object(&setup.gas_id).unwrap();

    let (effects, _) = setup.execute().unwrap();

    assert_eq!(
        effects.status(),
        &authenticator_function_not_found(setup.account_id)
    );
    assert_eq!(
        effects.gas_cost_summary(),
        &GasCostSummary::default(),
        "nobody may be charged"
    );
    assert_moved_unchanged(
        &gas_before,
        &setup.authority.get_object(&setup.gas_id).unwrap(),
        effects.lamport_version(),
    );
    assert_eq!(
        setup
            .authority
            .get_object(&setup.transfer_id)
            .unwrap()
            .owner,
        Owner::Address(setup.sender),
        "the transfer must not have run"
    );
}

/// A plain transfer, signed with a key, and the authority that executes it.
/// The tests give it to the executor directly, with Move authenticators that
/// failed to resolve, so that the effects can only come from that failure.
struct UnresolvedAuthenticatorTransfer {
    authority: Arc<AuthorityState>,
    sender: Address,
    transfer_id: ObjectId,
    gas_id: ObjectId,
    executable: VerifiedExecutableTransaction,
}

/// The inputs that one executor call consumes.
struct ExecutorInputs {
    gas_data: GasPayment,
    gas_status: IotaGasStatus,
    checked_input_objects: CheckedInputObjects,
    kind: TransactionKind,
    signer: Address,
    auth_context_data: AuthContextData,
}

impl UnresolvedAuthenticatorTransfer {
    async fn new() -> Self {
        let (sender, sender_key): (Address, AccountPrivateKey) = get_key_pair();
        let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();
        let transfer_id = ObjectId::random();
        let gas_id = ObjectId::random();
        let objects = vec![
            Object::with_id_owner_for_testing(transfer_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ];
        let authority = TestAuthorityBuilder::new()
            .with_starting_objects(&objects)
            .build()
            .await;
        let epoch_store = authority.epoch_store_for_testing();
        let rgp = authority.reference_gas_price_for_testing().unwrap();

        let transfer_ref = authority.get_object(&transfer_id).unwrap().object_ref();
        let gas_ref = authority.get_object(&gas_id).unwrap().object_ref();
        let tx = Transaction::new_transfer(
            recipient,
            transfer_ref,
            sender,
            gas_ref,
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10,
            rgp,
        );
        let tx = to_sender_signed_transaction(tx, &sender_key);
        let verified = epoch_store.verify_transaction(tx).unwrap();
        let executable =
            VerifiedExecutableTransaction::new_from_checkpoint(verified, epoch_store.epoch(), 1);

        Self {
            authority,
            sender,
            transfer_id,
            gas_id,
            executable,
        }
    }

    /// The error the authenticators failed to resolve with.
    fn resolution_failure() -> ExecutionErrorKind {
        ExecutionErrorKind::FunctionNotFound
    }

    /// The failure the executor reports for [`Self::resolution_failure`].
    fn reported_failure() -> ExecutionErrorKind {
        ExecutionErrorKind::MoveAuthentication {
            error: Box::new(Self::resolution_failure()),
        }
    }

    fn authenticators() -> MoveAuthenticatorsForExecution {
        MoveAuthenticatorsForExecution::ResolutionFailed {
            error: ExecutionError::new(Self::resolution_failure(), None),
            accounts: vec![],
            gas_owner: None,
        }
    }

    /// Reads and checks the transaction's inputs as execution does.
    fn inputs(&self, epoch_store: &Arc<AuthorityPerEpochStore>) -> ExecutorInputs {
        let tx_guard = epoch_store.acquire_tx_guard(&self.executable).unwrap();
        let (input_objects, _) = self
            .authority
            .read_objects_for_execution(
                tx_guard.as_lock_guard(),
                &self.executable,
                ExecutionEnv::new().assigned_versions,
                epoch_store,
            )
            .unwrap();
        tx_guard.release();
        let (gas_status, checked_input_objects) = iota_transaction_checks::check_certificate_input(
            &self.executable,
            input_objects,
            epoch_store.protocol_config(),
            self.authority.reference_gas_price_for_testing().unwrap(),
        )
        .unwrap();
        let (kind, signer, gas_data) = self.executable.data().transaction().execution_parts();

        let (sender_auth_digest, sponsor_auth_digest) =
            self.executable.data().compute_auth_digests().unwrap();
        let auth_context_data = AuthContextData {
            transaction_data_bytes: bcs::to_bytes(self.executable.data().transaction()).unwrap(),
            sender_auth_digest,
            sponsor_auth_digest,
            sender_authenticator_function_ref: None,
            sponsor_authenticator_function_ref: None,
        };

        ExecutorInputs {
            gas_data,
            gas_status,
            checked_input_objects,
            kind,
            signer,
            auth_context_data,
        }
    }

    /// Runs the authenticators and the body in one executor call.
    fn execute(
        &self,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> AuthenticateThenExecuteOutput<()> {
        let ExecutorInputs {
            gas_data,
            gas_status,
            checked_input_objects,
            kind,
            signer,
            auth_context_data,
        } = self.inputs(epoch_store);

        epoch_store
            .executor()
            .authenticate_then_execute_transaction_to_effects(
                self.authority.get_backing_store().as_ref(),
                epoch_store.protocol_config(),
                self.authority.metrics.limits_metrics.clone(),
                false,
                &HashSet::new(),
                epoch_store.get_chain_identifier(),
                &epoch_store.epoch(),
                epoch_store
                    .epoch_start_config()
                    .epoch_data()
                    .epoch_start_timestamp(),
                gas_data,
                gas_status,
                Self::authenticators(),
                checked_input_objects,
                None,
                kind,
                signer,
                *self.executable.digest(),
                auth_context_data,
                &mut None,
            )
    }

    /// Runs the authenticators only, the first of the executor's two steps.
    fn authenticate<'a>(
        &'a self,
        epoch_store: &'a Arc<AuthorityPerEpochStore>,
    ) -> Box<dyn AuthenticatedTransaction + 'a> {
        let ExecutorInputs {
            gas_data,
            gas_status,
            checked_input_objects,
            kind,
            signer,
            auth_context_data,
        } = self.inputs(epoch_store);

        epoch_store.executor().authenticate_transaction(
            self.authority.get_backing_store().as_ref(),
            epoch_store.protocol_config(),
            self.authority.metrics.limits_metrics.clone(),
            false,
            epoch_store.get_chain_identifier(),
            &epoch_store.epoch(),
            epoch_store
                .epoch_start_config()
                .epoch_data()
                .epoch_start_timestamp(),
            gas_data,
            gas_status,
            Self::authenticators(),
            checked_input_objects,
            kind,
            signer,
            *self.executable.digest(),
            auth_context_data,
            &mut None,
        )
    }
}

/// Given a resolution failure, a plain transfer transaction skips its
/// commands and is still charged gas. Nothing else is wrong with the transfer
/// transaction, so the failure effects can only come from that failure, which
/// the executor reports like any authenticator failure.
#[tokio::test]
async fn pre_execution_failure_skips_execution_and_charges_gas() {
    let transfer = UnresolvedAuthenticatorTransfer::new().await;
    let epoch_store = transfer.authority.epoch_store_for_testing();
    let sender = transfer.sender;

    let expected = UnresolvedAuthenticatorTransfer::reported_failure();
    let (inner_store, _, effects, _, result, _) = transfer.execute(&epoch_store);

    assert_eq!(
        effects.status(),
        &ExecutionStatus::Failure {
            error: expected.clone(),
            command: None,
        },
        "the failure must happen before any command runs"
    );
    assert_eq!(
        result
            .expect_err("execution must report the failure")
            .kind(),
        &expected
    );
    assert!(
        effects.gas_cost_summary().gas_used() > 0,
        "the failed transaction must be charged gas"
    );
    assert!(
        effects.created().is_empty(),
        "a failed transaction must not create objects"
    );
    for mutated in effects.mutated() {
        assert_eq!(
            mutated.owner(),
            &Owner::Address(sender),
            "the transfer must not have run"
        );
    }
    let mut written: Vec<ObjectId> = inner_store.written.keys().copied().collect();
    written.sort();
    let mut inputs = vec![transfer.gas_id, transfer.transfer_id];
    inputs.sort();
    assert_eq!(
        written, inputs,
        "a failed transaction rewrites exactly its mutable inputs"
    );
    for object in inner_store.written.values() {
        assert_eq!(
            object.owner,
            Owner::Address(sender),
            "the transfer must not have run"
        );
    }

    let bytes = bcs::to_bytes(&effects).unwrap();
    assert_eq!(
        bcs::from_bytes::<TransactionEffects>(&bytes).expect("failure effects must decode"),
        effects,
        "failure effects must decode to what was encoded"
    );
}

/// The executor's two steps, the authenticators and then the body, produce
/// what the call that runs both produces. The first step already reports a
/// failed authentication, before the body runs.
#[tokio::test]
async fn authentication_and_body_in_two_steps_give_the_effects_of_one_call() {
    let transfer = UnresolvedAuthenticatorTransfer::new().await;
    let epoch_store = transfer.authority.epoch_store_for_testing();
    let expected = UnresolvedAuthenticatorTransfer::reported_failure();

    let (_, _, effects, _, result, authentication_error) = transfer.execute(&epoch_store);

    let authenticated = transfer.authenticate(&epoch_store);
    assert_eq!(
        authenticated
            .authentication_result()
            .expect_err("the first step must report the failure")
            .kind(),
        &expected
    );
    let (_, _, two_step_effects, _, two_step_result, two_step_authentication_error) =
        authenticated.execute_to_effects(&HashSet::new(), None, &mut None);
    assert_eq!(two_step_effects, effects);
    assert_eq!(
        two_step_result
            .expect_err("the second step must report the failure")
            .kind(),
        result.expect_err("the call must report the failure").kind()
    );
    assert_eq!(two_step_authentication_error, authentication_error);
}

/// The authenticator a test Move account from the `move_authenticator` test
/// package runs.
#[derive(Clone, Copy)]
enum TestAuthenticator {
    Passes,
    /// Passes after a loop, so that it costs several gas units.
    PassesAfterLoop,
    /// Aborts with code 1.
    Fails,
    /// Aborts with code 2.
    FailsOther,
}

impl TestAuthenticator {
    fn function_name(self) -> &'static str {
        match self {
            Self::Passes => "authenticate_pass",
            Self::PassesAfterLoop => "authenticate_pass_after_loop",
            Self::Fails => "authenticate_fail",
            Self::FailsOther => "authenticate_fail_other",
        }
    }
}

/// The sender or sponsor of a [`MoveAccountSponsorSetup`].
#[derive(Clone, Copy)]
enum TestAccount {
    /// A Move account running this authenticator.
    Account(TestAuthenticator),
    /// A shared object that is not an account, so it cannot be resolved.
    Unresolvable,
}

/// Where the sponsor's Move authenticator is among the transaction's
/// signatures.
#[derive(Clone, Copy)]
enum SponsorSignature {
    First,
    Second,
}

/// An authority with the `move_authenticator` test package published. Every
/// execution is assigned to a commit of its own when the bookkeeping is on, as
/// the consensus handler would.
struct TestChain {
    authority: Arc<AuthorityState>,
    next_commit: Cell<u64>,
    package_id: ObjectId,
    publisher: (Address, AccountPrivateKey),
    publisher_gas_id: ObjectId,
}

impl TestChain {
    async fn new(publisher: (Address, AccountPrivateKey), publisher_gas_id: ObjectId) -> Self {
        let authority = TestAuthorityBuilder::new()
            .with_starting_objects(&[Object::with_id_owner_for_testing(
                publisher_gas_id,
                publisher.0,
            )])
            .build()
            .await;
        let mut chain = Self {
            authority,
            next_commit: Cell::new(1),
            package_id: ObjectId::ZERO,
            publisher,
            publisher_gas_id,
        };
        chain.package_id = chain.publish("move_authenticator");
        chain
    }

    /// Publishes the test package in `src/unit_tests/data/{name}` from the
    /// publisher, and returns its id.
    fn publish(&self, name: &str) -> ObjectId {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push("src/unit_tests/data");
        path.push(name);
        let package = BuildConfig::new_for_testing().build(&path).unwrap();
        let mut builder = ProgrammableTransactionBuilder::new();
        let upgrade_cap = builder.publish_upgradeable(
            package.get_package_bytes(false),
            package.get_dependency_storage_package_ids(),
        );
        builder.transfer_arg(self.publisher.0, upgrade_cap);
        let effects = self.execute_publisher_call(builder.finish(), TEST_ONLY_GAS_UNIT_FOR_PUBLISH);
        effects
            .created()
            .into_iter()
            .map(|created| created.reference().object_id)
            .find(|id| self.authority.get_object(id).unwrap().is_package())
            .expect("the publish must create the package")
    }

    fn reference_gas_price(&self) -> u64 {
        self.authority.reference_gas_price_for_testing().unwrap()
    }

    /// Adds `account`, and returns its id and initial shared version.
    fn add_account(&self, account: TestAccount) -> (ObjectId, Version) {
        match account {
            TestAccount::Account(authenticator) => self.create_account(authenticator),
            TestAccount::Unresolvable => {
                let object = Object::shared_for_testing();
                let id = object.id();
                self.authority.insert_genesis_object(object);
                (id, OBJECT_START_VERSION)
            }
        }
    }

    /// Creates a shared test account running `authenticator`, and returns its
    /// id and initial shared version.
    fn create_account(&self, authenticator: TestAuthenticator) -> (ObjectId, Version) {
        let metadata_ref = self
            .authority
            .get_object(&move_package::derive_package_metadata_id(self.package_id))
            .unwrap()
            .object_ref();
        let account_type =
            TypeTag::from_str(&format!("{}::test_account::TestAccount", self.package_id)).unwrap();
        let mut builder = ProgrammableTransactionBuilder::new();
        let arguments = vec![
            builder
                .obj(CallArg::ImmutableOrOwned(metadata_ref))
                .unwrap(),
            builder.pure("test_account").unwrap(),
            builder.pure(authenticator.function_name()).unwrap(),
        ];
        let function_ref = builder.programmable_move_call(
            IOTA_FRAMEWORK_PACKAGE_ID,
            Identifier::from_static("authenticator_function"),
            Identifier::from_static("create_auth_function_ref_v1"),
            vec![account_type],
            arguments,
        );
        builder.programmable_move_call(
            self.package_id,
            Identifier::from_static("test_account"),
            Identifier::from_static("create"),
            vec![],
            vec![function_ref],
        );
        let effects =
            self.execute_publisher_call(builder.finish(), TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10);
        effects
            .created()
            .into_iter()
            .find_map(|created| match created.owner() {
                Owner::Shared(initial_shared_version) => {
                    Some((created.reference().object_id, *initial_shared_version))
                }
                _ => None,
            })
            .expect("the call must create a shared account")
    }

    /// Executes a programmable transaction sent and paid for by the publisher,
    /// with a budget of `gas_units`, which must succeed.
    fn execute_publisher_call(
        &self,
        pt: ProgrammableTransaction,
        gas_units: u64,
    ) -> TransactionEffects {
        let (publisher, publisher_key) = &self.publisher;
        let rgp = self.reference_gas_price();
        let gas_ref = self
            .authority
            .get_object(&self.publisher_gas_id)
            .unwrap()
            .object_ref();
        let tx = Transaction::new_programmable(*publisher, vec![gas_ref], pt, rgp * gas_units, rgp);
        let effects = self.execute(
            TransactionEnvelope::from(to_sender_signed_transaction(tx, publisher_key)),
            ExecutionEnv::new(),
        );
        assert!(effects.status().is_success(), "{:?}", effects.status());
        effects
    }

    /// Executes `tx` on the authority, skipping the consensus handler.
    fn execute(&self, tx: TransactionEnvelope, env: ExecutionEnv) -> TransactionEffects {
        self.execute_with_error(tx, env).0
    }

    /// Like [`Self::execute`], and returns the execution error, if any, next to
    /// the effects.
    fn execute_with_error(
        &self,
        tx: TransactionEnvelope,
        env: ExecutionEnv,
    ) -> (TransactionEffects, Option<ExecutionError>) {
        let epoch_store = self.authority.epoch_store_for_testing();
        let verified = epoch_store.verify_transaction(tx).unwrap();
        let executable =
            VerifiedExecutableTransaction::new_from_checkpoint(verified, epoch_store.epoch(), 1);
        self.assign_next_commit(&epoch_store, &executable);
        self.authority
            .try_execute_immediately(&executable, env, &epoch_store)
            .unwrap()
    }

    /// Assigns `executable` to a commit of its own when the bookkeeping is on,
    /// as the consensus handler would.
    fn assign_next_commit(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        executable: &VerifiedExecutableTransaction,
    ) {
        if epoch_store.pcool_bookkeeping_enabled() {
            let commit = self.next_commit.get();
            self.next_commit.set(commit + 1);
            epoch_store.assign_commit_to_transactions(commit, vec![executable.key()]);
        }
    }

    /// Creates a shared `generic_account::GenericAccount` of the package
    /// `package_id`, authenticated by its generic `authenticate`, and returns
    /// its id and initial shared version.
    fn create_generic_account(&self, package_id: ObjectId) -> (ObjectId, Version) {
        let metadata_ref = self
            .authority
            .get_object(&move_package::derive_package_metadata_id(package_id))
            .unwrap()
            .object_ref();
        let account_type =
            TypeTag::from_str(&format!("{package_id}::generic_account::GenericAccount")).unwrap();
        let mut builder = ProgrammableTransactionBuilder::new();
        let arguments = vec![
            builder
                .obj(CallArg::ImmutableOrOwned(metadata_ref))
                .unwrap(),
            builder.pure("generic_account").unwrap(),
            builder.pure("authenticate").unwrap(),
        ];
        let function_ref = builder.programmable_move_call(
            IOTA_FRAMEWORK_PACKAGE_ID,
            Identifier::from_static("authenticator_function"),
            Identifier::from_static("create_auth_function_ref_v1"),
            vec![account_type],
            arguments,
        );
        builder.programmable_move_call(
            package_id,
            Identifier::from_static("generic_account"),
            Identifier::from_static("create"),
            vec![],
            vec![function_ref],
        );
        let effects =
            self.execute_publisher_call(builder.finish(), TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10);
        effects
            .created()
            .into_iter()
            .find_map(|created| match created.owner() {
                Owner::Shared(initial_shared_version) => {
                    Some((created.reference().object_id, *initial_shared_version))
                }
                _ => None,
            })
            .expect("the call must create a shared account")
    }
}

/// The fixed inputs of a [`MoveAccountSponsorSetup`], so two authorities can
/// build the same transaction.
struct MoveAccountSponsorInputs {
    publisher: (Address, AccountPrivateKey),
    publisher_gas_id: ObjectId,
    transfer_id: ObjectId,
    gas_id: ObjectId,
    recipient: Address,
    /// The gas budget of the transfer; ten transfers' worth when not given.
    gas_budget: Option<u64>,
    /// When given, the transfer names a receiving reference, which no command
    /// uses, to an object of the sender at this version.
    receiving_version: Option<Version>,
}

impl MoveAccountSponsorInputs {
    fn random() -> Self {
        Self {
            publisher: get_key_pair(),
            publisher_gas_id: ObjectId::random(),
            transfer_id: ObjectId::random(),
            gas_id: ObjectId::random(),
            recipient: get_key_pair::<AccountPrivateKey>().0,
            gas_budget: None,
            receiving_version: None,
        }
    }
}

/// The input objects the executor's first step is given when it runs the Move
/// authenticators of a transfer without its body.
#[derive(Clone, Copy)]
enum FirstStepInputs {
    /// Those of the authenticators alone, as in admission and in the judge's
    /// re-run.
    Authenticators,
    /// Those of the authenticators and of the transaction, as in execution.
    AuthenticatorsAndTransaction,
    /// Those of the authenticators and an input that consensus cancelled
    /// because randomness is unavailable.
    AuthenticatorsAndCancelledInput,
}

/// A [`TestChain`] with a transfer from a sender authenticated by a Move
/// authenticator, sponsored by a Move account that pays the gas.
struct MoveAccountSponsorSetup {
    chain: TestChain,
    sender: Address,
    sponsor: Address,
    transfer_id: ObjectId,
    gas_id: ObjectId,
    transfer: TransactionEnvelope,
    /// The versions consensus assigns to the two accounts.
    assigned_versions: Vec<VersionAssignment>,
}

impl MoveAccountSponsorSetup {
    async fn new(
        inputs: &MoveAccountSponsorInputs,
        sender: TestAccount,
        sponsor: TestAccount,
        sponsor_signature: SponsorSignature,
    ) -> Self {
        let chain = TestChain::new(
            (inputs.publisher.0, inputs.publisher.1.clone()),
            inputs.publisher_gas_id,
        )
        .await;
        let (sender_account_id, sender_version) = chain.add_account(sender);
        let (sponsor_account_id, sponsor_version) = chain.add_account(sponsor);
        let (sender_address, sponsor_address): (Address, Address) =
            (sender_account_id.into(), sponsor_account_id.into());
        chain.authority.insert_genesis_objects(&[
            Object::with_id_owner_for_testing(inputs.transfer_id, sender_address),
            Object::with_id_owner_for_testing(inputs.gas_id, sponsor_address),
        ]);
        let receiving_id = inputs.receiving_version.map(|version| {
            let id = ObjectId::random();
            chain
                .authority
                .insert_genesis_object(Object::with_id_owner_version_for_testing(
                    id,
                    version,
                    Owner::Address(sender_address),
                ));
            id
        });

        let latest = |id: &ObjectId| chain.authority.get_object(id).unwrap().object_ref();
        let rgp = chain.reference_gas_price();
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .transfer_object(inputs.recipient, latest(&inputs.transfer_id))
            .unwrap();
        if let Some(receiving_id) = receiving_id {
            builder
                .input(CallArg::Receiving(latest(&receiving_id)))
                .unwrap();
        }
        let tx = Transaction::new_programmable_allow_sponsor(
            sender_address,
            vec![latest(&inputs.gas_id)],
            builder.finish(),
            inputs
                .gas_budget
                .unwrap_or(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10),
            rgp,
            sponsor_address,
        );
        let authenticator = |account_id: ObjectId, version: Version| {
            UserSignature::MoveAuthenticator(MoveAuthenticator::from(MoveAuthenticatorV1::new(
                vec![],
                vec![],
                SharedObjectReference::new(account_id, version, false),
            )))
        };
        let (sender_authenticator, sponsor_authenticator) = (
            authenticator(sender_account_id, sender_version),
            authenticator(sponsor_account_id, sponsor_version),
        );
        let signatures = match sponsor_signature {
            SponsorSignature::First => vec![sponsor_authenticator, sender_authenticator],
            SponsorSignature::Second => vec![sender_authenticator, sponsor_authenticator],
        };

        Self {
            chain,
            sender: sender_address,
            sponsor: sponsor_address,
            transfer_id: inputs.transfer_id,
            gas_id: inputs.gas_id,
            transfer: TransactionEnvelope::from_user_sig_data(tx, signatures),
            assigned_versions: vec![
                VersionAssignment::new(sender_account_id, sender_version),
                VersionAssignment::new(sponsor_account_id, sponsor_version),
            ],
        }
    }

    fn object(&self, id: &ObjectId) -> Object {
        self.chain.authority.get_object(id).unwrap()
    }

    /// Executes the sponsored transfer.
    fn execute(&self) -> TransactionEffects {
        self.execute_with_error().0
    }

    /// Like [`Self::execute`], and returns the execution error, if any, next to
    /// the effects.
    fn execute_with_error(&self) -> (TransactionEffects, Option<ExecutionError>) {
        self.chain.execute_with_error(
            self.transfer.clone(),
            ExecutionEnv::new().with_assigned_versions(self.assigned_versions.clone()),
        )
    }

    /// The gas the first `count` of the transfer's Move authenticators use, in
    /// whole gas units, when they run on their own in the order of execution,
    /// the gas owner's first: the fewest gas units they pass within. They run
    /// on the gas status of admission, so they must pass within
    /// `max_auth_gas`.
    fn authenticators_gas_units(&self, count: usize) -> u64 {
        let (gas_units, _, result) =
            self.authenticate_without_body(count, FirstStepInputs::Authenticators);

        result.expect("the authenticators must pass within max_auth_gas");
        gas_units
    }

    /// Runs the first `count` of the transfer's Move authenticators without
    /// its body, with the executor's first step given `inputs`, in the order
    /// of execution, the gas owner's first, on the gas status of admission.
    /// Returns the whole gas units they use, the gas status they were metered
    /// on and their result.
    fn authenticate_without_body(
        &self,
        count: usize,
        inputs: FirstStepInputs,
    ) -> (u64, IotaGasStatus, Result<(), ExecutionError>) {
        let authority = &self.chain.authority;
        let epoch_store = authority.epoch_store_for_testing();
        let transaction = epoch_store
            .verify_transaction(self.transfer.clone())
            .unwrap();
        let ValidationOutputs {
            move_authenticators,
            gas_status,
            tx_checked_input_objects,
            per_authenticator_checked_inputs,
        } = authority
            .run_validation_checks(
                &transaction,
                &epoch_store,
                &authority.config.transaction_deny_config,
                false,
            )
            .unwrap();
        let tx = transaction.data().transaction();
        let (kind, signer, gas_data) = tx.execution_parts();
        let gas_owner = gas_data.owner;
        let mut authenticators = move_authenticators
            .into_iter()
            .zip(per_authenticator_checked_inputs)
            .map(
                |(authenticator, (input_objects, function_ref))| MoveAuthenticatorForExecution {
                    authenticator: authenticator.to_owned(),
                    function_ref,
                    input_objects,
                },
            )
            .collect::<Vec<_>>();
        authenticators.sort_by_key(|resolved| resolved.authenticator.address() != gas_owner);
        let (sender_authenticator_function_ref, sponsor_authenticator_function_ref) =
            extract_auth_fun_refs(signer, gas_owner, |address| {
                authenticators
                    .iter()
                    .find(|resolved| resolved.authenticator.address() == address)
                    .map(|resolved| resolved.function_ref.authenticator_function_ref.clone())
            });
        authenticators.truncate(count);
        let (sender_auth_digest, sponsor_auth_digest) =
            transaction.data().compute_auth_digests().unwrap();
        let auth_context_data = AuthContextData {
            transaction_data_bytes: bcs::to_bytes(tx).unwrap(),
            sender_auth_digest,
            sponsor_auth_digest,
            sender_authenticator_function_ref,
            sponsor_authenticator_function_ref,
        };
        let cancelled_input_objects =
            CheckedInputObjects::new_with_checked_transaction_inputs(InputObjects::new(vec![
                ObjectReadResult::new(
                    InputObjectKind::SharedMoveObject {
                        id: ObjectId::RANDOMNESS_STATE,
                        initial_shared_version: OBJECT_START_VERSION,
                        mutable: false,
                    },
                    ObjectReadResultKind::CancelledTransactionObject(
                        Version::RANDOMNESS_UNAVAILABLE,
                    ),
                ),
            ]));
        let input_objects = authenticators
            .iter()
            .map(|resolved| &resolved.input_objects)
            .chain(match inputs {
                FirstStepInputs::Authenticators => None,
                FirstStepInputs::AuthenticatorsAndTransaction => Some(&tx_checked_input_objects),
                FirstStepInputs::AuthenticatorsAndCancelledInput => Some(&cancelled_input_objects),
            })
            .collect::<Vec<_>>();
        let aggregated_input_objects =
            iota_transaction_checks::aggregate_authenticator_input_objects(&input_objects).unwrap();
        // The gas left starts at a whole number of gas units and is rounded
        // down, so the units it loses are the gas used rounded up.
        let gas_left = gas_status.move_gas_status().remaining_gas();

        let backing_store = authority.get_backing_store();
        let (gas_status, result) = epoch_store
            .executor()
            .authenticate_transaction(
                backing_store.as_ref(),
                epoch_store.protocol_config(),
                authority.metrics.limits_metrics.clone(),
                false,
                epoch_store.get_chain_identifier(),
                &epoch_store.epoch(),
                epoch_store
                    .epoch_start_config()
                    .epoch_data()
                    .epoch_start_timestamp(),
                gas_data,
                gas_status,
                MoveAuthenticatorsForExecution::Resolved(authenticators),
                aggregated_input_objects,
                kind,
                signer,
                *transaction.digest(),
                auth_context_data,
                &mut None,
            )
            .into_authentication_result();

        let gas_units =
            u64::from(gas_left) - u64::from(gas_status.move_gas_status().remaining_gas());
        (gas_units, gas_status, result)
    }

    /// Runs the admission checks on the sponsored transfer, which run its
    /// authenticators on their own, and returns what they say failed.
    async fn failed_admission(&self) -> String {
        let authority = &self.chain.authority;
        let epoch_store = authority.epoch_store_for_testing();
        let verified = epoch_store
            .verify_transaction(self.transfer.clone())
            .unwrap();
        let error = authority
            .handle_transaction_validation_checks(
                &verified,
                &epoch_store,
                &authority.config.transaction_deny_config,
            )
            .await
            .expect_err("admission must refuse a transfer whose authenticators fail");
        let IotaError::MoveAuthenticatorExecutionFailure { error } = error else {
            panic!("expected a failed Move authentication, got {error:?}");
        };
        error
    }
}

/// Whether `status` is a failed Move authentication that aborted with `code`.
fn is_authentication_abort(status: &ExecutionStatus, code: u64) -> bool {
    matches!(
        status,
        ExecutionStatus::Failure {
            error: ExecutionErrorKind::MoveAuthentication { error },
            command: None,
        } if matches!(**error, ExecutionErrorKind::MoveAbort { code: abort_code, .. } if abort_code == code)
    )
}

/// With the P-COOL flow, a Move-account sponsor whose authenticator
/// passes pays for a sender whose authenticator fails, wherever its signature
/// is. Both orders charge the same and change the same objects.
#[tokio::test]
async fn move_account_sponsor_pays_wherever_its_signature_is() {
    let inputs = MoveAccountSponsorInputs::random();
    let mut effects = Vec::new();
    for position in [SponsorSignature::First, SponsorSignature::Second] {
        let setup = MoveAccountSponsorSetup::new(
            &inputs,
            TestAccount::Account(TestAuthenticator::Fails),
            TestAccount::Account(TestAuthenticator::Passes),
            position,
        )
        .await;
        let transfer_before = setup.object(&setup.transfer_id);

        let result = setup.execute();

        assert!(
            is_authentication_abort(result.status(), 1),
            "the sender's failure must be reported: {:?}",
            result.status()
        );
        assert!(
            result.gas_cost_summary().gas_used() > 0,
            "the sponsor must be charged"
        );
        assert_eq!(result.gas_object().owner(), &Owner::Address(setup.sponsor));
        assert_moved_unchanged(
            &transfer_before,
            &setup.object(&setup.transfer_id),
            result.lamport_version(),
        );
        effects.push(result);
    }
    // The read-only shared inputs, the two accounts, are listed in the order of
    // the signatures; who pays and what changes must not depend on it.
    let outcome = |effects: &TransactionEffects| {
        (
            effects.status().clone(),
            effects.gas_cost_summary().clone(),
            effects.gas_object(),
            effects.all_changed_objects(),
        )
    };
    assert_eq!(
        outcome(&effects[0]),
        outcome(&effects[1]),
        "the order of the signatures must not change who pays or what changes"
    );
}

/// With the P-COOL flow, a Move-account sponsor whose
/// authenticator passes pays even when the sender's account cannot be
/// resolved. The resolution failure is reported.
#[tokio::test]
async fn move_account_sponsor_pays_when_the_sender_account_cannot_be_resolved() {
    let setup = MoveAccountSponsorSetup::new(
        &MoveAccountSponsorInputs::random(),
        TestAccount::Unresolvable,
        TestAccount::Account(TestAuthenticator::Passes),
        SponsorSignature::Second,
    )
    .await;

    let effects = setup.execute();

    assert_eq!(
        effects.status(),
        &authenticator_function_not_found(setup.sender.into())
    );
    assert!(
        effects.gas_cost_summary().gas_used() > 0,
        "the sponsor must be charged"
    );
    assert_eq!(effects.gas_object().owner(), &Owner::Address(setup.sponsor));
    assert!(
        effects
            .old_object_metadata()
            .iter()
            .any(|old| old.reference().object_id == setup.transfer_id),
        "the sender's owned input must move"
    );
}

/// With the P-COOL flow, a Move-account sponsor whose
/// authenticator fails is not charged, and its failure is reported.
#[tokio::test]
async fn failing_move_account_sponsor_is_not_charged() {
    let setup = MoveAccountSponsorSetup::new(
        &MoveAccountSponsorInputs::random(),
        TestAccount::Account(TestAuthenticator::Passes),
        TestAccount::Account(TestAuthenticator::FailsOther),
        SponsorSignature::Second,
    )
    .await;
    let gas_before = setup.object(&setup.gas_id);

    let effects = setup.execute();

    assert!(
        is_authentication_abort(effects.status(), 2),
        "{:?}",
        effects.status()
    );
    assert_eq!(effects.gas_cost_summary(), &GasCostSummary::default());
    assert_moved_unchanged(
        &gas_before,
        &setup.object(&setup.gas_id),
        effects.lamport_version(),
    );
}

/// With the P-COOL flow, when both authenticators fail, the
/// sponsor's failure is reported, since it is the one that decides that nobody
/// pays, even when the sender's signature comes first.
#[tokio::test]
async fn failing_move_account_sponsor_failure_is_reported_when_both_fail() {
    let setup = MoveAccountSponsorSetup::new(
        &MoveAccountSponsorInputs::random(),
        TestAccount::Account(TestAuthenticator::Fails),
        TestAccount::Account(TestAuthenticator::FailsOther),
        SponsorSignature::Second,
    )
    .await;

    let effects = setup.execute();

    assert!(
        is_authentication_abort(effects.status(), 2),
        "the sponsor's failure must be reported: {:?}",
        effects.status()
    );
    assert_eq!(effects.gas_cost_summary(), &GasCostSummary::default());
}

/// The error of the sponsor's authenticator of [`passing_accounts_transfer`],
/// which runs first, running out of gas, with the transfer built from `inputs`,
/// its gas budget set to `gas_budget` and `max_auth_gas` to `max_auth_gas`. The
/// minimum gas budget is lifted, so the budget can be too small for the
/// authenticator. The sponsor did not authorize the transaction, so nobody
/// pays, and the budget need not cover the failure.
async fn authentication_out_of_gas(
    inputs: MoveAccountSponsorInputs,
    gas_budget: u64,
    max_auth_gas: u64,
) -> ExecutionError {
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
        config.set_base_tx_cost_fixed_for_testing(0);
        config.set_max_auth_gas_for_testing(max_auth_gas);
        config
    });
    let inputs = MoveAccountSponsorInputs {
        gas_budget: Some(gas_budget),
        ..inputs
    };
    let setup = MoveAccountSponsorSetup::new(
        &inputs,
        TestAccount::Account(TestAuthenticator::PassesAfterLoop),
        TestAccount::Account(TestAuthenticator::PassesAfterLoop),
        SponsorSignature::Second,
    )
    .await;

    let (effects, error) = setup.execute_with_error();

    assert_eq!(
        effects.status(),
        &ExecutionStatus::Failure {
            error: ExecutionErrorKind::MoveAuthentication {
                error: Box::new(ExecutionErrorKind::InsufficientGas),
            },
            command: None,
        }
    );
    assert_eq!(effects.gas_cost_summary(), &GasCostSummary::default());
    error.expect("the failed authentication must be reported")
}

/// A gas budget that buys exactly `max_auth_gas`, as the minimum budget does
/// at a gas price of 1000 on devnet, gives the authenticators no more than a
/// larger one would. So the error of authenticators that run out of it names
/// `max_auth_gas`.
#[tokio::test]
async fn authenticators_out_of_a_budget_that_buys_max_auth_gas_name_it_in_the_error() {
    let inputs = MoveAccountSponsorInputs::random();
    let (sponsor, rgp) = smallest_max_auth_gas(&inputs, 1).await;
    // One gas unit less than the sponsor's authenticator needs.
    let max_auth_gas = sponsor - rgp;
    assert!(max_auth_gas >= rgp, "the budget must buy a gas unit");

    let error = authentication_out_of_gas(inputs, max_auth_gas, max_auth_gas).await;

    let source = error
        .source()
        .as_ref()
        .expect("the error must say what ran out")
        .to_string();
    assert!(
        source.contains(&format!("max_auth_gas ({max_auth_gas})")),
        "{source}"
    );
}

/// A gas budget that buys less than `max_auth_gas` is what the authenticators
/// run out of, and a larger one would give them more. So the error does not
/// name `max_auth_gas`.
#[tokio::test]
async fn authenticators_out_of_a_budget_below_max_auth_gas_do_not_name_it() {
    let inputs = MoveAccountSponsorInputs::random();
    let (sponsor, rgp) = smallest_max_auth_gas(&inputs, 1).await;
    // One gas unit less than the sponsor's authenticator needs, and
    // `max_auth_gas` enough for it.
    let gas_budget = sponsor - rgp;
    assert!(gas_budget >= rgp, "the budget must buy a gas unit");

    let error = authentication_out_of_gas(inputs, gas_budget, sponsor).await;

    let source = error
        .source()
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    assert!(!source.contains("max_auth_gas"), "{source}");
}

/// At execution the Move authenticators get at most `max_auth_gas`. When they
/// run out of it, the status is that of a gas budget that is too low, so the
/// error names `max_auth_gas`.
#[tokio::test]
async fn authenticators_out_of_max_auth_gas_name_it_in_the_error() {
    // Less than a gas unit costs at the reference gas price.
    const MAX_AUTH_GAS: u64 = 1;
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_max_auth_gas_for_testing(MAX_AUTH_GAS);
        config
    });
    let setup = MoveAccountSponsorSetup::new(
        &MoveAccountSponsorInputs::random(),
        TestAccount::Account(TestAuthenticator::Passes),
        TestAccount::Account(TestAuthenticator::Passes),
        SponsorSignature::Second,
    )
    .await;
    assert!(setup.chain.reference_gas_price() > MAX_AUTH_GAS);

    let (effects, error) = setup.execute_with_error();

    assert_eq!(
        effects.status(),
        &ExecutionStatus::Failure {
            error: ExecutionErrorKind::MoveAuthentication {
                error: Box::new(ExecutionErrorKind::InsufficientGas),
            },
            command: None,
        }
    );
    let error = error.expect("the failed authentication must be reported");
    let source = error
        .source()
        .as_ref()
        .expect("the error must say what ran out")
        .to_string();
    assert!(
        source.contains(&format!("max_auth_gas ({MAX_AUTH_GAS})")),
        "{source}"
    );
}

/// Executes the transfer of a [`MoveAccountSponsorSetup`] built from `inputs`,
/// with two accounts whose authenticators pass after a loop, `max_auth_gas` set to
/// `max_auth_gas` and computation not rounded, and returns its effects, its
/// error and the sponsor.
async fn passing_accounts_transfer(
    inputs: &MoveAccountSponsorInputs,
    max_auth_gas: u64,
) -> (TransactionEffects, Option<ExecutionError>, Address) {
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
        config.set_max_auth_gas_for_testing(max_auth_gas);
        config.set_gas_rounding_step_for_testing(1);
        config
    });
    let setup = MoveAccountSponsorSetup::new(
        inputs,
        TestAccount::Account(TestAuthenticator::PassesAfterLoop),
        TestAccount::Account(TestAuthenticator::PassesAfterLoop),
        SponsorSignature::Second,
    )
    .await;
    let (effects, error) = setup.execute_with_error();

    (effects, error, setup.sponsor)
}

/// The smallest `max_auth_gas` that the first `count` authenticators of
/// [`passing_accounts_transfer`] built from `inputs` pass within, the sponsor's
/// first, next to the reference gas price, of which it is a whole number of gas
/// units.
async fn smallest_max_auth_gas(inputs: &MoveAccountSponsorInputs, count: usize) -> (u64, u64) {
    let setup = MoveAccountSponsorSetup::new(
        inputs,
        TestAccount::Account(TestAuthenticator::PassesAfterLoop),
        TestAccount::Account(TestAuthenticator::PassesAfterLoop),
        SponsorSignature::Second,
    )
    .await;
    let rgp = setup.chain.reference_gas_price();

    (setup.authenticators_gas_units(count) * rgp, rgp)
}

/// The sender and the sponsor, the gas owner, share `max_auth_gas`: when each
/// fits in it but not both, the sponsor's authenticator, which runs first,
/// passes, and the sender's runs out of what is left. The sponsor authorized
/// the transaction, so it pays for the whole of `max_auth_gas`, and the same
/// whatever the gas budget.
#[tokio::test]
async fn sponsor_pays_max_auth_gas_when_the_sender_runs_out_of_the_rest() {
    let inputs = MoveAccountSponsorInputs::random();
    let (both, rgp) = smallest_max_auth_gas(&inputs, 2).await;
    // Each authenticator alone fits in one gas unit less than both need, as
    // the second one costs at least as much as the first.
    assert!(both >= 2 * rgp, "each authenticator must cost a gas unit");
    let max_auth_gas = both - rgp;

    let (effects, error, sponsor) = passing_accounts_transfer(&inputs, max_auth_gas).await;

    assert_eq!(
        effects.status(),
        &ExecutionStatus::Failure {
            error: ExecutionErrorKind::MoveAuthentication {
                error: Box::new(ExecutionErrorKind::InsufficientGas),
            },
            command: None,
        }
    );
    let source = error
        .expect("the failed authentication must be reported")
        .source()
        .as_ref()
        .expect("the error must say what ran out")
        .to_string();
    assert!(
        source.contains(&format!("max_auth_gas ({max_auth_gas})")),
        "{source}"
    );
    assert_eq!(effects.gas_object().owner(), &Owner::Address(sponsor));
    assert!(
        effects.gas_cost_summary().computation_cost >= max_auth_gas,
        "the sponsor must pay for the whole of max_auth_gas: {:?}",
        effects.gas_cost_summary()
    );
    // With twice the gas budget, the authenticators still get only
    // `max_auth_gas`, so the sponsor pays the same.
    let larger_budget = MoveAccountSponsorInputs {
        gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 20),
        ..inputs
    };
    let (larger_budget_effects, ..) = passing_accounts_transfer(&larger_budget, max_auth_gas).await;
    assert_eq!(larger_budget_effects.status(), effects.status());
    assert_eq!(
        larger_budget_effects.gas_cost_summary(),
        effects.gas_cost_summary()
    );
}

/// When the authenticators pass within `max_auth_gas`, the limit changes
/// nothing: the transaction body gets the gas budget minus what the
/// authenticators used, as without the limit, and the effects are the same.
#[tokio::test]
async fn authenticators_within_max_auth_gas_leave_the_effects_unchanged() {
    let inputs = MoveAccountSponsorInputs::random();
    let (both, rgp) = smallest_max_auth_gas(&inputs, 2).await;

    // A limit as large as the gas budget limits nothing.
    let gas_budget = rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10;
    let (limited, ..) = passing_accounts_transfer(&inputs, both).await;
    let (unlimited, ..) = passing_accounts_transfer(&inputs, gas_budget).await;

    assert!(limited.status().is_success(), "{:?}", limited.status());
    assert_eq!(limited.status(), unlimited.status());
    assert_eq!(limited.gas_cost_summary(), unlimited.gas_cost_summary());
    assert!(
        limited.gas_cost_summary().computation_cost > both,
        "the transaction body must have run after the authenticators"
    );
}

/// The Move authenticators share one gas limit, so on their own, as in
/// admission and in the judge's re-run, they run in the order execution runs
/// them: with the P-COOL flow the sponsor's first. When both fail, its
/// failure is the one reported, even when the sender's signature comes first.
#[tokio::test]
async fn authenticators_on_their_own_run_in_the_order_of_execution() {
    let setup = MoveAccountSponsorSetup::new(
        &MoveAccountSponsorInputs::random(),
        TestAccount::Account(TestAuthenticator::Fails),
        TestAccount::Account(TestAuthenticator::FailsOther),
        SponsorSignature::Second,
    )
    .await;

    let failure = setup.failed_admission().await;

    assert!(
        failure.contains("sub status 2"),
        "the sponsor's failure must be reported: {failure}"
    );
}

/// The P-COOL flow alone, without validator attestation, is enough for
/// admission to run the sponsor's authenticator first and report its failure
/// when both fail.
#[tokio::test]
async fn authenticators_on_their_own_run_in_the_order_of_execution_without_attestation() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_validator_attestation_for_testing(false);
        config
    });
    let setup = MoveAccountSponsorSetup::new(
        &MoveAccountSponsorInputs::random(),
        TestAccount::Account(TestAuthenticator::Fails),
        TestAccount::Account(TestAuthenticator::FailsOther),
        SponsorSignature::Second,
    )
    .await;
    let epoch_store = setup.chain.authority.epoch_store_for_testing();
    assert!(epoch_store.protocol_config().enable_pcool_flow());
    assert!(!epoch_store.protocol_config().enable_validator_attestation());

    let failure = setup.failed_admission().await;

    assert!(
        failure.contains("sub status 2"),
        "the sponsor's failure must be reported: {failure}"
    );
}

/// A transfer of two Move accounts, both of whose authenticators cost several
/// gas units and the sender's as `sender` says, naming a receiving reference
/// at [`RECEIVING_VERSION`].
async fn transfer_with_receiving_reference(sender: TestAuthenticator) -> MoveAccountSponsorSetup {
    let inputs = MoveAccountSponsorInputs {
        receiving_version: Some(RECEIVING_VERSION),
        ..MoveAccountSponsorInputs::random()
    };

    MoveAccountSponsorSetup::new(
        &inputs,
        TestAccount::Account(sender),
        TestAccount::Account(TestAuthenticator::PassesAfterLoop),
        SponsorSignature::Second,
    )
    .await
}

/// A version above that of every object a [`TestChain`] holds.
const RECEIVING_VERSION: Version = Version::from_u64(1_000_000);

/// The Move authenticators use the same gas and give the same result whether
/// the executor's first step is given their inputs alone, as in admission and
/// in the judge's re-run, or the transaction's inputs too, as in execution:
/// only the transaction body reads the transaction's inputs and its receiving
/// references.
#[tokio::test]
async fn authenticators_do_not_depend_on_the_inputs_of_the_transaction_body() {
    for (sender, passes) in [
        (TestAuthenticator::PassesAfterLoop, true),
        (TestAuthenticator::Fails, false),
    ] {
        let setup = transfer_with_receiving_reference(sender).await;

        let (units, gas_status, result) =
            setup.authenticate_without_body(2, FirstStepInputs::Authenticators);
        let (units_as_in_execution, gas_status_as_in_execution, result_as_in_execution) =
            setup.authenticate_without_body(2, FirstStepInputs::AuthenticatorsAndTransaction);

        assert_eq!(result.is_ok(), passes, "{result:?}");
        assert!(units > 0, "the authenticators must use gas");
        assert_eq!(units, units_as_in_execution);
        assert_eq!(gas_status.gas_used(), gas_status_as_in_execution.gas_used());
        assert_eq!(
            result.map_err(|error| error.kind().clone()),
            result_as_in_execution.map_err(|error| error.kind().clone())
        );
    }
}

/// When the executor's first step is given a cancelled input, the Move
/// authenticators do not run, also without the transaction body: the result
/// is the cancellation, not reported as a failed authentication, and no gas
/// is used.
#[tokio::test]
async fn authenticators_on_their_own_do_not_run_on_a_cancelled_input() {
    let setup = MoveAccountSponsorSetup::new(
        &MoveAccountSponsorInputs::random(),
        TestAccount::Account(TestAuthenticator::PassesAfterLoop),
        TestAccount::Account(TestAuthenticator::PassesAfterLoop),
        SponsorSignature::Second,
    )
    .await;

    let (units, gas_status, result) =
        setup.authenticate_without_body(2, FirstStepInputs::AuthenticatorsAndCancelledInput);

    assert_eq!(
        result
            .expect_err("a cancelled transaction must fail")
            .kind(),
        &ExecutionErrorKind::ExecutionCanceledDueToRandomnessUnavailable
    );
    assert_eq!(units, 0);
    assert_eq!(gas_status.gas_used(), 0);
}

/// The effects of a transaction write its objects at one version above its
/// inputs and its receiving references. The transaction body alone reads the
/// receiving references, and they count for that version whether the Move
/// authenticators pass, and the body runs, or fail.
#[tokio::test]
async fn effects_are_above_the_receiving_references_whether_authentication_passes_or_fails() {
    for (sender, passes) in [
        (TestAuthenticator::PassesAfterLoop, true),
        (TestAuthenticator::Fails, false),
    ] {
        let setup = transfer_with_receiving_reference(sender).await;

        let effects = setup.execute();

        assert_eq!(
            effects.status().is_success(),
            passes,
            "{:?}",
            effects.status()
        );
        assert_eq!(effects.lamport_version(), RECEIVING_VERSION.next().unwrap());
    }
}

/// Without the P-COOL flow, as on Mainnet and Testnet, authenticators keep
/// running in signature order, the first failure is reported, and the sponsor
/// pays.
#[tokio::test]
async fn move_account_sponsor_order_is_unchanged_without_the_pcool_flow() {
    let _guard = disable_pcool_flow();
    let setup = MoveAccountSponsorSetup::new(
        &MoveAccountSponsorInputs::random(),
        TestAccount::Account(TestAuthenticator::Fails),
        TestAccount::Account(TestAuthenticator::FailsOther),
        SponsorSignature::Second,
    )
    .await;

    let effects = setup.execute();

    assert!(
        is_authentication_abort(effects.status(), 1),
        "the sender's failure must be reported: {:?}",
        effects.status()
    );
    assert!(
        effects.gas_cost_summary().gas_used() > 0,
        "the sponsor must be charged"
    );
    assert!(
        effects
            .old_object_metadata()
            .iter()
            .any(|old| old.reference().object_id == setup.transfer_id),
        "every owned input must be rewritten without the P-COOL flow"
    );
}

/// With the P-COOL flow, when neither account can be resolved, the
/// sponsor's resolution failure is reported, since it is the one that decides
/// that nobody pays, even when the sender's signature comes first.
#[tokio::test]
async fn unresolvable_sponsor_failure_is_reported_when_both_cannot_be_resolved() {
    let setup = MoveAccountSponsorSetup::new(
        &MoveAccountSponsorInputs::random(),
        TestAccount::Unresolvable,
        TestAccount::Unresolvable,
        SponsorSignature::Second,
    )
    .await;

    let effects = setup.execute();

    assert_eq!(
        effects.status(),
        &authenticator_function_not_found(setup.sponsor.into())
    );
    assert_eq!(effects.gas_cost_summary(), &GasCostSummary::default());
}

/// A [`TestChain`] with the `move_authenticator_generic` test package
/// published, and a shared account that the package's generic `authenticate`
/// authenticates. Built twice from the same inputs, it gives two validators
/// with the same history, since every transaction is the same on both.
struct GenericAuthenticatorValidator {
    chain: TestChain,
    account_id: ObjectId,
    account_version: Version,
}

impl GenericAuthenticatorValidator {
    async fn new(publisher: &(Address, AccountPrivateKey), publisher_gas_id: ObjectId) -> Self {
        let chain = TestChain::new((publisher.0, publisher.1.clone()), publisher_gas_id).await;
        let package_id = chain.publish("move_authenticator_generic");
        let (account_id, account_version) = chain.create_generic_account(package_id);
        Self {
            chain,
            account_id,
            account_version,
        }
    }

    /// An environment that assigns the account the version consensus would
    /// assign it.
    fn account_env(&self) -> ExecutionEnv {
        ExecutionEnv::new().with_assigned_versions(vec![VersionAssignment::new(
            self.account_id,
            self.account_version,
        )])
    }

    /// Executes `tx`, sent by the account, with the account at the version
    /// consensus would assign it, skipping the consensus handler.
    fn execute_as_account(&self, tx: TransactionEnvelope) -> TransactionEffects {
        self.chain.execute(tx, self.account_env())
    }

    /// Hands `tx`, sent by the account, to the authority's execution
    /// scheduler with the account at the version consensus would assign it,
    /// and returns its digest. Unlike [`Self::execute_as_account`], the
    /// transaction runs only once the scheduler finds all its inputs.
    fn enqueue_as_account(&self, tx: TransactionEnvelope) -> TransactionDigest {
        let authority = &self.chain.authority;
        let epoch_store = authority.epoch_store_for_testing();
        let verified = epoch_store.verify_transaction(tx).unwrap();
        let executable =
            VerifiedExecutableTransaction::new_from_checkpoint(verified, epoch_store.epoch(), 1);
        self.chain.assign_next_commit(&epoch_store, &executable);
        let digest = *executable.digest();
        authority.execution_scheduler().enqueue(
            vec![(Schedulable::Transaction(executable), self.account_env())],
            &epoch_store,
        );
        digest
    }

    /// Adds objects with the ids `ids`, owned by the account.
    fn add_account_objects(&self, ids: &[ObjectId]) {
        let account = self.account_id.into();
        let objects = ids
            .iter()
            .map(|id| Object::with_id_owner_for_testing(*id, account))
            .collect::<Vec<_>>();
        self.chain.authority.insert_genesis_objects(&objects);
    }

    /// A transfer of the object `transfer_id` to `recipient`, sent by the
    /// account and paid from its coin `gas_id`, whose authenticator passes
    /// `type_arg` to the account's generic `authenticate`.
    fn account_transfer(
        &self,
        gas_id: ObjectId,
        transfer_id: ObjectId,
        recipient: Address,
        type_arg: TypeTag,
    ) -> TransactionEnvelope {
        let authority = &self.chain.authority;
        let rgp = self.chain.reference_gas_price();
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .transfer_object(
                recipient,
                authority.get_object(&transfer_id).unwrap().object_ref(),
            )
            .unwrap();
        let tx = Transaction::new_programmable(
            self.account_id.into(),
            vec![authority.get_object(&gas_id).unwrap().object_ref()],
            builder.finish(),
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10,
            rgp,
        );
        let authenticator = MoveAuthenticatorV1::new(
            vec![],
            vec![type_arg],
            SharedObjectReference::new(self.account_id, self.account_version, false),
        );
        to_sender_signed_transaction_with_optional_sponsor(
            tx,
            UserSignature::MoveAuthenticator(MoveAuthenticator::from(authenticator)),
            None::<&AccountPrivateKey>,
        )
    }

    /// The effects of the transaction `digest`, if the authority executes it
    /// within `wait`.
    async fn effects_within(
        &self,
        digest: TransactionDigest,
        wait: Duration,
    ) -> Option<TransactionEffects> {
        let effects = tokio::time::timeout(
            wait,
            self.chain
                .authority
                .get_transaction_cache_reader()
                .try_notify_read_executed_effects("", &[digest]),
        )
        .await
        .ok()?;
        effects.unwrap().pop()
    }
}

/// Execution loads the packages a Move authenticator's type arguments name
/// from the package store as it is at that moment. Two validators that execute
/// the same transaction, with the same inputs at the same versions, must still
/// produce the same effects, whether or not they have executed the publish of
/// such a package yet: the package is an input of the authenticator, so a
/// validator that has not executed the publish waits for it.
#[tokio::test]
async fn authenticator_type_argument_package_does_not_change_the_effects() {
    let publisher: (Address, AccountPrivateKey) = get_key_pair();
    let publisher_gas_id = ObjectId::random();
    let gas_id = ObjectId::random();
    let transfer_id = ObjectId::random();
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();

    // Two validators with the same history up to the account's creation.
    let ahead = GenericAuthenticatorValidator::new(&publisher, publisher_gas_id).await;
    let behind = GenericAuthenticatorValidator::new(&publisher, publisher_gas_id).await;
    assert_eq!(
        (ahead.account_id, ahead.account_version),
        (behind.account_id, behind.account_version)
    );
    for validator in [&ahead, &behind] {
        validator.add_account_objects(&[gas_id, transfer_id]);
    }

    // A package published shortly before the transaction, which only the
    // validator ahead has executed when it runs the transaction.
    let late_package = ahead.chain.publish("object_basics");
    let late_type = TypeTag::from_str(&format!("{late_package}::object_basics::Object")).unwrap();

    let tx = ahead.account_transfer(gas_id, transfer_id, recipient, late_type.clone());
    assert_eq!(
        tx.digest(),
        behind
            .account_transfer(gas_id, transfer_id, recipient, late_type)
            .digest()
    );

    let effects_ahead = ahead.execute_as_account(tx.clone());
    assert!(
        effects_ahead.status().is_success(),
        "{:?}",
        effects_ahead.status()
    );

    // The validator behind gets the transaction before it has executed the
    // publish, so it must hold the transaction instead of running it.
    let digest = behind.enqueue_as_account(tx);
    assert!(
        behind
            .effects_within(digest, Duration::from_secs(1))
            .await
            .is_none(),
        "the validator behind executed the transaction before the publish of {late_package}"
    );

    // Once it executes the same publish, it runs the transaction.
    assert_eq!(behind.chain.publish("object_basics"), late_package);
    let effects_behind = behind
        .effects_within(digest, Duration::from_secs(20))
        .await
        .expect("the validator behind must execute the transaction once it has the package");
    assert_eq!(
        (effects_ahead.status(), effects_ahead.digest()),
        (effects_behind.status(), effects_behind.digest()),
        "the same transaction at the same input versions must have the same effects on a \
         validator that has executed the publish of {late_package} and on one that has not"
    );
}

/// What [`run_type_arg_transfers`] observed on one validator.
struct TypeArgTransfers {
    /// The effects of a transfer whose authenticator names a type of a package
    /// published just before.
    with_package_type: TransactionEffects,
    /// The effects of a transfer whose authenticator names only system types.
    with_system_type: TransactionEffects,
    /// The digest of the package's publish.
    publish_digest: TransactionDigest,
    /// The internal gas units charged for reading the package as an input.
    package_read_internal_units: u64,
    /// The gas price of both transfers.
    gas_price: u64,
}

/// Builds a validator with `move_authenticator_type_arg_packages_as_inputs`
/// set to `type_arg_packages_as_inputs` and computation not rounded, and runs
/// on it two transfers by a
/// generic account: one whose authenticator names a type of the
/// `object_basics` package, published just before, and one whose
/// authenticator names only system types. The same arguments give the same
/// transactions whatever the flag.
async fn run_type_arg_transfers(
    type_arg_packages_as_inputs: bool,
    publisher: &(Address, AccountPrivateKey),
    publisher_gas_id: ObjectId,
    [
        package_gas_id,
        system_gas_id,
        package_transfer_id,
        system_transfer_id,
    ]: [ObjectId; 4],
    recipient: Address,
) -> TypeArgTransfers {
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
        config.set_move_authenticator_type_arg_packages_as_inputs_for_testing(
            type_arg_packages_as_inputs,
        );
        config.set_gas_rounding_step_for_testing(1);
        config
    });
    let validator = GenericAuthenticatorValidator::new(publisher, publisher_gas_id).await;
    validator.add_account_objects(&[
        package_gas_id,
        system_gas_id,
        package_transfer_id,
        system_transfer_id,
    ]);
    let package_id = validator.chain.publish("object_basics");
    let package = validator.chain.authority.get_object(&package_id).unwrap();
    let protocol_config = validator
        .chain
        .authority
        .epoch_store_for_testing()
        .protocol_config()
        .clone();

    let with_package_type = validator.execute_as_account(validator.account_transfer(
        package_gas_id,
        package_transfer_id,
        recipient,
        TypeTag::from_str(&format!("{package_id}::object_basics::Object")).unwrap(),
    ));
    let with_system_type = validator.execute_as_account(validator.account_transfer(
        system_gas_id,
        system_transfer_id,
        recipient,
        TypeTag::from_str("0x2::coin::Coin<0x2::iota::IOTA>").unwrap(),
    ));
    for effects in [&with_package_type, &with_system_type] {
        assert!(effects.status().is_success(), "{:?}", effects.status());
    }
    TypeArgTransfers {
        with_package_type,
        with_system_type,
        publish_digest: package.previous_transaction,
        package_read_internal_units: package.object_size_for_gas_metering() as u64
            * protocol_config.obj_access_cost_read_per_byte(),
        gas_price: validator.chain.reference_gas_price(),
    }
}

/// With `move_authenticator_type_arg_packages_as_inputs` off, the packages a
/// Move authenticator's type arguments name are not inputs: the effects do not
/// depend on their publish, and their bytes are not charged. This keeps the
/// effects of transactions executed before the flag. With the flag on, the
/// effects depend on the publish, and the package's bytes are charged as an
/// input read, unless it is a system package.
#[tokio::test]
async fn authenticator_type_arg_packages_change_the_effects_only_with_the_flag_on() {
    let publisher: (Address, AccountPrivateKey) = get_key_pair();
    let publisher_gas_id = ObjectId::random();
    let object_ids = std::array::from_fn(|_| ObjectId::random());
    let (recipient, _): (Address, AccountPrivateKey) = get_key_pair();

    let off =
        run_type_arg_transfers(false, &publisher, publisher_gas_id, object_ids, recipient).await;
    let on =
        run_type_arg_transfers(true, &publisher, publisher_gas_id, object_ids, recipient).await;
    assert_eq!(
        (
            off.with_package_type.transaction_digest(),
            off.with_system_type.transaction_digest(),
            off.publish_digest,
        ),
        (
            on.with_package_type.transaction_digest(),
            on.with_system_type.transaction_digest(),
            on.publish_digest,
        ),
        "both validators must run the same transactions"
    );

    assert!(
        !off.with_package_type
            .dependencies()
            .contains(&off.publish_digest)
    );
    assert!(
        on.with_package_type
            .dependencies()
            .contains(&on.publish_digest)
    );

    // Reads are charged in internal gas units, a thousand to a gas unit, so
    // the package's read adds its internal units divided by a thousand, give or
    // take one for rounding down.
    let (off_gas, on_gas) = (
        off.with_package_type.gas_cost_summary(),
        on.with_package_type.gas_cost_summary(),
    );
    assert_eq!(
        (off_gas.storage_cost, off_gas.storage_rebate),
        (on_gas.storage_cost, on_gas.storage_rebate)
    );
    let extra_units = (on_gas.computation_cost - off_gas.computation_cost) / on.gas_price;
    let package_read_units = on.package_read_internal_units / 1000;
    assert!(
        package_read_units > 0 && extra_units.abs_diff(package_read_units) <= 1,
        "the flag must add the package's read, {package_read_units} units, to the \
         computation, which grew by {extra_units} units"
    );

    assert_eq!(
        off.with_system_type.gas_cost_summary(),
        on.with_system_type.gas_cost_summary(),
        "a system package must not be charged"
    );
}
