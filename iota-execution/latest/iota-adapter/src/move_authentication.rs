// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Execution of transactions authenticated by Move authenticators.

pub use checked::*;

#[iota_macros::with_checked_arithmetic]
mod checked {

    use std::{
        cell::RefCell,
        collections::{BTreeMap, BTreeSet, HashSet},
        rc::Rc,
        sync::Arc,
    };

    use iota_protocol_config::ProtocolConfig;
    use iota_sdk_types::{
        Address, ExecutionStatus, GasCostSummary, GasPayment, Identifier, MoveAuthenticator,
        ObjectId, ProgrammableTransaction, TransactionDigest, TransactionEffects, TransactionKind,
        TypeTag, Version,
    };
    use iota_types::{
        account_abstraction::{
            authenticator_function::{
                AuthenticatorFunctionRef, AuthenticatorFunctionRefForExecution,
                AuthenticatorFunctionRefV1, MoveAuthenticatorForExecution,
                MoveAuthenticatorsForExecution,
            },
            builtin_authenticator_functions,
        },
        attestation::GasOwnerPays,
        auth_context::{AuthContext, AuthContextData},
        base_types::TxContext,
        committee::EpochId,
        digests::ChainIdentifier,
        error::{ExecutionError, ExecutionErrorKind},
        execution::{
            AuthenticateThenExecuteOutput, ExecutionTiming, SharedInput,
            is_any_invariant_violation, is_cancellation, is_certificate_denied,
            unwrap_move_authentication_error,
        },
        gas::{IotaGasStatus, IotaGasStatusAPI},
        gas_model::units_types::Gas,
        inner_temporary_store::InnerTemporaryStore,
        metrics::LimitsMetrics,
        move_authenticator::MoveAuthenticatorExt,
        programmable_transaction_builder::ProgrammableTransactionBuilder,
        storage::BackingStore,
        transaction::{CancelledObjects, CheckedInputObjects, InputObjects, TransactionKindExt},
    };
    use move_trace_format::format::MoveTraceBuilder;
    use move_vm_runtime::move_vm::MoveVM;
    use tracing::{instrument, trace};

    use crate::{
        execution_engine::{
            elaborate_error_logs, execute_transaction_to_effects_inner, resolve_sponsor,
            run_inputs_checks,
        },
        execution_mode::{self, ExecutionMode},
        gas_charger::GasCharger,
        programmable_transactions,
        temporary_store::TemporaryStore,
    };

