// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The authority's attestation work: producing the attestation on the submit
//! path, the post-consensus checks of an attested transaction, and the record
//! of an attested transaction's execution.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{
    MoveAuthenticator, ObjectId, ObjectReference, SenderSignedTransaction, Transaction,
    TransactionEffects, Version,
};
use iota_types::{
    account_abstraction::authenticator_function::{
        MoveAuthenticatorForExecution, MoveAuthenticatorsForExecution, extract_auth_fun_refs,
    },
    attestation::{
        self, AttestationData, AttestationRecord, AttestationTotals, AttestationVerdict,
        SharedInputIndex,
    },
    auth_context::AuthContextData,
    base_types::AuthorityName,
    deny_rule_governance::DenyRuleConfig,
    effects::TransactionEffectsAPI,
    error::{ExecutionError, IotaResult, UserInputError},
    gas::IotaGasStatus,
    move_authenticator::MoveAuthenticatorExt,
    transaction::{
        CheckedInputObjects, InputObjects, ObjectReadResult, ReceivingObjects, TransactionAPI,
        VerifiedTransaction,
    },
};

use crate::{
    authority::{
        AuthorityState, ValidationOutputs,
        attestation_verdict::{AuthenticationFailureBlame, ExecutionOutcome},
        authority_per_epoch_store::{AuthorityPerEpochStore, scorer::MAX_SCORE},
        move_authentication_failure,
    },
    execution_scheduler::transaction_manager::AttestationSource,
};

