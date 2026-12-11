// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{cell::RefCell, collections::HashSet, rc::Rc, sync::Arc};

use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{
    Address, GasPayment, MoveAuthenticator, ProgrammableTransaction, TransactionDigest,
    TransactionEffects, TransactionKind,
};
use iota_types::{
    account_abstraction::authenticator_function::{
        AuthenticatorFunctionRef, MoveAuthenticatorsForExecution,
    },
    auth_context::AuthContextData,
    base_types::TxContext,
    committee::EpochId,
    digests::ChainIdentifier,
    error::{ExecutionError, ExecutionErrorKind},
    execution::{
        AuthenticateThenExecuteOutput, BeforeBody, ExecutionResult, ExecutionTiming,
        TypeLayoutStore,
    },
    gas::IotaGasStatus,
    inner_temporary_store::InnerTemporaryStore,
    layout_resolver::LayoutResolver,
    metrics::LimitsMetrics,
    storage::BackingStore,
    transaction::CheckedInputObjects,
};
use move_trace_format::format::MoveTraceBuilder;

/// Abstracts over access to the VM across versions of the execution layer.
pub trait Executor {
    fn execute_transaction_to_effects(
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
        // Transaction Inputs
        input_objects: CheckedInputObjects,
        // Gas related
        gas_data: GasPayment,
        gas_status: IotaGasStatus,
        // Transaction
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
    );

    fn dev_inspect_transaction(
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
        // Transaction Inputs
        input_objects: CheckedInputObjects,
        // Gas related
        gas_data: GasPayment,
        gas_status: IotaGasStatus,
        // Transaction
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
    );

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
        // Fails the transaction before any authenticator runs when resolution
        // failed.
        authenticators: MoveAuthenticatorsForExecution,
        authenticator_and_transaction_input_objects: CheckedInputObjects,
        // Decides whether the gas owner pays for a failed Move authentication,
        // under `enable_validator_attestation`; for a gas owner that authorized
        // the transaction, only under `refuted_attestation_charges_nobody`. Not
        // called for a cancellation at the consensus commit or an invariant
        // violation; a denied certificate is judged, since the deny list applies
        // after authentication. It gets the authentication error's kind, with a
        // wrapping `MoveAuthentication` status removed. When not called, or
        // `None`, a gas owner pays only if it authorized the transaction.
        gas_owner_pays: Option<&dyn Fn(&ExecutionErrorKind) -> bool>,
        // Called once the authenticators have passed, before the body runs.
        // Its error fails the transaction before the first command. Not called
        // when the authentication fails or the transaction is cancelled.
        before_body: Option<&mut BeforeBody<'_>>,
        // Transaction
        transaction_kind: TransactionKind,
        transaction_signer: Address,
        transaction_digest: TransactionDigest,
        // BCS-serialized `Transaction` bytes for the auth context.
        auth_context_data: AuthContextData,
        // Tracing
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> AuthenticateThenExecuteOutput<()>;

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
        authenticators: Vec<(
            MoveAuthenticator,
            AuthenticatorFunctionRef,
            CheckedInputObjects,
        )>,
        aggregated_authenticator_input_objects: CheckedInputObjects,
        // Transaction
        authenticated_transaction_kind: TransactionKind,
        authenticated_transaction_signer: Address,
        authenticated_transaction_digest: TransactionDigest,
        // BCS-serialized `Transaction` bytes for the auth context.
        auth_context_data: AuthContextData,
        // Tracing
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> (
        // The gas status the authentication was metered on.
        IotaGasStatus,
        Result<(), ExecutionError>,
    );

    fn update_genesis_state(
        &self,
        store: &dyn BackingStore,
        // Configuration
        protocol_config: &ProtocolConfig,
        metrics: Arc<LimitsMetrics>,
        // Genesis State
        tx_context: Rc<RefCell<TxContext>>,
        // Transaction
        input_objects: CheckedInputObjects,
        pt: ProgrammableTransaction,
    ) -> Result<InnerTemporaryStore, ExecutionError>;

    fn type_layout_resolver<'r, 'vm: 'r, 'store: 'r>(
        &'vm self,
        store: Box<dyn TypeLayoutStore + 'store>,
    ) -> Box<dyn LayoutResolver + 'r>;
}
