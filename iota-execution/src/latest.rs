// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{cell::RefCell, collections::HashSet, path::PathBuf, rc::Rc, sync::Arc};

use iota_adapter_latest::{
    adapter::{new_move_vm, run_metered_move_bytecode_verifier},
    execution_engine::{execute_genesis_state_update, execute_transaction_to_effects},
    execution_mode,
    move_authentication::{
        AuthenticatedTransaction, authenticate_then_execute_transaction_to_effects,
        authenticate_transaction, authenticate_transaction_v2,
    },
    type_layout_resolver::TypeLayoutResolver,
};
use iota_move_natives_latest::all_natives;
use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{
    Address, GasPayment, MoveAuthenticator, ProgrammableTransaction, TransactionDigest,
    TransactionEffects, TransactionKind,
};
use iota_types::{
    account_abstraction::authenticator_function::{
        AuthenticatorFunctionRef, MoveAuthenticatorsForExecution,
    },
    attestation::GasOwnerPays,
    auth_context::AuthContextData,
    base_types::TxContext,
    committee::EpochId,
    digests::ChainIdentifier,
    error::{ExecutionError, IotaError, IotaResult},
    execution::{AuthenticateThenExecuteOutput, ExecutionResult, ExecutionTiming, TypeLayoutStore},
    gas::IotaGasStatus,
    inner_temporary_store::InnerTemporaryStore,
    layout_resolver::LayoutResolver,
    metrics::{BytecodeVerifierMetrics, LimitsMetrics},
    move_package::ProtocolBuildConfig,
    storage::BackingStore,
    transaction::CheckedInputObjects,
};
use iota_verifier_latest::meter::IotaVerifierMeter;
use move_binary_format::CompiledModule;
use move_bytecode_verifier_meter::Meter;
use move_trace_format::format::MoveTraceBuilder;
use move_vm_config::verifier::{MeterConfig, VerifierConfig};
use move_vm_runtime_latest::move_vm::MoveVM;

use crate::{executor, verifier};

pub(crate) struct Executor(Arc<MoveVM>);

pub(crate) struct Verifier<'m> {
    config: VerifierConfig,
    metrics: &'m Arc<BytecodeVerifierMetrics>,
}

impl Executor {
    pub(crate) fn new(
        protocol_config: &ProtocolConfig,
        silent: bool,
        enable_profiler: Option<PathBuf>,
    ) -> Result<Self, IotaError> {
        Ok(Executor(Arc::new(new_move_vm(
            all_natives(silent, protocol_config),
            protocol_config,
            enable_profiler,
        )?)))
    }
}

impl<'m> Verifier<'m> {
    pub(crate) fn new(config: VerifierConfig, metrics: &'m Arc<BytecodeVerifierMetrics>) -> Self {
        Verifier { config, metrics }
    }
}

impl executor::Executor for Executor {
    fn execute_transaction_to_effects(
        &self,
        store: &dyn BackingStore,
        protocol_config: &ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        enable_expensive_checks: bool,
        certificate_deny_set: &HashSet<TransactionDigest>,
        chain_identifier: ChainIdentifier,
        epoch_id: &EpochId,
        epoch_timestamp_ms: u64,
        input_objects: CheckedInputObjects,
        gas_data: GasPayment,
        gas_status: IotaGasStatus,
        transaction_kind: TransactionKind,
        transaction_signer: Address,
        transaction_digest: TransactionDigest,
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> (
        InnerTemporaryStore,
        IotaGasStatus,
        TransactionEffects,
        Vec<ExecutionTiming>,
        Result<(), ExecutionError>,
    ) {
        execute_transaction_to_effects::<execution_mode::Normal>(
            store,
            input_objects,
            gas_data,
            gas_status,
            transaction_kind,
            transaction_signer,
            transaction_digest,
            &self.0,
            chain_identifier,
            epoch_id,
            epoch_timestamp_ms,
            protocol_config,
            metrics,
            enable_expensive_checks,
            certificate_deny_set,
            trace_builder_opt,
        )
    }

    fn dev_inspect_transaction(
        &self,
        store: &dyn BackingStore,
        protocol_config: &ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        enable_expensive_checks: bool,
        certificate_deny_set: &HashSet<TransactionDigest>,
        chain_identifier: ChainIdentifier,
        epoch_id: &EpochId,
        epoch_timestamp_ms: u64,
        input_objects: CheckedInputObjects,
        gas_data: GasPayment,
        gas_status: IotaGasStatus,
        transaction_kind: TransactionKind,
        transaction_signer: Address,
        transaction_digest: TransactionDigest,
        skip_all_checks: bool,
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> (
        InnerTemporaryStore,
        IotaGasStatus,
        TransactionEffects,
        Result<Vec<ExecutionResult>, ExecutionError>,
    ) {
        let (inner_temp_store, gas_status, effects, _timings, result) = if skip_all_checks {
            execute_transaction_to_effects::<execution_mode::DevInspect<true>>(
                store,
                input_objects,
                gas_data,
                gas_status,
                transaction_kind,
                transaction_signer,
                transaction_digest,
                &self.0,
                chain_identifier,
                epoch_id,
                epoch_timestamp_ms,
                protocol_config,
                metrics,
                enable_expensive_checks,
                certificate_deny_set,
                trace_builder_opt,
            )
        } else {
            execute_transaction_to_effects::<execution_mode::DevInspect<false>>(
                store,
                input_objects,
                gas_data,
                gas_status,
                transaction_kind,
                transaction_signer,
                transaction_digest,
                &self.0,
                chain_identifier,
                epoch_id,
                epoch_timestamp_ms,
                protocol_config,
                metrics,
                enable_expensive_checks,
                certificate_deny_set,
                trace_builder_opt,
            )
        };
        (inner_temp_store, gas_status, effects, result)
    }

    fn authenticate_then_execute_transaction_to_effects(
        &self,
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
    ) -> AuthenticateThenExecuteOutput<()> {
        authenticate_then_execute_transaction_to_effects::<execution_mode::Normal>(
            store,
            protocol_config,
            metrics,
            enable_expensive_checks,
            certificate_deny_set,
            chain_identifier,
            epoch_id,
            epoch_timestamp_ms,
            gas_data,
            gas_status,
            authenticators,
            authenticator_and_transaction_input_objects,
            gas_owner_pays,
            transaction_kind,
            transaction_signer,
            transaction_digest,
            auth_context_data,
            trace_builder_opt,
            &self.0,
        )
    }

    fn authenticate_transaction_v2<'a>(
        &'a self,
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
    ) -> Box<dyn executor::AuthenticatedTransaction + 'a> {
        Box::new(authenticate_transaction_v2(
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
            &self.0,
        ))
    }

