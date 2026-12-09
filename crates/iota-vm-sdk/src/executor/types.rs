// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Public input / output types for the [`LocalVm`](super::LocalVm) surface.

use std::collections::BTreeMap;

use iota_config::transaction_deny_config::TransactionDenyConfig;
use iota_protocol_config::{Chain, ProtocolVersion};
use iota_sdk_types::{
    BalanceChange, DeriveChangesError, Event, GasCostSummary, ObjectChange, ObjectId, Transaction,
    TransactionEffects, TransactionEvents,
};
use iota_types::{
    digests::{ChainIdentifier, get_mainnet_chain_identifier, get_testnet_chain_identifier},
    error::{ExecutionError, IotaError, IotaResult},
    layout_resolver::LayoutResolver,
    object::Object,
    storage::{BackingPackageStore, PackageObject},
    transaction::TransactionAPI as _,
};
use move_binary_format::CompiledModule;
use move_bytecode_utils::module_cache::GetModule;
use move_core_types::{annotated_value::MoveValue, language_storage::ModuleId};

use crate::{
    VmSdkError,
    debug::{DebugArtifacts, DebugConfig},
    executor::LocalVm,
    store::StoreBackend,
};

/// The chain parameters a [`LocalVm`](super::LocalVm) needs.
///
/// Usually obtained from a node via `GrpcStore::fetch_chain_context` or
/// `GraphQLStore::fetch_chain_context`; construct it manually only for
/// offline runs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ChainContext {
    /// Protocol version the run should use; selects the protocol config.
    pub protocol_version: ProtocolVersion,
    /// Reference gas price for the epoch, in NANOS.
    pub reference_gas_price: u64,
    /// Epoch the transaction runs in.
    pub epoch_id: u64,
    /// Epoch start timestamp in milliseconds (the VM clock).
    pub epoch_timestamp_ms: u64,
    /// Digest of the chain's genesis checkpoint, which Move reads from the
    /// `TxContext`. Also selects the chain-specific protocol behaviour.
    pub chain_identifier: ChainIdentifier,
}

impl ChainContext {
    /// Start from the protocol version and chain. The epoch fields default to
    /// `0`; set them with the `with_*` methods.
    ///
    /// For [`Chain::Unknown`] the chain identifier is all zeros; set the real
    /// one with [`with_chain_identifier`](Self::with_chain_identifier).
    pub fn new(protocol_version: ProtocolVersion, chain: Chain) -> Self {
        let chain_identifier = match chain {
            Chain::Mainnet => get_mainnet_chain_identifier(),
            Chain::Testnet => get_testnet_chain_identifier(),
            Chain::Unknown => ChainIdentifier::default(),
        };
        Self {
            protocol_version,
            reference_gas_price: 0,
            epoch_id: 0,
            epoch_timestamp_ms: 0,
            chain_identifier,
        }
    }

    /// Set the chain identifier of a chain other than mainnet or testnet. It
    /// also selects the protocol config, replacing the chain given to
    /// [`new`](Self::new).
    #[must_use]
    pub fn with_chain_identifier(mut self, chain_identifier: ChainIdentifier) -> Self {
        self.chain_identifier = chain_identifier;
        self
    }

    /// Set the reference gas price for the epoch, in NANOS.
    #[must_use]
    pub fn with_reference_gas_price(mut self, reference_gas_price: u64) -> Self {
        self.reference_gas_price = reference_gas_price;
        self
    }

    /// Set the epoch the transaction runs in.
    #[must_use]
    pub fn with_epoch_id(mut self, epoch_id: u64) -> Self {
        self.epoch_id = epoch_id;
        self
    }

    /// Set the epoch start timestamp in milliseconds (the VM clock).
    #[must_use]
    pub fn with_epoch_timestamp_ms(mut self, epoch_timestamp_ms: u64) -> Self {
        self.epoch_timestamp_ms = epoch_timestamp_ms;
        self
    }
}

/// How a transaction is run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ExecutionMode {
    /// Relaxed Move VM checks; the store is never modified.
    DevInspect,
    /// Full sign-time checks; the store is never modified. The default.
    ///
    /// Object references in the transaction (gas payments and owned inputs)
    /// are resolved against whatever versions the store holds, so a stale
    /// version or digest that a node would reject at signing time still runs
    /// here.
    #[default]
    DryRun,
    /// Full sign-time checks; on success, effects are applied back to the
    /// store and [`ExecutionResult::committed`] is `true`.
    ///
    /// Requires a real gas payment — a gasless transaction is rejected rather
    /// than funded with the mock simulation coin, since its effects would be
    /// committed.
    ///
    /// A transaction that aborts commits nothing — not even the gas charge — so
    /// across multiple runs the store does not reflect a node's post-abort
    /// state.
    ///
    /// A transaction dependency is assumed to have succeeded, since the store
    /// keeps no executed transactions. A dependent of a transaction that
    /// failed therefore runs its commands and commits its writes here, where a
    /// node fails it with `TransactionDependencyFailed` without running any
    /// command.
    Execute,
}