impl AuthorityState {
    /// Dry-runs a verified transaction and returns `AttestationData` together
    /// with the owned objects validated during execution, ready to be wrapped
    /// in a validator attestation and attached to the transaction before
    /// submitting it to consensus.
    ///
    /// A transaction that passes the validation checks but whose transaction
    /// dependency is known here to have failed, or to have run in an earlier
    /// epoch, is refused without a dry run: it can never execute successfully.
    ///
    /// Shares the validation pipeline with
    /// `handle_transaction_validation_checks`
    /// via [`Self::run_validation_checks`] (deny checks, input object loading,
    /// input checks, coin deny list), and then replaces the
    /// `authenticate_transaction` call with
    /// `authenticate_then_execute_transaction_to_effects` so that Move
    /// authentication and transaction execution run together and produce full
    /// `TransactionEffects` including the accurate `computation_cost`.
    ///
    /// A transaction that names an owned input at a version other than its
    /// current one, such as a version an executed transaction already used,
    /// is refused before any Move authenticator runs and without a dry run:
    /// it can never execute.
    ///
    /// `lock_owned_objects` is called with the owned objects among the
    /// transaction's inputs before the dry run, once they pass validation and
    /// the signers have authorized the transaction; its error is returned
    /// without running the dry run. A Move account has authorized the
    /// transaction once its authenticators pass their own run. If they do not
    /// run on their own, `lock_owned_objects` is not called: only the dry run
    /// then shows that the account authorized the transaction.
    pub(crate) fn attest_transaction(
        &self,
        transaction: &VerifiedTransaction,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        deny_config: &dyn DenyRuleConfig,
        lock_owned_objects: impl FnOnce(&[ObjectReference]) -> IotaResult,
    ) -> IotaResult<(AttestationData, Vec<ObjectReference>)> {
        let protocol_config = epoch_store.protocol_config();
        let tx = transaction.data().transaction();

        let ValidationOutputs {
            per_authenticator_inputs,
            move_authenticators,
            gas_status,
            tx_checked_input_objects,
            per_authenticator_checked_inputs,
        } = self.run_validation_checks(transaction, epoch_store, deny_config, true)?;

        // `aggregate_authenticator_input_objects()` asserts that the sets it
        // combines hold the same read result for every object they share, and
        // a failed assert stops the validator. It is called in
        // `authenticate_before_consensus()` and again before the dry run, so
        // the sets are compared before both: if two of them differ, the
        // transaction is rejected with an error.
        if !move_authenticators.is_empty() {
            let checked_input_sets: Vec<_> = std::iter::once(&tx_checked_input_objects)
                .chain(
                    per_authenticator_checked_inputs
                        .iter()
                        .map(|(inputs, _)| inputs),
                )
                .collect();
            check_input_read_consistency(&checked_input_sets)?;
        }

        // A dependent executes only after the transaction it depends on, and
        // fails without running any command when that transaction failed. A
        // dependency known here to have failed, or to have run in an earlier
        // epoch, is final, so the transaction can never succeed and is refused
        // before the dry run. A dependency not executed here yet is assumed to
        // have succeeded, as in simulation, and the body is dry-run.
        self.check_transaction_dependency_known_outcome(tx, epoch_store.epoch())?;

        let owned_objects = tx_checked_input_objects.inner().filter_owned_objects();
        // The input checks read each owned input at the version the
        // transaction names, and a version that an executed transaction used
        // stays readable for a while. Such a transaction cannot execute, so it
        // is refused before its Move authenticators and its dry run. The check
        // only reads, so unlike `lock_owned_objects` it does not wait for the
        // signers to authorize the transaction.
        self.get_cache_writer()
            .validate_owned_object_versions(&owned_objects)?;

        let epoch_id = epoch_store.epoch_start_config().epoch_data().epoch_id();
        let epoch_start_timestamp = epoch_store
            .epoch_start_config()
            .epoch_data()
            .epoch_start_timestamp();
        let backing_store = self.get_backing_store();
        let (kind, signer, gas_data) = tx.execution_parts();
        let tx_digest = *transaction.digest();

        // Tests register the `attest-ignore-auth-failure` fail point to make a
        // validator attest a transaction whose Move authentication fails, as a
        // faulty validator can, claiming the units the test gives. A `Cell`
        // keeps the binding immutable in builds where the fail point compiles
        // to nothing.
        let units_despite_failed_authentication = Cell::new(None);
        iota_macros::fail_point_arg!("attest-ignore-auth-failure", |units: u64| {
            units_despite_failed_authentication.set(Some(units))
        });

        // The dry run meters authentication and body against the whole budget,
        // as execution does (the authenticators at most `max_auth_gas` of it),
        // and a failed authentication is refused unpaid. So the authenticators first run on
        // their own at the signing cap, as at admission: one that fails or
        // exceeds `max_auth_gas` is refused before budget-sized work is done on
        // it.
        let authenticators_run_on_their_own =
            !move_authenticators.is_empty() && units_despite_failed_authentication.get().is_none();
        if authenticators_run_on_their_own {
            let function_refs = extract_auth_fun_refs(signer, gas_data.owner, |address| {
                move_authenticators
                    .iter()
                    .zip(per_authenticator_checked_inputs.iter())
                    .find(|(move_authenticator, _)| move_authenticator.address() == address)
                    .map(|(_, (_, auth_fun_ref))| auth_fun_ref.clone())
            });
            let authenticators = move_authenticators
                .iter()
                .zip(per_authenticator_checked_inputs.iter())
                .map(|(move_authenticator, (input_objects, function_ref))| {
                    (
                        (*move_authenticator).to_owned(),
                        function_ref.clone(),
                        CheckedInputObjects::new_with_checked_transaction_inputs(
                            input_objects.inner().clone(),
                        ),
                    )
                })
                .collect();
            let capped_gas_status = IotaGasStatus::new(
                protocol_config.max_auth_gas(),
                gas_data.price,
                epoch_store.reference_gas_price(),
                protocol_config,
            )?;
            self.authenticate_before_consensus(
                epoch_store,
                transaction,
                capped_gas_status,
                authenticators,
                function_refs,
            )?;
        }

        // Validation checked that the signers own these objects, and by now
        // the signers have authorized the transaction: signatures made with
        // keys are verified, and the authenticators of a Move account have
        // passed their own run. So the locks cannot hold anyone else's object,
        // and a second transaction on the same objects is refused before it
        // gets a dry run of its own.
        if move_authenticators.is_empty() || authenticators_run_on_their_own {
            lock_owned_objects(&owned_objects)?;
        }

        self.metrics.attestation_dry_runs_total.inc();

        // The sets agree on each object they share: with more than one set,
        // `check_input_read_consistency()` has checked it.
        let read_versions = collect_shared_object_versions(
            per_authenticator_checked_inputs
                .iter()
                .map(|(inputs, _)| inputs),
        );

        let (effects, authentication_error) = if move_authenticators.is_empty() {
            // No Move authentication, execute directly.
            let (_, _, effects, _, _) = epoch_store.executor().execute_transaction_to_effects(
                backing_store.as_ref(),
                protocol_config,
                self.metrics.limits_metrics.clone(),
                false, // expensive_checks
                self.config.certificate_deny_config.certificate_deny_set(),
                epoch_store.get_chain_identifier(),
                &epoch_id,
                epoch_start_timestamp,
                tx_checked_input_objects,
                gas_data,
                gas_status,
                kind,
                signer,
                tx_digest,
                &mut None,
            );

            // This branch has no Move authentication, so it can never fail auth.
            (effects, None)
        } else {
            // Recover the `AuthenticatorFunctionRefForExecution` for each authenticator and
            // run auth + execution in one pass.

            let funcs_for_exec = move_authenticators
                .iter()
                .zip(per_authenticator_inputs)
                .map(|(ma, (_, account_object))| {
                    let (id, seq, digest) = ma.object_to_authenticate_components()?;
                    let signer_addr = ma.address();

                    self.check_move_account_for_validation(
                        id,
                        seq,
                        digest,
                        account_object,
                        &signer_addr,
                        protocol_config,
                    )
                })
                .collect::<IotaResult<Vec<_>>>()?;

            // Union the checked transaction + authenticator input objects for
            // execution. Borrow the checked inputs here before they are consumed
            // by `authenticators_for_exec` below.
            let checked_for_union: Vec<&CheckedInputObjects> =
                std::iter::once(&tx_checked_input_objects)
                    .chain(per_authenticator_checked_inputs.iter().map(|(c, _)| c))
                    .collect();
            let auth_and_tx_checked =
                iota_transaction_checks::aggregate_authenticator_input_objects(&checked_for_union)?;

            let authenticators_for_exec = move_authenticators
                .into_iter()
                .zip(funcs_for_exec)
                .zip(per_authenticator_checked_inputs)
                .map(
                    |((ma, function_ref), (input_objects, _))| MoveAuthenticatorForExecution {
                        authenticator: ma.to_owned(),
                        function_ref,
                        input_objects,
                    },
                )
                .collect::<Vec<_>>();

            let (sender_authenticator_function_ref, sponsor_authenticator_function_ref) =
                extract_auth_fun_refs(signer, gas_data.owner, |address| {
                    authenticators_for_exec
                        .iter()
                        .find(|a| a.authenticator.address() == address)
                        .map(|a| a.function_ref.authenticator_function_ref.clone())
                });

            let (sender_auth_digest, sponsor_auth_digest) =
                transaction.data().compute_auth_digests()?;

            // Serialize the TransactionData for the auth context before decomposing.
            let tx_data_bytes =
                bcs::to_bytes(tx).expect("TransactionData serialization cannot fail");

            let auth_context_data = AuthContextData {
                transaction_data_bytes: tx_data_bytes,
                sender_auth_digest,
                sponsor_auth_digest,
                sender_authenticator_function_ref,
                sponsor_authenticator_function_ref,
            };

            let (_, _, effects, _, execution_result, authentication_error) = epoch_store
                .executor()
                .authenticate_then_execute_transaction_to_effects(
                    backing_store.as_ref(),
                    protocol_config,
                    self.metrics.limits_metrics.clone(),
                    false, // expensive_checks
                    self.config.certificate_deny_config.certificate_deny_set(),
                    epoch_store.get_chain_identifier(),
                    &epoch_id,
                    epoch_start_timestamp,
                    gas_data,
                    gas_status,
                    MoveAuthenticatorsForExecution::Resolved(authenticators_for_exec),
                    auth_and_tx_checked,
                    None, // gas_owner_pays
                    kind,
                    signer,
                    tx_digest,
                    auth_context_data,
                    &mut None,
                );

            // The error of the dry run is that of the failed
            // authentication, with its source, unless another failure of
            // the dry run took its place; then only the kind is left.
            let authentication_error = authentication_error.map(|kind| match execution_result {
                Err(error) if *error.kind() == kind => error,
                _ => ExecutionError::from_kind(kind),
            });

            (effects, authentication_error)
        };

        // Build `AttestationData`. The claim is in gas units, independent
        // of the gas price the user chose.
        let computation_units = match authentication_error {
            // Refuse to attest a transaction when its Move authentication did
            // not succeed, with the error admission reports for it. Any other
            // failure (out-of-gas or a Move abort in the transaction body) is
            // the issuer's responsibility and is still attested, sequenced and
            // charged as a failed transaction under the normal flow.
            Some(error) => units_despite_failed_authentication.get().ok_or_else(|| {
                self.authentication_failure(
                    tx,
                    epoch_store.epoch(),
                    move_authentication_failure(error),
                )
            })?,
            None => attestation::computation_units(effects.gas_cost_summary(), tx.gas_price()),
        };

        // Tests register the `attest-shared-object-versions` fail point to
        // make a validator record the entries they give in place of the ones
        // its dry run read, as a faulty validator can.
        let shared_object_versions = Cell::new(record_shared_object_versions(
            transaction.data(),
            &read_versions,
        ));
        iota_macros::fail_point_arg!("attest-shared-object-versions", |versions| {
            shared_object_versions.set(versions)
        });

        Ok((
            AttestationData::V1 {
                computation_units,
                shared_object_versions: shared_object_versions.into_inner(),
            },
            owned_objects,
        ))
    }