    fn authenticate_transaction(
        &self,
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
        move_authenticators: Vec<(
            MoveAuthenticator,
            AuthenticatorFunctionRef,
            CheckedInputObjects,
        )>,
        aggregated_authenticator_input_objects: CheckedInputObjects,
        // Transaction
        authenticated_transaction_kind: TransactionKind,
        authenticated_transaction_signer: Address,
        authenticated_transaction_digest: TransactionDigest,
        auth_context_data: AuthContextData,
        // Tracing
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> (IotaGasStatus, Result<(), ExecutionError>) {
        authenticate_transaction(
            store,
            protocol_config,
            metrics,
            chain_identifier,
            epoch_id,
            epoch_timestamp_ms,
            gas_data,
            gas_status,
            move_authenticators,
            aggregated_authenticator_input_objects,
            authenticated_transaction_kind,
            authenticated_transaction_signer,
            authenticated_transaction_digest,
            auth_context_data,
            trace_builder_opt,
            &self.0,
        )
    }

    fn update_genesis_state(
        &self,
        store: &dyn BackingStore,
        protocol_config: &ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        tx_context: Rc<RefCell<TxContext>>,
        input_objects: CheckedInputObjects,
        pt: ProgrammableTransaction,
    ) -> Result<InnerTemporaryStore, ExecutionError> {
        execute_genesis_state_update(
            store,
            protocol_config,
            metrics,
            &self.0,
            tx_context,
            input_objects,
            pt,
        )
    }

    fn type_layout_resolver<'r, 'vm: 'r, 'store: 'r>(
        &'vm self,
        store: Box<dyn TypeLayoutStore + 'store>,
    ) -> Box<dyn LayoutResolver + 'r> {
        Box::new(TypeLayoutResolver::new(&self.0, store))
    }
}

impl executor::AuthenticatedTransaction for AuthenticatedTransaction<'_> {
    fn authentication_result(&self) -> Result<(), &ExecutionError> {
        AuthenticatedTransaction::authentication_result(self)
    }

    fn execute_to_effects(
        self: Box<Self>,
        certificate_deny_set: &HashSet<TransactionDigest>,
        gas_owner_pays: Option<&GasOwnerPays<'_>>,
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> AuthenticateThenExecuteOutput<()> {
        AuthenticatedTransaction::execute_to_effects::<execution_mode::Normal>(
            *self,
            certificate_deny_set,
            gas_owner_pays,
            trace_builder_opt,
        )
    }
}

impl verifier::Verifier for Verifier<'_> {
    fn meter(&self, config: MeterConfig) -> Box<dyn Meter> {
        Box::new(IotaVerifierMeter::new(config))
    }

    fn deprecate_global_storage_ops(&self) -> bool {
        self.config.deprecate_global_storage_ops
    }

    fn meter_compiled_modules(
        &mut self,
        protocol_config: &ProtocolConfig,
        modules: &[CompiledModule],
        meter: &mut dyn Meter,
    ) -> IotaResult<()> {
        run_metered_move_bytecode_verifier(
            modules,
            &self.config,
            meter,
            self.metrics,
            &ProtocolBuildConfig::from(protocol_config),
        )
    }
}