/// The outcome of signature verification for a run.
#[derive(Debug)]
#[non_exhaustive]
pub enum SignatureStatus {
    /// No signature was supplied (unsigned
    /// [`LocalVm::execute`](super::LocalVm::execute)).
    NotChecked,
    /// Signatures verified successfully. For a
    /// [`MoveAuthenticator`](iota_sdk_types::MoveAuthenticator)
    /// this means the authenticator function did not abort during execution.
    Verified,
    /// Signature verification failed.
    Failed(crate::error::SignatureError),
}

impl SignatureStatus {
    pub(crate) fn from_authentication(
        outcome: Result<(), iota_types::error::ExecutionError>,
    ) -> Self {
        match outcome {
            Ok(()) => Self::Verified,
            Err(e) => Self::Failed(crate::error::SignatureError::new(e)),
        }
    }
}

/// Options for a single run.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ExecuteOptions {
    pub mode: ExecutionMode,
    pub debug: DebugConfig,
    /// Deny-list configuration applied during preparation. Defaults to an
    /// empty deny-list; set it to the target network's configuration to match
    /// a live validator's deny checks.
    pub deny_config: TransactionDenyConfig,
    /// Whether to run the regulated-coin deny-list check (a validator's
    /// `check_coin_deny_list_v1`) during preparation. Off by default: it does a
    /// store lookup per coin type in the transaction, so it is opt-in and only
    /// meaningful when the store holds the on-chain `DenyList`. Distinct from
    /// [`deny_config`](Self::deny_config), which is the operator's local
    /// policy.
    pub check_coin_deny_list: bool,
}

impl ExecuteOptions {
    /// Dev-inspect mode (relaxed checks).
    pub fn dev_inspect() -> Self {
        Self {
            mode: ExecutionMode::DevInspect,
            ..Self::default()
        }
    }

    /// Dry-run mode (full checks, no commit).
    pub fn dry_run() -> Self {
        Self {
            mode: ExecutionMode::DryRun,
            ..Self::default()
        }
    }

    /// Execute mode (full checks, commit on success).
    pub fn execute() -> Self {
        Self {
            mode: ExecutionMode::Execute,
            ..Self::default()
        }
    }

    /// Attach a [`DebugConfig`] to capture a gas profile and/or an execution
    /// trace.
    #[must_use]
    pub fn with_debug(mut self, cfg: DebugConfig) -> Self {
        self.debug = cfg;
        self
    }

    /// Set the deny-list configuration applied during preparation.
    #[must_use]
    pub fn with_deny_config(mut self, deny_config: TransactionDenyConfig) -> Self {
        self.deny_config = deny_config;
        self
    }

    /// Enable the regulated-coin deny-list check during preparation. Requires
    /// the on-chain `DenyList` object in the store to have any effect; see
    /// [`check_coin_deny_list`](Self::check_coin_deny_list).
    #[must_use]
    pub fn with_coin_deny_list_check(mut self) -> Self {
        self.check_coin_deny_list = true;
        self
    }
}

/// The engine's per-PTB-command result `(mutable_reference_outputs,
/// return_values)`.
pub type CommandResult = iota_types::execution::ExecutionResult;

/// The full result of a run.
#[derive(Debug)]
#[non_exhaustive]
pub struct ExecutionResult {
    /// The transaction as it ran, with whatever it left unset filled in — in
    /// particular the gas payment, which is the mock coin of
    /// [`mock_gas_id`](Self::mock_gas_id) for a gas-less run. Callers reporting
    /// the transaction back should use this rather than the one they passed in.
    pub transaction: Transaction,
    /// The transaction effects (object changes, gas, status digest).
    pub effects: TransactionEffects,
    /// Emitted events, if the run produced any.
    pub events: Option<TransactionEvents>,
    /// Per-PTB-command `(mutable_reference_outputs, return_values)`.
    ///
    /// Empty for `MoveAuthenticator`-signed runs (the authenticator engine
    /// entry point does not return per-command results) and for failed runs
    /// (the engine reports them only for a successful execution).
    pub command_results: Vec<CommandResult>,
    /// Why the run failed, with more detail than
    /// [`status`](Self::status) carries — in particular its
    /// [`source`](iota_types::error::ExecutionError::source), which is what a
    /// node reports as a dry run's execution error source. `None` for a run
    /// that succeeded.
    pub execution_error: Option<ExecutionError>,
    /// Objects read as inputs to the run: the transaction's own inputs, plus
    /// the pre-transaction versions of objects the run loaded at runtime
    /// (dynamic fields, received objects) where the store still holds them.
    pub input_objects: Vec<Object>,
    /// Objects written by the run (created or mutated).
    pub output_objects: Vec<Object>,
    /// Gas ledger for the run (computation / storage / rebate).
    pub gas_summary: GasCostSummary,
    /// The gas price a node would suggest: the epoch's reference gas price for
    /// a transaction with no mutable shared inputs, where no congestion can
    /// apply. `None` when it has one — their congestion is tracked only by a
    /// node, so no suggestion can be derived here.
    pub suggested_gas_price: Option<u64>,
    /// Id of the mock gas coin minted for a gas-less transaction, if any.
    pub mock_gas_id: Option<ObjectId>,
    /// The Move-level execution status (success or abort).
    pub status: iota_sdk_types::ExecutionStatus,
    /// The outcome of signature verification for the run.
    pub signature_status: SignatureStatus,
    /// `true` if and only if [`ExecutionMode::Execute`] ran successfully and
    /// the effects were applied back to the store.
    pub committed: bool,
    /// Captured debug artifacts (profile / trace), if requested.
    pub debug: Option<DebugArtifacts>,
}