    /// Like [`AuthorityState::check_transaction_inputs_at_commit`], for an
    /// attested transaction: the input checks execution runs, through the
    /// same function, so the two cannot drift: Move-authenticator inputs, gas
    /// (owner, coin type, balance), the transaction's own inputs and their
    /// union. It also checks the receiving objects the reader loaded, as
    /// admission does; execution does not, since the Move runtime resolves
    /// receives. With `meter_packages_of_attested_transactions`, it also
    /// meters the packages the transaction publishes with
    /// `verifier_limits_source`, as the unattested check does. The account
    /// object stays at execution, where a failure produces failure effects.
    pub(crate) fn check_attested_transaction_inputs_at_commit(
        &self,
        protocol_config: &ProtocolConfig,
        reference_gas_price: u64,
        tx: &Transaction,
        tx_input_objects: InputObjects,
        tx_receiving_objects: &ReceivingObjects,
        move_authenticators: &[&MoveAuthenticator],
        per_authenticator_inputs: Vec<(InputObjects, ObjectReadResult)>,
        verifier_limits_source: iota_transaction_checks::VerifierLimitsSource<'_>,
    ) -> IotaResult<(CheckedInputObjects, Vec<CheckedInputObjects>)> {
        // Execution meters authentication against `max_auth_gas` only when
        // there is something to authenticate.
        let authenticator_gas_budget = if move_authenticators.is_empty() {
            0
        } else {
            protocol_config.max_auth_gas()
        };
        let per_authenticator_input_objects = per_authenticator_inputs
            .into_iter()
            .map(|(objects, _account)| objects)
            .collect();
        let (_gas_status, per_authenticator_checked_inputs, tx_checked_input_objects) =
            iota_transaction_checks::check_certificate_and_move_authenticator_input(
                tx,
                tx_input_objects,
                per_authenticator_input_objects,
                Some(tx_receiving_objects),
                authenticator_gas_budget,
                protocol_config,
                reference_gas_price,
            )?;
        // Last: the verifier is the most expensive check.
        if protocol_config.meter_packages_of_attested_transactions() {
            iota_transaction_checks::check_non_system_packages_to_be_published(
                tx,
                protocol_config,
                &self.metrics.bytecode_verifier_metrics,
                verifier_limits_source,
            )?;
        }
        Ok((tx_checked_input_objects, per_authenticator_checked_inputs))
    }

