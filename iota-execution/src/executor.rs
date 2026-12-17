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
    attestation::GasOwnerPays,
    auth_context::AuthContextData,
    base_types::TxContext,
    committee::EpochId,
    digests::ChainIdentifier,
    error::ExecutionError,
    execution::{AuthenticateThenExecuteOutput, ExecutionResult, ExecutionTiming, TypeLayoutStore},
    gas::IotaGasStatus,
    inner_temporary_store::InnerTemporaryStore,
    layout_resolver::LayoutResolver,
    metrics::LimitsMetrics,
    storage::BackingStore,
    transaction::CheckedInputObjects,
};
use move_trace_format::format::MoveTraceBuilder;

/// A transaction whose Move authenticators have run, through
/// [`Executor::authenticate_transaction_v2`], and whose body has not.
pub trait AuthenticatedTransaction {
    /// The result of the authenticators: the error of the first that failed,
    /// of the failure to resolve them, or of the transaction's cancellation.
    fn authentication_result(&self) -> Result<(), &ExecutionError>;

    /// Runs the transaction body as
    /// [`Executor::authenticate_then_execute_transaction_to_effects`] does
    /// after the authenticators, with the same meaning for
    /// `certificate_deny_set` and `gas_owner_pays`, and produces the effects.
    fn execute_to_effects(
        self: Box<Self>,
        certificate_deny_set: &HashSet<TransactionDigest>,
        gas_owner_pays: Option<&GasOwnerPays<'_>>,
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> AuthenticateThenExecuteOutput<()>;
}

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
        // wrapping `MoveAuthentication` status removed, and returns `None` when
        // the gas owner does not pay, otherwise the computation units of the
        // judge's re-run, zero without one, which the gas owner also pays under
        // `charge_gas_owner_for_judge_rerun`. When not called, or `None`, a gas
        // owner pays only if it authorized the transaction.
        gas_owner_pays: Option<&GasOwnerPays<'_>>,
        // Transaction
        transaction_kind: TransactionKind,
        transaction_signer: Address,
        transaction_digest: TransactionDigest,
        // BCS-serialized `Transaction` bytes for the auth context.
        auth_context_data: AuthContextData,
        // Tracing
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> AuthenticateThenExecuteOutput<()>;

    /// Runs the Move authenticators as
    /// [`Self::authenticate_then_execute_transaction_to_effects`] does before
    /// the transaction body, and returns the transaction ready for its body.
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
        // Fails the transaction before any authenticator runs when resolution
        // failed.
        authenticators: MoveAuthenticatorsForExecution,
        authenticator_and_transaction_input_objects: CheckedInputObjects,
        // Transaction
        transaction_kind: TransactionKind,
        transaction_signer: Address,
        transaction_digest: TransactionDigest,
        // BCS-serialized `Transaction` bytes for the auth context.
        auth_context_data: AuthContextData,
        // Tracing
        trace_builder_opt: &mut Option<MoveTraceBuilder>,
    ) -> Box<dyn AuthenticatedTransaction + 'a>;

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