impl ExecutionResult {
    /// The run's balance changes per owner and coin type, in the shape a node
    /// reports them: only the gas charge for a failed run, and the mock gas
    /// coin of a gas-less run excluded.
    pub fn balance_changes(&self) -> Result<Vec<BalanceChange>, DeriveChangesError> {
        self.effects.as_v1().balance_changes(
            self.input_objects.iter().map(|o| &**o),
            self.output_objects.iter().map(|o| &**o),
            self.mock_gas_id,
        )
    }

    /// The run's object changes, in the shape a node reports them.
    pub fn object_changes(&self) -> Result<Vec<ObjectChange>, DeriveChangesError> {
        self.effects.as_v1().object_changes(
            self.transaction.sender(),
            self.input_objects.iter().map(|o| &**o),
            self.output_objects.iter().map(|o| &**o),
        )
    }

    /// Resolves Move modules as this run saw them: packages the run published
    /// first, then `vm`'s store. A run that is not committed leaves what it
    /// published out of the store, so resolving through `vm` alone cannot
    /// decode events or inputs typed by a package the run created.
    ///
    /// Published packages are matched by storage id. A package the run
    /// upgraded keeps its original runtime address, so its modules resolve
    /// from the store's earlier version instead.
    pub fn module_resolver<'a>(&'a self, vm: &'a LocalVm) -> ExecutionModuleResolver<'a> {
        ExecutionModuleResolver {
            published: self
                .output_objects
                .iter()
                .filter(|object| object.data.as_opt_package().is_some())
                .map(|object| (object.id(), object))
                .collect(),
            vm,
        }
    }

    /// A type-layout resolver over the same packages as
    /// [`module_resolver`](Self::module_resolver): the run's own published
    /// packages first, then `vm`'s store.
    ///
    /// # Errors
    ///
    /// Returns [`VmSdkError`] when the executor cannot be built.
    pub fn layout_resolver<'a>(
        &'a self,
        vm: &'a LocalVm,
    ) -> Result<Box<dyn LayoutResolver + 'a>, VmSdkError> {
        Ok(vm
            .cached_executor()?
            .type_layout_resolver(Box::new(self.module_resolver(vm))))
    }
}

/// Module resolver for one execution, built with
/// [`ExecutionResult::module_resolver`].
pub struct ExecutionModuleResolver<'a> {
    published: BTreeMap<ObjectId, &'a Object>,
    vm: &'a LocalVm,
}

impl BackingPackageStore for ExecutionModuleResolver<'_> {
    fn get_package_object(&self, package_id: &ObjectId) -> IotaResult<Option<PackageObject>> {
        match self.published.get(package_id) {
            Some(object) => Ok(Some(PackageObject::new((*object).clone()))),
            None => StoreBackend::new(self.vm.store()).get_package_object(package_id),
        }
    }
}

impl GetModule for ExecutionModuleResolver<'_> {
    type Error = IotaError;
    type Item = CompiledModule;

    fn get_module_by_id(&self, id: &ModuleId) -> Result<Option<Self::Item>, Self::Error> {
        let package_id = ObjectId::new(id.address().into_bytes());
        let published = self
            .published
            .get(&package_id)
            .and_then(|object| object.data.as_opt_package());
        let Some(package) = published else {
            return self.vm.get_module_by_id(id);
        };
        let name = iota_types::iota_sdk_types_conversions::identifier_core_to_sdk(id.name());
        package
            .serialized_module_map()
            .get(&name)
            .map(|bytes| {
                CompiledModule::deserialize_with_defaults(bytes).map_err(|e| {
                    IotaError::ModuleDeserializationFailure {
                        error: e.to_string(),
                    }
                })
            })
            .transpose()
    }
}

/// A Move event paired with its decoded payload.
#[derive(Debug)]
#[non_exhaustive]
pub struct DecodedEvent {
    /// The event as emitted: package, module, sender, type, and raw contents.
    pub event: Event,
    /// The event contents decoded against their Move type.
    pub value: MoveValue,
}

#[cfg(test)]
mod tests {
    use iota_protocol_config::{Chain, ProtocolVersion};

    use super::ChainContext;

    #[test]
    fn new_sets_the_identifier_of_the_chain() {
        for chain in [Chain::Mainnet, Chain::Testnet, Chain::Unknown] {
            let ctx = ChainContext::new(ProtocolVersion::MAX, chain);
            assert_eq!(ctx.chain_identifier.chain(), chain);
        }
    }
}