    /// The attestors cut off for the rest of the epoch, as of the last
    /// checkpoint this node executed; empty when the cutoff is off.
    pub(crate) fn cut_off_attestors(&self) -> BTreeSet<AuthorityName> {
        self.load_epoch_store_one_call_per_task()
            .cut_off_attestors()
    }
}

/// The record of an attested transaction's execution: the certified record
/// when executing from a checkpoint, the judged verdict when executing from
/// consensus, nothing for an unattested transaction.
pub(super) fn attestation_record(
    source: &AttestationSource,
    outcome: &ExecutionOutcome,
    effects: &TransactionEffects,
    gas_price: u64,
    protocol_config: &ProtocolConfig,
) -> Option<AttestationRecord> {
    match source {
        AttestationSource::Unattested => None,
        AttestationSource::Certified(record) => *record,
        AttestationSource::Attestation { attestation, .. } => {
            // The claim is only measurable against a body that ran.
            let executed_units = outcome
                .body_ran
                .then(|| attestation::computation_units(effects.gas_cost_summary(), gas_price));
            let claimed_units = attestation.computation_units();
            let tolerance = protocol_config.attestor_accuracy_tolerance_percentage_as_option();
            let verdict = match outcome.blame {
                Some(AuthenticationFailureBlame::Attestor {
                    rerun_computation_units,
                }) => {
                    // A refuted authentication wasted both runs: execution's
                    // own, whether or not the effects charge it, and the
                    // judge's re-run.
                    let units = outcome
                        .consumed_units
                        .saturating_add(rerun_computation_units);

                    AttestationVerdict::new(Some(units), claimed_units, executed_units, tolerance)
                }
                // Certified, so a node executing from the checkpoint charges
                // nobody, as the validators did.
                Some(AuthenticationFailureBlame::Undecided) => AttestationVerdict::Undecided,
                Some(AuthenticationFailureBlame::Account {
                    rerun_computation_units,
                }) => {
                    if protocol_config.charge_gas_owner_for_judge_rerun() {
                        // Certified, so a node executing from the checkpoint
                        // charges the gas owner for the re-run, as the
                        // validators did.
                        AttestationVerdict::ValidAfterRerun {
                            units: rerun_computation_units,
                        }
                    } else {
                        // The gas owner paid for execution's run alone, as a
                        // node executing from the checkpoint charges it
                        // without a record.
                        AttestationVerdict::new(None, claimed_units, executed_units, tolerance)
                    }
                }
                Some(AuthenticationFailureBlame::Nobody) | None => {
                    AttestationVerdict::new(None, claimed_units, executed_units, tolerance)
                }
            };

            Some(AttestationRecord::new(attestation, verdict))
        }
    }
}