    /// This function produces transaction effects for a transaction that
    /// requires the Move authentication.
    /// It creates a temporary store, gas charger, and transaction context for
    /// the authentication execution and then reuses these for the normal
    /// transaction execution.
    /// When consensus cancelled the transaction, no authenticator runs and
    /// the effects carry the cancellation; with the P-COOL flow on, a gas
    /// owner that is a Move account is then not charged. Otherwise, running
    /// the Move authentication can have two outcomes:
    ///   - If it fails, then it charges gas for the failed execution of the authentication and
    ///     produces transaction effects with the appropriate error status. With the P-COOL flow on,
    ///     nobody is charged when `charge_gas_owner` finds that the gas owner does not pay; see
    ///     `execute_without_gas_charge_to_effects`. Every owned input moves to its next version.
    ///   - Else, if the authentication is successful, it continues with the normal transaction
    ///     execution.
    /// Unlike a transaction cancelled at sequencing, one whose transaction
    /// dependency did not succeed is authenticated, and its effects carry
    /// `TransactionDependencyFailed` from the checks on its inputs, as for a
    /// deleted input.
    /// It combines the input objects from both the authentication and
    /// transaction.
    ///
    /// The authenticators and the body are metered on `gas_status`. With
    /// validator attestation (`enable_validator_attestation`), the
    /// authenticators share at most `max_auth_gas` of it, as before consensus.
    /// When they run out of it, the status is `InsufficientGas`, as when the
    /// budget runs out, and the source of the error returned names
    /// `max_auth_gas`.
    ///
    /// It is [`authenticate_transaction_v2`] followed by
    /// [`AuthenticatedTransaction::execute_to_effects`].
    #[instrument(
        name = "tx_authenticate_then_execute_to_effects",
        level = "debug",
        skip_all
    )]
    pub fn authenticate_then_execute_transaction_to_effects<Mode: ExecutionMode>(
        store: &dyn BackingStore,
        // Configuration
        protocol_config: &ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        enable_expensive_checks: bool,
        certificate_deny_set: &HashSet<TransactionDigest>,
        // Chain
        chain_identifier: ChainIdentifier,
        // Epoch
        epoch_id: &EpochId,
        epoch_timestamp_ms: u64,
        // Gas related
        gas_data: GasPayment,
        gas_status: IotaGasStatus,
        // Authentication
        authenticators: MoveAuthenticatorsForExecution,
        authenticator_and_transaction_input_objects: CheckedInputObjects,
        gas_owner_pays: Option<&GasOwnerPays<'_>>,
        // Transaction
        transaction_kind: TransactionKind,
        transaction_signer: Address,
        transaction_digest: TransactionDigest,
        auth_context_data: AuthContextData,
        // Tracing
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
        // VM
        move_vm: &Arc<MoveVM>,
    ) -> AuthenticateThenExecuteOutput<Mode::ExecutionResults> {
        authenticate_transaction_v2(
            store,
            protocol_config,
            metrics,
            enable_expensive_checks,
            chain_identifier,
            epoch_id,
            epoch_timestamp_ms,
            gas_data,
            gas_status,
            authenticators,
            authenticator_and_transaction_input_objects,
            transaction_kind,
            transaction_signer,
            transaction_digest,
            auth_context_data,
            trace_builder_opt,
            move_vm,
        )
        .execute_to_effects::<Mode>(
            certificate_deny_set,
            gas_owner_pays,
            trace_builder_opt,
        )
    }

    /// A transaction whose Move authenticators have run, through
    /// [`authenticate_transaction_v2`], and whose body has not. The body runs
    /// with [`Self::execute_to_effects`]; dropping the value ends the
    /// transaction without it.
    pub struct AuthenticatedTransaction<'a> {
        protocol_config: &'a ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        enable_expensive_checks: bool,
        epoch_id: EpochId,
        move_vm: &'a Arc<MoveVM>,
        temporary_store: TemporaryStore<'a>,
        gas_charger: GasCharger,
        tx_ctx: Rc<RefCell<TxContext>>,
        mutable_inputs: HashSet<ObjectId>,
        shared_object_refs: Vec<SharedInput>,
        transaction_dependencies: BTreeSet<TransactionDigest>,
        contains_deleted_input: bool,
        failed_dependency: Option<TransactionDigest>,
        transaction_kind: TransactionKind,
        transaction_signer: Address,
        transaction_digest: TransactionDigest,
        authentication_result: Result<(), ExecutionError>,
        gas_owner_authorized: bool,
    }

    /// Runs the Move authenticators of a transaction, as
    /// [`authenticate_then_execute_transaction_to_effects`] does before the
    /// transaction body, and returns the transaction ready for its body. The
    /// authenticators are metered on `gas_status` as there. A transaction that
    /// consensus cancelled runs no authenticator, and its result is the
    /// cancellation.
    #[instrument(name = "tx_authenticate", level = "debug", skip_all)]
    pub fn authenticate_transaction_v2<'a>(
        store: &'a dyn BackingStore,
        // Configuration
        protocol_config: &'a ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        enable_expensive_checks: bool,
        // Chain
        chain_identifier: ChainIdentifier,
        // Epoch
        epoch_id: &EpochId,
        epoch_timestamp_ms: u64,
        // Gas related
        gas_data: GasPayment,
        gas_status: IotaGasStatus,
        // Authentication
        authenticators: MoveAuthenticatorsForExecution,
        authenticator_and_transaction_input_objects: CheckedInputObjects,
        // Transaction
        transaction_kind: TransactionKind,
        transaction_signer: Address,
        transaction_digest: TransactionDigest,
        auth_context_data: AuthContextData,
        // Tracing
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
        // VM
        move_vm: &'a Arc<MoveVM>,
    ) -> AuthenticatedTransaction<'a> {
        // Preparation
        // It involves setting up the TemporaryStore, GasCharger, and TxContext, that
        // will be common for both the authentication and transaction execution.

        // Input objects come from both authentication and transaction inputs
        let input_objects = authenticator_and_transaction_input_objects.into_inner();
        // Mutable inputs come only from the transaction inputs
        let mutable_inputs = if enable_expensive_checks {
            input_objects.mutable_inputs().keys().copied().collect()
        } else {
            HashSet::new()
        };
        // Shared object refs come from both authentication and transaction inputs
        let shared_object_refs = input_objects.filter_shared_objects();
        // Receiving objects can only come from the transaction inputs
        let transaction_receiving_objects = transaction_kind.receiving_objects();
        // Transaction dependencies come from both authentication and transaction inputs
        let transaction_dependencies = input_objects.transaction_dependencies();
        // Deleted and cancelled objects come from both authentication and transaction
        // inputs
        let contains_deleted_input = input_objects.contains_deleted_objects();
        let cancelled_objects = input_objects.get_cancelled_objects();
        let failed_dependency = input_objects.failed_transaction_dependency();

        // Prepare the temporary store.
        let mut temporary_store = TemporaryStore::new(
            store,
            input_objects,
            transaction_receiving_objects,
            transaction_digest,
            protocol_config,
            *epoch_id,
        );

        // Prepare the gas charger.
        let sponsor = resolve_sponsor(&gas_data, &transaction_signer);
        let gas_owner = gas_data.owner;
        let nonce = gas_data.nonce();
        let gas_price = gas_status.gas_price();
        let rgp = gas_status.reference_gas_price();
        let mut gas_charger = GasCharger::new(
            transaction_digest,
            gas_data.objects,
            gas_status,
            protocol_config,
        );

        // Prepare the transaction context. The authenticators and the
        // transaction body share it, so they read the same nonce.
        let tx_ctx = TxContext::new_from_components(
            &transaction_signer,
            &transaction_digest,
            epoch_id,
            epoch_timestamp_ms,
            rgp,
            gas_price,
            gas_data.budget,
            sponsor,
            chain_identifier,
            nonce,
            protocol_config,
        );
        let tx_ctx = Rc::new(RefCell::new(tx_ctx));

        let enable_pcool = protocol_config.enable_pcool_flow();
        let run_authenticator =
            |temporary_store: &mut TemporaryStore<'_>,
             gas_charger: &mut GasCharger,
             trace_builder_opt: &mut Option<MoveTraceBuilder>,
             authenticator: MoveAuthenticator,
             authenticator_function_ref: AuthenticatorFunctionRef,
             authenticator_input_objects: CheckedInputObjects| {
                match authenticator_function_ref {
                    AuthenticatorFunctionRef::V1(authenticator_function_ref_v1) => {
                        authenticate_transaction_inner(
                            temporary_store,
                            protocol_config,
                            metrics.clone(),
                            gas_charger,
                            authenticator,
                            authenticator_function_ref_v1,
                            &authenticator_input_objects.into_inner(),
                            transaction_kind.clone(),
                            transaction_digest,
                            auth_context_data.clone(),
                            tx_ctx.clone(),
                            trace_builder_opt,
                            move_vm,
                        )
                    }
                }
            };

        // A cancelled transaction fails with its cancellation: its
        // authenticators are not run, and a failure to resolve them is not
        // reported. The cancellation is reported as is, not as an
        // authentication failure, and only once: the transaction execution
        // gets no cancelled objects to check. A failed transaction dependency
        // is left to the input checks after authentication: only an
        // authenticator that ran shows whether a Move account authorized
        // paying for the transaction.
        let cancellation_check =
            run_inputs_checks(protocol_config, false, false, cancelled_objects, None);

        // Next to the result, whether the gas owner authorized the transaction.
        // An owner that signed it did, as its signature is checked before
        // consensus. A Move account did only if its authenticator ran and
        // succeeded.
        //
        // Under the P-COOL flow the gas owner's authenticator runs first, and
        // also after another account failed to resolve, so whether
        // the gas owner authorized does not depend on the order of the
        // signatures. When it fails, its failure is the one reported.
        //
        // Otherwise a resolution failure skips the authenticators entirely, so
        // the objects holding their function references are neither recorded as
        // loaded nor charged for.
        let (authentication_execution_result, gas_owner_authorized) = match cancellation_check {
            // No authenticator ran, so a gas owner that is a Move account did
            // not authorize the transaction.
            Err(error) => {
                let gas_owner_authorized = match &authenticators {
                    MoveAuthenticatorsForExecution::ResolutionFailed { accounts, .. } => {
                        !accounts.contains(&gas_owner)
                    }
                    MoveAuthenticatorsForExecution::Resolved(authenticators) => !authenticators
                        .iter()
                        .any(|authenticator| authenticator.authenticator.address() == gas_owner),
                };
                (Err(error), gas_owner_authorized)
            }
            Ok(()) => {
                // The authenticators share at most `max_auth_gas`, as before
                // consensus; the rest of the budget is there again to charge
                // for a failure or to run the body.
                let (authentication_result, gas_owner_authorized) =
                    with_max_auth_gas(protocol_config, &mut gas_charger, |gas_charger| {
                        run_move_authenticators(
                            &mut temporary_store,
                            gas_charger,
                            trace_builder_opt,
                            authenticators,
                            gas_owner,
                            enable_pcool,
                            run_authenticator,
                        )
                    });

                // A resolution failure goes through the same reporting as an
                // authenticator that fails, so a client sees `MoveAuthentication` for
                // both.
                (
                    report_authentication_error(authentication_result, protocol_config),
                    gas_owner_authorized,
                )
            }
        };

        AuthenticatedTransaction {
            protocol_config,
            metrics,
            enable_expensive_checks,
            epoch_id: *epoch_id,
            move_vm,
            temporary_store,
            gas_charger,
            tx_ctx,
            mutable_inputs,
            shared_object_refs,
            transaction_dependencies,
            contains_deleted_input,
            failed_dependency,
            transaction_kind,
            transaction_signer,
            transaction_digest,
            authentication_result: authentication_execution_result,
            gas_owner_authorized,
        }
    }

    impl AuthenticatedTransaction<'_> {
        /// The result of the authenticators: the error of the first that
        /// failed, of the failure to resolve them, or of the transaction's
        /// cancellation.
        pub fn authentication_result(&self) -> Result<(), &ExecutionError> {
            self.authentication_result.as_ref().copied()
        }

        /// Runs the transaction body, as
        /// [`authenticate_then_execute_transaction_to_effects`] does after the
        /// authenticators, and produces the effects. When the authentication
        /// failed, the body does not run and the effects carry the failure.
        #[instrument(
            name = "tx_execute_authenticated_to_effects",
            level = "debug",
            skip_all
        )]
        pub fn execute_to_effects<Mode: ExecutionMode>(
            self,
            certificate_deny_set: &HashSet<TransactionDigest>,
            gas_owner_pays: Option<&GasOwnerPays<'_>>,
            trace_builder_opt: &mut Option<MoveTraceBuilder>,
        ) -> AuthenticateThenExecuteOutput<Mode::ExecutionResults> {
            let Self {
                protocol_config,
                metrics,
                enable_expensive_checks,
                epoch_id,
                move_vm,
                temporary_store,
                mut gas_charger,
                tx_ctx,
                mutable_inputs,
                shared_object_refs,
                transaction_dependencies,
                contains_deleted_input,
                failed_dependency,
                transaction_kind,
                transaction_signer,
                transaction_digest,
                authentication_result: authentication_execution_result,
                gas_owner_authorized,
            } = self;
            // The cancellation check of `authenticate_transaction_v2` took the
            // cancelled objects, so the transaction execution gets none.
            let cancelled_objects = None;

            // The body's own checks may replace this error in the effects, so its
            // kind is reported alongside.
            let authentication_error = authentication_execution_result
                .as_ref()
                .err()
                .map(|error| error.kind().clone());

            // Under the P-COOL flow, the gas owner's authenticator runs for the
            // first time here, so a transaction it did not authorize can reach
            // execution. Nobody pays when the gas owner does not.
            let authentication_execution_result = match authentication_execution_result {
                Err(error) if protocol_config.enable_pcool_flow() => {
                    let Some(rerun_computation_units) = charge_gas_owner(
                        protocol_config,
                        &error,
                        gas_owner_authorized,
                        gas_owner_pays,
                    ) else {
                        let (inner_temp_store, gas_status, effects, timings, execution_result) =
                            execute_without_gas_charge_to_effects::<Mode>(
                                temporary_store,
                                gas_charger,
                                shared_object_refs,
                                transaction_dependencies,
                                contains_deleted_input,
                                cancelled_objects,
                                failed_dependency,
                                transaction_digest,
                                &epoch_id,
                                protocol_config,
                                certificate_deny_set,
                                error,
                            );

                        return (
                            inner_temp_store,
                            gas_status,
                            effects,
                            timings,
                            execution_result,
                            authentication_error,
                        );
                    };

                    // The gas owner pays, as for any failed transaction, and for the
                    // judge's re-run on top, outside `max_auth_gas`. A budget that
                    // does not cover the re-run runs out of gas.
                    let error = if rerun_computation_units > 0 {
                        name_judge_rerun(error, rerun_computation_units)
                    } else {
                        error
                    };
                    Err(
                        match charge_judge_rerun(&mut gas_charger, rerun_computation_units) {
                            Ok(()) => error,
                            Err(out_of_gas) => name_authentication_error(out_of_gas, &error),
                        },
                    )
                }
                // The gas owner pays, as for any failed transaction.
                result => result,
            };
            // Transaction execution.
            // At this stage we arrive with gas charged for the execution of the
            // authenticate function and a result which is either empty or an error.
            // We can now start the creation of the transaction effects, either for an
            // authentication failure or for a normal execution of the transaction.

            // Run the transaction execution and return the effects.
            let (inner_temp_store, gas_status, effects, timings, execution_result) =
                execute_transaction_to_effects_inner::<Mode>(
                    temporary_store,
                    gas_charger,
                    tx_ctx,
                    &mutable_inputs,
                    shared_object_refs,
                    transaction_dependencies,
                    contains_deleted_input,
                    cancelled_objects,
                    failed_dependency,
                    transaction_kind,
                    transaction_signer,
                    transaction_digest,
                    move_vm,
                    &epoch_id,
                    protocol_config,
                    metrics,
                    enable_expensive_checks,
                    certificate_deny_set,
                    trace_builder_opt,
                    Some(authentication_execution_result),
                );
            (
                inner_temp_store,
                gas_status,
                effects,
                timings,
                execution_result,
                authentication_error,
            )
        }
    }

    /// Runs the Move authenticators of a transaction bound for execution, each
    /// through `run_authenticator`, and returns the result next to whether the
    /// gas owner authorized the transaction. Before an authenticator runs, the
    /// object holding its function reference is recorded as loaded in
    /// `temporary_store`.
    fn run_move_authenticators<'s>(
        temporary_store: &mut TemporaryStore<'s>,
        gas_charger: &mut GasCharger,
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
        authenticators: MoveAuthenticatorsForExecution,
        gas_owner: Address,
        enable_pcool: bool,
        run_authenticator: impl Fn(
            &mut TemporaryStore<'s>,
            &mut GasCharger,
            &mut Option<MoveTraceBuilder>,
            MoveAuthenticator,
            AuthenticatorFunctionRef,
            CheckedInputObjects,
        ) -> Result<(), ExecutionError>,
    ) -> (Result<(), ExecutionError>, bool) {
        match authenticators {
            MoveAuthenticatorsForExecution::ResolutionFailed {
                error,
                accounts,
                gas_owner: gas_owner_authenticator,
            } => {
                if !accounts.contains(&gas_owner) {
                    (Err(error), true)
                } else {
                    match gas_owner_authenticator
                        .filter(|_| enable_pcool)
                        .map(|gas_owner_authenticator| *gas_owner_authenticator)
                    {
                        Some(MoveAuthenticatorForExecution {
                            authenticator,
                            function_ref,
                            input_objects: authenticator_input_objects,
                        }) => {
                            let AuthenticatorFunctionRefForExecution {
                                authenticator_function_ref,
                                loaded_object_id,
                                loaded_object_metadata,
                            } = function_ref;
                            temporary_store.save_loaded_runtime_objects(BTreeMap::from([(
                                loaded_object_id,
                                loaded_object_metadata,
                            )]));
                            match run_authenticator(
                                temporary_store,
                                gas_charger,
                                trace_builder_opt,
                                authenticator,
                                authenticator_function_ref,
                                authenticator_input_objects,
                            ) {
                                Ok(()) => (Err(error), true),
                                Err(gas_owner_error) => (Err(gas_owner_error), false),
                            }
                        }
                        None => (Err(error), false),
                    }
                }
            }
            MoveAuthenticatorsForExecution::Resolved(authenticators) => {
                // Prepare the authenticators for execution.
                // Store the loaded object metadata in the `TemporaryStore` before the
                // authenticators are executed.
                // The temporary store must contain all the required information at this
                // point.
                let mut authenticators = authenticators
                    .into_iter()
                    .map(
                        |MoveAuthenticatorForExecution {
                             authenticator,
                             function_ref,
                             input_objects: authenticator_input_objects,
                         }| {
                            let AuthenticatorFunctionRefForExecution {
                                authenticator_function_ref,
                                loaded_object_id,
                                loaded_object_metadata,
                            } = function_ref;

                            // Save the loaded object metadata, i.e., the field object
                            // containing the AuthenticatorFunctionRef, in the temporary
                            // store.
                            temporary_store.save_loaded_runtime_objects(BTreeMap::from([(
                                loaded_object_id,
                                loaded_object_metadata,
                            )]));

                            (
                                authenticator,
                                authenticator_function_ref,
                                authenticator_input_objects,
                            )
                        },
                    )
                    .collect::<Vec<_>>();

                if enable_pcool {
                    move_gas_owner_authenticator_first(&mut authenticators, gas_owner);
                }

                let mut gas_owner_authorized = !authenticators
                    .iter()
                    .any(|(authenticator, ..)| authenticator.address() == gas_owner);

                // Authentication execution.
                // It does not alter the state, if not for command execution gas charging,
                // and produces no effects other than possible errors.

                // Run each authenticator in sequence; the first failure aborts the chain.
                let result = authenticators.into_iter().try_for_each(
                    |(authenticator, authenticator_function_ref, authenticator_input_objects)| {
                        let account = authenticator.address();
                        let result = run_authenticator(
                            temporary_store,
                            gas_charger,
                            trace_builder_opt,
                            authenticator,
                            authenticator_function_ref,
                            authenticator_input_objects,
                        );
                        if result.is_ok() && account == gas_owner {
                            gas_owner_authorized = true;
                        }
                        result
                    },
                );
                (result, gas_owner_authorized)
            }
        }
    }

    /// Moves the gas owner's authenticator, when it has one, in front of the
    /// others, which keep their order.
    fn move_gas_owner_authenticator_first(
        authenticators: &mut Vec<(
            MoveAuthenticator,
            AuthenticatorFunctionRef,
            CheckedInputObjects,
        )>,
        gas_owner: Address,
    ) {
        if let Some(position) = authenticators
            .iter()
            .position(|(authenticator, ..)| authenticator.address() == gas_owner)
        {
            let gas_owner_authenticator = authenticators.remove(position);
            authenticators.insert(0, gas_owner_authenticator);
        }
    }

    /// Runs the Move authenticators through `run`. With validator attestation
    /// (`enable_validator_attestation`) they share at most `max_auth_gas` of
    /// the gas left; the rest is there again once `run`
    /// returns. When they run out of `max_auth_gas`, the source of the error
    /// names it.
    fn with_max_auth_gas<T>(
        protocol_config: &ProtocolConfig,
        gas_charger: &mut GasCharger,
        run: impl FnOnce(&mut GasCharger) -> (Result<(), ExecutionError>, T),
    ) -> (Result<(), ExecutionError>, T) {
        let max_auth_gas = protocol_config
            .enable_validator_attestation()
            .then(|| protocol_config.max_auth_gas());
        let ((result, output), gas_limited) = gas_charger.with_gas_limit(max_auth_gas, run);
        let result = result.map_err(|error| match max_auth_gas {
            Some(max_auth_gas) if gas_limited => {
                name_max_auth_gas_when_out_of_gas(error, max_auth_gas)
            }
            _ => error,
        });
        (result, output)
    }

    /// Says in the source of `error` that the Move authenticators ran out of
    /// `max_auth_gas`, when `error` is them running out of gas while limited to
    /// it. The status is that of running out of the gas budget, but a larger
    /// budget does not give the authenticators more gas.
    fn name_max_auth_gas_when_out_of_gas(
        error: ExecutionError,
        max_auth_gas: u64,
    ) -> ExecutionError {
        if !matches!(error.kind(), ExecutionErrorKind::InsufficientGas) {
            return error;
        }
        let message = format!(
            "the Move authenticators ran out of max_auth_gas ({max_auth_gas}), which a larger gas budget does not raise"
        );
        let message = match error.source() {
            Some(source) => format!("{message}: {source}"),
            None => message,
        };
        let out_of_max_auth_gas =
            ExecutionError::new_with_source(ExecutionErrorKind::InsufficientGas, message);
        match error.command() {
            Some(command) => out_of_max_auth_gas.with_command_index(command),
            None => out_of_max_auth_gas,
        }
    }

    /// Says in the source of `out_of_gas`, a gas charge that ran out after the
    /// Move authentication failed with `authentication_error` and that
    /// replaces it in the effects, how the authentication failed. When the
    /// two have the same status, the gas had already run out and the source
    /// of `authentication_error` says why. The status is that of
    /// `out_of_gas`.
    pub(crate) fn name_authentication_error(
        out_of_gas: ExecutionError,
        authentication_error: &ExecutionError,
    ) -> ExecutionError {
        if out_of_gas.to_execution_status() != authentication_error.to_execution_status() {
            return with_status_of(
                &out_of_gas,
                format!("the Move authentication failed first: {authentication_error}"),
            );
        }
        match authentication_error.source() {
            Some(source) => with_status_of(&out_of_gas, source.to_string()),
            None => out_of_gas,
        }
    }

    /// An error with the status of `error` and `source` as its source.
    fn with_status_of(error: &ExecutionError, source: String) -> ExecutionError {
        let replaced = ExecutionError::new_with_source(error.kind().clone(), source);
        match error.command() {
            Some(command) => replaced.with_command_index(command),
            None => replaced,
        }
    }

    /// Says in the source of the failed authentication's `error` that the gas
    /// owner pays `rerun_computation_units` for the judge's re-run on top. The
    /// status is that of `error`.
    fn name_judge_rerun(error: ExecutionError, rerun_computation_units: u64) -> ExecutionError {
        let message = format!(
            "the gas owner pays {rerun_computation_units} computation units for the judge's \
             re-run of the failed authentication"
        );
        let message = match error.source() {
            Some(source) => format!("{source}; {message}"),
            None => message,
        };
        with_status_of(&error, message)
    }

    /// Charges the gas owner `rerun_computation_units` gas units of computation
    /// for the judge's re-run of the failed authentication, on top of the gas
    /// used. When the gas left does not cover them, all of it is used and the
    /// charge fails with `InsufficientGas`.
    fn charge_judge_rerun(
        gas_charger: &mut GasCharger,
        rerun_computation_units: u64,
    ) -> Result<(), ExecutionError> {
        gas_charger
            .move_gas_status_mut()
            .deduct_gas(Gas::new(rerun_computation_units).to_unit())
            .map_err(|_| ExecutionErrorKind::InsufficientGas.into())
    }

    /// Whether the gas owner pays for a failed authentication: `None` when it
    /// does not, otherwise the computation units of the judge's re-run it pays
    /// on top of execution's run. `gas_owner_pays` decides under
    /// `enable_validator_attestation`, except for a cancellation or an
    /// invariant violation, and for a gas owner that authorized the
    /// transaction only under `refuted_attestation_charges_nobody`. Otherwise
    /// a gas owner pays only if it authorized the transaction, and nothing on
    /// top. The re-run's units are charged only under
    /// `charge_gas_owner_for_judge_rerun`.
    fn charge_gas_owner(
        protocol_config: &ProtocolConfig,
        error: &ExecutionError,
        gas_owner_authorized: bool,
        gas_owner_pays: Option<&GasOwnerPays<'_>>,
    ) -> Option<u64> {
        let kind = unwrap_move_authentication_error(error.kind());

        let asked = protocol_config.enable_validator_attestation()
            && !is_cancellation(kind)
            && !is_any_invariant_violation(kind)
            && (!gas_owner_authorized || protocol_config.refuted_attestation_charges_nobody());
        match gas_owner_pays {
            Some(pays) if asked => pays(kind).map(|rerun_computation_units| {
                if protocol_config.charge_gas_owner_for_judge_rerun() {
                    rerun_computation_units
                } else {
                    0
                }
            }),
            _ => gas_owner_authorized.then_some(0),
        }
    }

    /// Produces the effects of a transaction whose authentication failed and
    /// whose gas owner does not pay for it, so nobody is charged:
    ///   - owned inputs, gas coins included, move to their next versions with their contents,
    ///     owners and storage rebates unchanged;
    ///   - mutable shared inputs move to the version consensus assigned, with their contents and
    ///     storage rebates unchanged, so later transactions find them at the versions consensus
    ///     gave those transactions.
    ///
    /// The effects name the first gas coin, at its next version, as the gas
    /// object, with a zero gas cost; no other gas coin is merged into it.
    ///
    /// The checks every transaction runs on its inputs come first, as when gas
    /// is charged, so a deleted or cancelled input, or a transaction
    /// dependency that did not succeed, is reported the same way whoever pays.
    fn execute_without_gas_charge_to_effects<Mode: ExecutionMode>(
        mut temporary_store: TemporaryStore,
        mut gas_charger: GasCharger,
        shared_object_refs: Vec<SharedInput>,
        mut transaction_dependencies: BTreeSet<TransactionDigest>,
        contains_deleted_input: bool,
        cancelled_objects: Option<(CancelledObjects, Version)>,
        failed_dependency: Option<TransactionDigest>,
        transaction_digest: TransactionDigest,
        epoch_id: &EpochId,
        protocol_config: &ProtocolConfig,
        certificate_deny_set: &HashSet<TransactionDigest>,
        authentication_error: ExecutionError,
    ) -> (
        InnerTemporaryStore,
        IotaGasStatus,
        TransactionEffects,
        Vec<ExecutionTiming>,
        Result<Mode::ExecutionResults, ExecutionError>,
    ) {
        let deny_cert = is_certificate_denied(&transaction_digest, certificate_deny_set);
        let error = run_inputs_checks(
            protocol_config,
            deny_cert,
            contains_deleted_input,
            cancelled_objects,
            failed_dependency,
        )
        .err()
        .unwrap_or(authentication_error);
        let status = elaborate_error_logs(&error, transaction_digest);

        temporary_store.drop_writes();
        temporary_store.ensure_active_inputs_mutated();

        // Genesis writes a special digest to indicate that an object was created during
        // genesis and not written by any normal transaction - remove that from the
        // dependencies
        transaction_dependencies.remove(&TransactionDigest::GENESIS_MARKER);

        gas_charger.set_gas_coin_without_smashing();
        let (inner, effects) = temporary_store.into_effects(
            shared_object_refs,
            &transaction_digest,
            transaction_dependencies,
            GasCostSummary::default(),
            status,
            &mut gas_charger,
            *epoch_id,
        );

        (
            inner,
            gas_charger.into_gas_status(),
            effects,
            vec![],
            Err(error),
        )
    }

    /// This function checks the authentication of a transaction without
    /// returning effects. It executes an authenticate function using the
    /// information of an authenticator. If the execution fails, it returns
    /// an execution error; otherwise it returns an empty value. The gas
    /// status the authentication was metered on is returned alongside.
    ///
    /// With validator attestation (`enable_validator_attestation`) the
    /// authenticators are metered as at execution, whatever `gas_status`
    /// holds: they share at most `max_auth_gas`, and the gas owner's runs
    /// first.
    #[instrument(name = "tx_validate", level = "debug", skip_all)]
    pub fn authenticate_transaction(
        store: &dyn BackingStore,
        // Configuration
        protocol_config: &ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        // Chain
        chain_identifier: ChainIdentifier,
        // Epoch
        epoch_id: &EpochId,
        epoch_timestamp_ms: u64,
        // Gas related
        gas_data: GasPayment,
        gas_status: IotaGasStatus,
        // Authentication
        authenticators: Vec<(
            MoveAuthenticator,
            AuthenticatorFunctionRef,
            CheckedInputObjects,
        )>,
        aggregated_authenticator_input_objects: CheckedInputObjects,
        // Transaction
        transaction_kind: TransactionKind,
        transaction_signer: Address,
        transaction_digest: TransactionDigest,
        auth_context_data: AuthContextData,
        // Tracing
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
        // VM
        move_vm: &Arc<MoveVM>,
    ) -> (
        IotaGasStatus,
        Result<<execution_mode::Authentication as ExecutionMode>::ExecutionResults, ExecutionError>,
    ) {
        // Prepare the gas charger for authentication execution.
        let sponsor = resolve_sponsor(&gas_data, &transaction_signer);
        let gas_price = gas_status.gas_price();
        let rgp = gas_status.reference_gas_price();
        let mut gas_charger =
            GasCharger::new(transaction_digest, vec![], gas_status, protocol_config);

        // Prepare the transaction context, equal for both authentication and
        // transaction execution, nonce included.
        let tx_ctx = TxContext::new_from_components(
            &transaction_signer,
            &transaction_digest,
            epoch_id,
            epoch_timestamp_ms,
            rgp,
            gas_price,
            gas_data.budget,
            sponsor,
            chain_identifier,
            gas_data.nonce(),
            protocol_config,
        );
        let tx_ctx = Rc::new(RefCell::new(tx_ctx));

        let mut temporary_store = TemporaryStore::new(
            store,
            aggregated_authenticator_input_objects.into_inner(),
            vec![],
            transaction_digest,
            protocol_config,
            *epoch_id,
        );

        // The authenticators share one gas limit, so what each of them finds
        // left depends on the order they run in.
        let mut authenticators = authenticators;
        if protocol_config.enable_validator_attestation() {
            move_gas_owner_authenticator_first(&mut authenticators, gas_data.owner);
        }

        // Run each authenticator in sequence; return on first failure.
        let (authentication_execution_result, ()) =
            with_max_auth_gas(protocol_config, &mut gas_charger, |gas_charger| {
                let result = authenticators.into_iter().try_for_each(
                    |(authenticator, authenticator_function_ref, authenticator_input_objects)| {
                        match authenticator_function_ref {
                            AuthenticatorFunctionRef::V1(authenticator_function_ref_v1) => {
                                authenticate_transaction_inner(
                                    &mut temporary_store,
                                    protocol_config,
                                    metrics.clone(),
                                    gas_charger,
                                    authenticator,
                                    authenticator_function_ref_v1,
                                    &authenticator_input_objects.into_inner(),
                                    transaction_kind.clone(),
                                    transaction_digest,
                                    auth_context_data.clone(),
                                    tx_ctx.clone(),
                                    trace_builder_opt,
                                    move_vm,
                                )
                            }
                        }
                    },
                );
                (result, ())
            });

        let result = report_authentication_error(authentication_execution_result, protocol_config);
        (gas_charger.into_gas_status(), result)
    }

    /// Executes a single authenticator against the transaction.
    ///
    /// A built-in authenticator is executed as a call to its private Move
    /// function, in the `PrivateCall` execution mode; a custom one as a Move
    /// call to its `#[authenticator]` function.
    ///
    /// Returns an error on the first failure; an empty value on success.
    ///
    /// # Panics
    ///
    /// Panics if `transaction_kind` is not a programmable transaction, or if
    /// the module or function name in `authenticator_function_ref` is not a
    /// valid Move identifier.
    #[instrument(name = "tx_validate", level = "debug", skip_all)]
    fn authenticate_transaction_inner(
        temporary_store: &mut TemporaryStore<'_>,
        // Configuration
        protocol_config: &ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        // Gas related
        gas_charger: &mut GasCharger,
        // Authenticator
        authenticator: MoveAuthenticator,
        authenticator_function_ref: AuthenticatorFunctionRefV1,
        authenticator_input_objects: &InputObjects,
        // Transaction
        transaction_kind: TransactionKind,
        transaction_digest: TransactionDigest,
        auth_context_data: AuthContextData,
        tx_ctx: Rc<RefCell<TxContext>>,
        // Tracing
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
        // VM
        move_vm: &Arc<MoveVM>,
    ) -> Result<<execution_mode::Authentication as ExecutionMode>::ExecutionResults, ExecutionError>
    {
        // Check the preconditions.
        debug_assert!(
            transaction_kind.is_programmable(),
            "Only programmable transactions are allowed"
        );
        debug_assert!(
            authenticator_input_objects
                .mutable_inputs()
                .keys()
                .copied()
                .collect::<HashSet<_>>()
                .is_empty(),
            "No mutable inputs are allowed"
        );
        debug_assert!(
            authenticator.receiving_objects().is_empty(),
            "No receiving inputs are allowed"
        );

        let contains_deleted_input = authenticator_input_objects.contains_deleted_objects();
        let cancelled_objects = authenticator_input_objects.get_cancelled_objects();

        // Prepare the authentication context.
        let auth_ctx = {
            let TransactionKind::Programmable(ptb) = &transaction_kind else {
                unreachable!("Only programmable transactions are allowed");
            };
            AuthContext::new_from_components(
                authenticator.digest().into(),
                auth_context_data.sender_auth_digest,
                auth_context_data.sponsor_auth_digest,
                auth_context_data
                    .sender_authenticator_function_ref
                    .and_then(Into::into),
                auth_context_data
                    .sponsor_authenticator_function_ref
                    .and_then(Into::into),
                ptb,
                auth_context_data.transaction_data_bytes,
            )
        };
        let auth_ctx = Rc::new(RefCell::new(auth_ctx));

        // Store the authentication context in the temporary store.
        // It will be added to the authentication's parameter list later, just before
        // execution.
        temporary_store.store_auth_context(auth_ctx);

        // Execute the authentication.
        let authentication_execution_result =
            if builtin_authenticator_functions::is_builtin_authenticator_function_ref(
                &authenticator_function_ref,
            ) {
                execute_builtin_authenticator_call(
                    temporary_store,
                    authenticator,
                    authenticator_function_ref,
                    gas_charger,
                    tx_ctx,
                    move_vm,
                    protocol_config,
                    metrics,
                    contains_deleted_input,
                    cancelled_objects,
                    trace_builder_opt,
                )
            } else {
                execute_authenticator_move_call(
                    temporary_store,
                    authenticator,
                    authenticator_function_ref,
                    gas_charger,
                    tx_ctx,
                    move_vm,
                    protocol_config,
                    metrics,
                    false,
                    contains_deleted_input,
                    cancelled_objects,
                    trace_builder_opt,
                )
            };

        // Check the authentication result.
        let authentication_execution_status = if let Err(error) = &authentication_execution_result {
            elaborate_error_logs(error, transaction_digest)
        } else {
            ExecutionStatus::Success
        };

        #[skip_checked_arithmetic]
        trace!(
            tx_digest = ?transaction_digest,
            computation_gas_cost = gas_charger.summary().gas_used(),
            "Finished authenticator execution of transaction with status {:?}",
            authentication_execution_status
        );

        authentication_execution_result
    }

    /// Executes a built-in authenticator as a call to its private Move
    /// function in `builtin_authenticator_functions`, in the `PrivateCall`
    /// execution mode.
    ///
    /// Like [`execute_authenticator_move_call`], it charges gas only for the
    /// Move function execution and returns only the execution results.
    #[instrument(name = "auth_builtin_execute", level = "debug", skip_all)]
    fn execute_builtin_authenticator_call(
        temporary_store: &mut TemporaryStore<'_>,
        authenticator: MoveAuthenticator,
        authenticator_function_ref: AuthenticatorFunctionRefV1,
        gas_charger: &mut GasCharger,
        tx_ctx: Rc<RefCell<TxContext>>,
        move_vm: &Arc<MoveVM>,
        protocol_config: &ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        contains_deleted_input: bool,
        cancelled_objects: Option<(CancelledObjects, Version)>,
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> Result<<execution_mode::Authentication as ExecutionMode>::ExecutionResults, ExecutionError>
    {
        // It must NOT charge gas for reading the Move authenticator input objects from
        // the storage. It will be done later during the transaction execution.
        // A failed transaction dependency is checked with the transaction's
        // inputs after authentication, so none is checked here.
        run_inputs_checks(
            protocol_config,
            false,
            contains_deleted_input,
            cancelled_objects,
            None,
        )
        .and_then(|()| {
            let builtin_authenticator_call = setup_builtin_authenticator_call(
                temporary_store,
                authenticator,
                authenticator_function_ref,
            )?;
            // The built-in authenticator function is private, so it is called
            // in the `PrivateCall` mode.
            programmable_transactions::execution::execute::<execution_mode::PrivateCall>(
                protocol_config,
                metrics,
                move_vm,
                temporary_store,
                tx_ctx,
                gas_charger,
                builtin_authenticator_call,
                trace_builder_opt,
            )
            .map_err(|(e, _)| e)
            .and_then(|(ok_result, _timings)| {
                temporary_store.check_move_authenticator_results_consistency()?;
                Ok(ok_result)
            })
        })
    }

    /// Executes an authentication move call by processing the specified
    /// `ProgrammableTransaction`, running the main execution logic.
    /// Similarly to `execute_transaction`, this function handles certain error
    /// conditions such as denied certificate, deleted input objects failed
    /// consistency checks.
    ///
    /// Gas costs are managed through the `GasCharger` argument and charged only
    /// for authentication move function execution.
    ///
    /// Returns only the execution results.
    #[instrument(name = "auth_execute", level = "debug", skip_all)]
    fn execute_authenticator_move_call(
        temporary_store: &mut TemporaryStore<'_>,
        authenticator: MoveAuthenticator,
        authenticator_function_ref: AuthenticatorFunctionRefV1,
        gas_charger: &mut GasCharger,
        tx_ctx: Rc<RefCell<TxContext>>,
        move_vm: &Arc<MoveVM>,
        protocol_config: &ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        deny_cert: bool,
        contains_deleted_input: bool,
        cancelled_objects: Option<(CancelledObjects, Version)>,
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> Result<<execution_mode::Authentication as ExecutionMode>::ExecutionResults, ExecutionError>
    {
        // It must NOT charge gas for reading the Move authenticator input objects from
        // the storage. It will be done later during the transaction execution.
        // Then execute the authentication.
        // A failed transaction dependency is checked with the transaction's
        // inputs after authentication, so none is checked here.
        run_inputs_checks(
            protocol_config,
            deny_cert,
            contains_deleted_input,
            cancelled_objects,
            None,
        )
        .and_then(|()| {
            let authenticator_move_call =
                setup_authenticator_move_call(authenticator, authenticator_function_ref)?;
            programmable_transactions::execution::execute::<execution_mode::Authentication>(
                protocol_config,
                metrics.clone(),
                move_vm,
                temporary_store,
                tx_ctx,
                gas_charger,
                authenticator_move_call,
                trace_builder_opt,
            )
            .map_err(|(e, _)| e)
            .and_then(|(ok_result, _timings)| {
                temporary_store.check_move_authenticator_results_consistency()?;
                Ok(ok_result)
            })
        })
    }

    /// When enabled by the protocol config, report a failure of the Move
    /// authentication as a distinct
    /// [`ExecutionErrorKind::MoveAuthentication`], dropping the
    /// authenticator's internal command index so it is not attributed to a
    /// command of the programmable transaction.
    fn report_authentication_error<T>(
        authentication_execution_result: Result<T, ExecutionError>,
        protocol_config: &ProtocolConfig,
    ) -> Result<T, ExecutionError> {
        if protocol_config.report_move_authentication_error() {
            authentication_execution_result.map_err(ExecutionError::into_move_authentication_error)
        } else {
            authentication_execution_result
        }
    }

    /// Construct a PTB with a single move call. This calls the authenticator
    /// function found in `AuthenticatorFunctionRef`. The inputs for the
    /// function are found in `MoveAuthenticator`.
    /// `MoveAuthenticator::object_to_authenticate` is added as the first
    /// argument to the created PTB, followed by all arguments in
    /// `MoveAuthenticator::call_args`.
    ///
    /// # Panics
    ///
    /// Panics if the module or function name in `authenticator_function_ref`
    /// is not a valid Move identifier.
    fn setup_authenticator_move_call(
        authenticator: MoveAuthenticator,
        authenticator_function_ref: AuthenticatorFunctionRefV1,
    ) -> Result<ProgrammableTransaction, ExecutionError> {
        let mut builder = ProgrammableTransactionBuilder::new();

        let mut args = vec![authenticator.object_to_authenticate().to_owned()];
        args.extend(authenticator.call_args().to_owned());

        let res = builder.move_call(
            authenticator_function_ref.package,
            Identifier::new(authenticator_function_ref.module.clone()).expect(
                "`AuthenticatorFunctionRefV1::module` is expected to be a valid `Identifier`",
            ),
            Identifier::new(authenticator_function_ref.function).expect(
                "`AuthenticatorFunctionRefV1::function` is expected to be a valid `Identifier`",
            ),
            authenticator.type_args().to_vec(),
            args,
        );

        assert_invariant!(
            res.is_ok(),
            "Unable to generate an account authenticator call transaction!"
        );

        Ok(builder.finish())
    }

    /// Construct a PTB with a single call to the built-in authenticator
    /// function found in `AuthenticatorFunctionRef`, instantiated with the
    /// type of `MoveAuthenticator::object_to_authenticate` followed by
    /// `MoveAuthenticator::type_args`. As in `setup_authenticator_move_call`,
    /// `MoveAuthenticator::object_to_authenticate` is the first argument,
    /// followed by all arguments in `MoveAuthenticator::call_args`.
    ///
    /// # Panics
    ///
    /// Panics if the module or function name in `authenticator_function_ref`
    /// is not a valid Move identifier.
    fn setup_builtin_authenticator_call(
        temporary_store: &TemporaryStore<'_>,
        authenticator: MoveAuthenticator,
        authenticator_function_ref: AuthenticatorFunctionRefV1,
    ) -> Result<ProgrammableTransaction, ExecutionError> {
        let account_type = authenticator
            .object_to_authenticate_components()
            .ok()
            .and_then(|(account_id, _, _)| temporary_store.read_object(&account_id))
            .and_then(|account| account.struct_tag());
        let Some(account_type) = account_type else {
            invariant_violation!(
                "the account object to authenticate should be a loaded Move object"
            )
        };

        let mut builder = ProgrammableTransactionBuilder::new();

        let mut type_args = vec![TypeTag::Struct(Box::new(account_type))];
        type_args.extend(authenticator.type_args().to_owned());

        let mut args = vec![authenticator.object_to_authenticate().to_owned()];
        args.extend(authenticator.call_args().to_owned());

        let res = builder.move_call(
            authenticator_function_ref.package,
            Identifier::new(authenticator_function_ref.module).expect(
                "`AuthenticatorFunctionRefV1::module` is expected to be a valid `Identifier`",
            ),
            Identifier::new(authenticator_function_ref.function).expect(
                "`AuthenticatorFunctionRefV1::function` is expected to be a valid `Identifier`",
            ),
            type_args,
            args,
        );

        assert_invariant!(
            res.is_ok(),
            "Unable to generate a built-in authenticator call transaction!"
        );

        Ok(builder.finish())
    }
}