/// Whether `units_squared` takes the attestor's whole score, which also
/// stops its attestations for the rest of the epoch.
fn takes_whole_score(units_squared: u64, max_refuted_units_squared: u64) -> bool {
    units_squared >= max_refuted_units_squared.max(1)
}

/// The attestors whose `totals` take their whole score.
pub(crate) fn attestors_taking_whole_score(
    totals: &AttestationTotals,
    max_refuted_units_squared: u64,
) -> BTreeSet<u8> {
    totals
        .refuted_units_squared
        .iter()
        .filter(|&(_, &units_squared)| takes_whole_score(units_squared, max_refuted_units_squared))
        .map(|(&attestor, _)| attestor)
        .collect()
}

/// Cuts each attestor's score by the squared units its refuted attestations
/// wasted, relative to `max_refuted_units_squared`: a sum that large takes the
/// whole score, a smaller one its fraction, and zero takes the whole score on
/// any fault; the score floors at zero. `scores` and the totals are both
/// indexed by authority index.
///
/// # Panics
///
/// If a refuted attestor index is beyond `scores`.
pub(crate) fn apply_fault_penalties(
    scores: &mut [u64],
    totals: &AttestationTotals,
    max_refuted_units_squared: u64,
) {
    let full_cut = u128::from(max_refuted_units_squared.max(1));
    for (&attestor, &units_squared) in &totals.refuted_units_squared {
        let cut = u128::from(MAX_SCORE) * u128::from(units_squared).min(full_cut) / full_cut;
        let score = &mut scores[usize::from(attestor)];
        *score = score.saturating_sub(u64::try_from(cut).unwrap_or(u64::MAX));
    }
}

/// Returns the version of each shared object that `input_sets` hold as read,
/// by object id. A shared object whose contents `input_sets` do not hold,
/// such as one read as deleted, has no version here.
fn collect_shared_object_versions<'a>(
    input_sets: impl IntoIterator<Item = &'a CheckedInputObjects>,
) -> BTreeMap<ObjectId, Version> {
    input_sets
        .into_iter()
        .flat_map(|input_set| input_set.inner().iter())
        .filter(|input| input.is_shared_object())
        .filter_map(|input| Some((input.id(), input.as_object()?.version())))
        .collect()
}

/// Returns the entries of an attestation of `transaction`: the index of each
/// shared object that a Move authenticator of `transaction` names, with the
/// version that `read_versions` holds for the object. An object with no
/// version there has no entry, which happens only when the authentication of
/// the dry run failed, as on a deleted input.
fn record_shared_object_versions(
    transaction: &SenderSignedTransaction,
    read_versions: &BTreeMap<ObjectId, Version>,
) -> Vec<(SharedInputIndex, Version)> {
    attestation::list_move_authenticator_shared_objects(transaction)
        .into_iter()
        .filter_map(|(index, shared_object)| {
            let version = read_versions.get(&shared_object.object_id)?;

            Some((index, *version))
        })
        .collect()
}

/// Checks that `input_sets` hold the same read result for every object they
/// name more than once, and returns [`UserInputError::InconsistentInput`]
/// for the first object where they differ.
///
/// [`iota_transaction_checks::checked_input_objects_union()`] asserts the
/// same when it combines two sets.
fn check_input_read_consistency(input_sets: &[&CheckedInputObjects]) -> IotaResult {
    let mut read_results = HashMap::new();
    for input in input_sets.iter().flat_map(|set| set.inner().iter()) {
        let first_read = *read_results.entry(input.id()).or_insert(&input.object);
        if *first_read != input.object {
            return Err(UserInputError::InconsistentInput {
                object_id: input.id(),
            }
            .into());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use iota_sdk_types::{GasCostSummary, Owner, TransactionDigest};
    use iota_types::{
        effects::TransactionEffectsExtForTesting, error::IotaError, object::Object,
        transaction::InputObjectKind,
    };

    use super::*;
    use crate::authority::authority_per_epoch_store::ExecutionIndices;

    /// A refuted record counts the units execution's own run consumed plus the
    /// judge's re-run, even when the effects charge nothing.
    #[test]
    fn refuted_record_units_do_not_depend_on_the_uncharged_effects() {
        let attestation = attestation::Attestation::new_authority(
            AttestationData::V1 {
                computation_units: 1_000,
                shared_object_versions: vec![],
            },
            0,
        );
        let effects = TransactionEffects::new_empty_v1_for_testing(TransactionDigest::default());
        assert_eq!(effects.gas_cost_summary(), &GasCostSummary::default());
        let outcome = ExecutionOutcome {
            blame: Some(AuthenticationFailureBlame::Attestor {
                rerun_computation_units: 7,
            }),
            consumed_units: 30,
            body_ran: false,
        };

        let record = attestation_record(
            &AttestationSource::Attestation {
                attestation,
                sequenced_at: ExecutionIndices::default(),
            },
            &outcome,
            &effects,
            1,
            &ProtocolConfig::get_for_max_version_UNSAFE(),
        );

        assert_eq!(
            record,
            Some(AttestationRecord {
                attestor: 0,
                verdict: AttestationVerdict::Refuted { units: 37 },
            })
        );
    }

    /// When the judge could not decide, the record is undecided whatever the
    /// units, so it is certified and a node executing from the checkpoint
    /// charges nobody as well.
    #[test]
    fn undecided_blame_is_recorded_undecided() {
        let attestation = attestation::Attestation::new_authority(
            AttestationData::V1 {
                computation_units: 1_000,
                shared_object_versions: vec![],
            },
            0,
        );
        let effects = TransactionEffects::new_empty_v1_for_testing(TransactionDigest::default());
        let outcome = ExecutionOutcome {
            blame: Some(AuthenticationFailureBlame::Undecided),
            consumed_units: 30,
            body_ran: false,
        };

        let record = attestation_record(
            &AttestationSource::Attestation {
                attestation,
                sequenced_at: ExecutionIndices::default(),
            },
            &outcome,
            &effects,
            1,
            &ProtocolConfig::get_for_max_version_UNSAFE(),
        );

        assert_eq!(
            record,
            Some(AttestationRecord {
                attestor: 0,
                verdict: AttestationVerdict::Undecided,
            })
        );
    }

    /// When the judge's re-run passed, the record is `ValidAfterRerun` with the
    /// units of the re-run alone, so it is certified and a node executing from the
    /// checkpoint charges the gas owner for the re-run as well. Without
    /// `charge_gas_owner_for_judge_rerun` it is valid, as the gas owner pays
    /// for execution's run only.
    #[test]
    fn account_blame_is_recorded_valid_after_rerun_with_the_rerun_units() {
        let attestation = attestation::Attestation::new_authority(
            AttestationData::V1 {
                computation_units: 1_000,
                shared_object_versions: vec![],
            },
            0,
        );
        let effects = TransactionEffects::new_empty_v1_for_testing(TransactionDigest::default());
        let outcome = ExecutionOutcome {
            blame: Some(AuthenticationFailureBlame::Account {
                rerun_computation_units: 7,
            }),
            consumed_units: 30,
            body_ran: false,
        };
        let record = |charge_gas_owner_for_judge_rerun| {
            let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
            config
                .set_charge_gas_owner_for_judge_rerun_for_testing(charge_gas_owner_for_judge_rerun);

            attestation_record(
                &AttestationSource::Attestation {
                    attestation: attestation.clone(),
                    sequenced_at: ExecutionIndices::default(),
                },
                &outcome,
                &effects,
                1,
                &config,
            )
        };

        assert_eq!(
            record(true),
            Some(AttestationRecord {
                attestor: 0,
                verdict: AttestationVerdict::ValidAfterRerun { units: 7 },
            })
        );
        assert_eq!(
            record(false),
            Some(AttestationRecord {
                attestor: 0,
                verdict: AttestationVerdict::Valid,
            })
        );
    }

    /// A fault whose squared units reach `max_refuted_units_squared` takes the
    /// whole score, a smaller one the square of its fraction, and faults beyond
    /// that saturate.
    #[test]
    fn fault_penalties_scale_with_the_square_of_the_wasted_units() {
        // One fault of 10 units takes the whole score.
        const MAX_REFUTED_UNITS_SQUARED: u64 = 100;
        let record = |attestor, verdict| Some(AttestationRecord { attestor, verdict });
        let refuted = |units| AttestationVerdict::Refuted { units };
        let totals = AttestationTotals::default().with_records(&[
            // A full fault: the whole score.
            record(0, refuted(10)),
            // Half a fault: a quarter of the score.
            record(2, refuted(5)),
            // Far beyond a full fault: still the whole score, nothing more.
            record(3, refuted(100)),
            record(1, AttestationVerdict::Valid),
            None,
        ]);

        let mut scores = vec![MAX_SCORE; 4];
        apply_fault_penalties(&mut scores, &totals, MAX_REFUTED_UNITS_SQUARED);
        assert_eq!(scores, vec![0, MAX_SCORE, MAX_SCORE - MAX_SCORE / 4, 0]);
    }

    /// The cutoff threshold is where the epoch-end cut takes the whole score.
    #[test]
    fn cutoff_matches_the_whole_score_cut() {
        for (max_refuted_units_squared, units_squared, whole) in [
            (100, 99, false),
            (100, 100, true),
            // Zero takes the whole score on any fault.
            (0, 0, false),
            (0, 1, true),
        ] {
            assert_eq!(
                takes_whole_score(units_squared, max_refuted_units_squared),
                whole
            );
            let totals = AttestationTotals {
                refuted_units_squared: [(0, units_squared)].into(),
            };
            let mut scores = vec![MAX_SCORE; 4];
            apply_fault_penalties(&mut scores, &totals, max_refuted_units_squared);
            assert_eq!(scores[0] == 0, whole);
        }
    }

    /// A set of checked inputs that holds the shared object `id` as read at
    /// `version`, taken as mutable if `mutable` is set.
    fn read_shared_object_at(id: ObjectId, version: u64, mutable: bool) -> CheckedInputObjects {
        let initial_shared_version = Version::from(1);
        let object = Object::with_id_owner_version_for_testing(
            id,
            Version::from(version),
            Owner::Shared(initial_shared_version),
        );
        let kind = InputObjectKind::SharedMoveObject {
            id,
            initial_shared_version,
            mutable,
        };

        CheckedInputObjects::new_with_checked_transaction_inputs(InputObjects::new(vec![
            ObjectReadResult::new(kind, object.into()),
        ]))
    }

    /// The transaction takes the object as mutable and an authenticator as
    /// immutable. Different mutability is allowed, so the error comes from
    /// the two versions read.
    #[test]
    fn input_sets_with_shared_object_at_two_versions_are_inconsistent() {
        let id = ObjectId::random();
        let transaction_inputs = read_shared_object_at(id, 2, true);
        let authenticator_inputs = read_shared_object_at(id, 3, false);

        let error = check_input_read_consistency(&[&transaction_inputs, &authenticator_inputs])
            .unwrap_err();

        assert!(
            matches!(
                &error,
                IotaError::UserInput {
                    error: UserInputError::InconsistentInput { object_id }
                } if *object_id == id
            ),
            "expected InconsistentInput for the object, got {error:?}"
        );
    }

    /// Sets that hold the same read result for an object they share pass, and
    /// so does a set that shares no object with the others.
    #[test]
    fn input_sets_with_same_read_results_are_consistent() {
        let id = ObjectId::random();
        let transaction_inputs = read_shared_object_at(id, 2, true);
        let authenticator_inputs = read_shared_object_at(id, 2, false);
        let other_inputs = read_shared_object_at(ObjectId::random(), 5, false);

        check_input_read_consistency(&[&transaction_inputs, &authenticator_inputs, &other_inputs])
            .unwrap();
    }
}
