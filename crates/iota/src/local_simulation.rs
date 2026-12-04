// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Run transaction simulations locally through [`iota_vm_sdk::LocalVm`]
//! instead of the node's dry-run and dev-inspect endpoints.
//!
//! Objects and chain parameters are resolved on demand from the active env's
//! gRPC endpoint; execution itself happens in-process, against the same Move
//! engine a node uses. The results are assembled into the same
//! [`DryRunTransactionBlockResponse`] / [`DevInspectResults`] the node
//! returns, so they render through the same display code.
//!
//! The gas price defaults to the reference gas price the gRPC endpoint
//! reports, and a dry run's Move abort is rendered from the packages the run
//! fetched, so the run needs no JSON-RPC.
//!
//! Two checks a validator applies are out of reach here, so a transaction the
//! node rejects can still succeed locally: the operator's transaction
//! deny-list, and the network's signing verifier limits — this runs with an
//! empty deny-list and the default limits.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use iota_json_rpc_types::{
    DevInspectResults, DryRunTransactionBlockResponse, IotaExecutionStatus,
    IotaTransactionBlockData, IotaTransactionBlockEffects, IotaTransactionBlockEffectsAPI,
    IotaTransactionBlockEvents,
};
use iota_package_resolver::{
    Package, PackageStore, Resolver, error::Error as PackageResolverError,
};
use iota_sdk::wallet_context::WalletContext;
use iota_sdk_types::{
    Address, ExecutionStatus, MovePackage, ObjectData, ObjectId, ObjectReference, Transaction,
    TransactionKind,
};
use iota_types::{
    effects::TransactionEffectsAPI, gas::report_simulation_gas, transaction::TransactionAPI,
};
use iota_vm_sdk::{
    ChainContext, DebugConfig, ExecuteOptions, ExecutionResult, ExecutionTrace, InMemoryStore,
    LocalVm, ProfileOutput, ProfileSink, Store, grpc::GrpcStore,
};
use move_binary_format::CompiledModule;
use move_bytecode_source_map::utils::serialize_to_json_string;
use move_disassembler::disassembler::Disassembler;
use move_ir_types::location::Spanned;

use crate::{
    client_commands::{IotaClientCommandResult, estimate_gas_budget_from_gas_cost},
    displays::{DevInspectOutput, DryRunOutput},
};

/// Run a dry run locally and return the same
/// [`DryRunTransactionBlockResponse`] a node returns.
///
/// The run blocks the calling thread until it is done. Resolving an object
/// the run asks for needs a multi-threaded Tokio runtime.
pub(crate) async fn execute_local_dry_run(
    context: &WalletContext,
    signer: Address,
    kind: TransactionKind,
    gas_budget: Option<u64>,
    gas_price: Option<u64>,
    gas_payment: Vec<ObjectReference>,
    sponsor: Option<Address>,
    gas_profile: Option<Option<PathBuf>>,
    trace: Option<Option<PathBuf>>,
) -> Result<IotaClientCommandResult> {
    let (store, chain_context) = connect(context).await?;
    let vm = LocalVm::new(chain_context, store.clone())?;
    let (mut response, status) = run_dry_run(
        vm,
        &store,
        signer,
        kind,
        gas_budget,
        gas_price,
        gas_payment,
        sponsor,
        gas_profile,
        trace,
    )?;

    // Render a Move abort as the node does, from the packages the run fetched.
    // Like the node, this cannot see a package the run itself published.
    let resolver = Resolver::new(FetchedPackages(store.store()));
    let IotaTransactionBlockEffects::V1(effects) = &mut response.effects;
    effects.status = IotaExecutionStatus::from_native_with_clever_error(status, &resolver).await?;
    Ok(IotaClientCommandResult::DryRun(DryRunOutput {
        response,
        local: true,
    }))
}

/// Run a dev inspect locally and return the same [`DevInspectResults`] a node
/// returns.
///
/// The run blocks the calling thread until it is done. Resolving an object
/// the run asks for needs a multi-threaded Tokio runtime.
pub(crate) async fn execute_local_dev_inspect(
    context: &WalletContext,
    signer: Address,
    kind: TransactionKind,
    gas_budget: Option<u64>,
    gas_price: Option<u64>,
    gas_payment: Vec<ObjectReference>,
    sponsor: Option<Address>,
    gas_profile: Option<Option<PathBuf>>,
    trace: Option<Option<PathBuf>>,
) -> Result<IotaClientCommandResult> {
    let (store, chain_context) = connect(context).await?;
    let mut vm = LocalVm::new(chain_context, store.clone())?;
    // A zero budget or price is filled in by the run the same way the node's
    // dev-inspect fills it in, so neither is resolved here.
    let tx_data = Transaction::new_with_gas_coins_allow_sponsor(
        kind,
        signer,
        gas_payment,
        gas_budget.unwrap_or_default(),
        gas_price.unwrap_or_default(),
        sponsor.unwrap_or(signer),
    );
    let mut result = execute(
        &mut vm,
        &store,
        tx_data,
        ExecuteOptions::dev_inspect(),
        gas_profile,
        trace,
    )?;

    let return_values = match result.execution_error.take() {
        Some(error) => Err(error),
        None => Ok(std::mem::take(&mut result.command_results)),
    };
    let events = result.events.take().unwrap_or_default();
    let effects = result.effects.clone();
    let mut layout_resolver = result.layout_resolver(&vm)?;
    // The node's dev inspect converts the effects as-is, so a Move abort is
    // reported raw, unlike a dry run. The CLI does not ask for the raw
    // transaction or effects bytes.
    let response = DevInspectResults::new(
        effects,
        events,
        return_values,
        vec![],
        vec![],
        layout_resolver.as_mut(),
    )?;
    Ok(IotaClientCommandResult::DevInspect(DevInspectOutput {
        response,
        local: true,
    }))
}

/// Estimate a gas budget from a local dry run, as
/// [`estimate_gas_budget`](crate::client_commands::estimate_gas_budget) does
/// from a node's.
pub(crate) async fn estimate_local_gas_budget(
    context: &WalletContext,
    signer: Address,
    kind: TransactionKind,
) -> Result<u64> {
    let (store, chain_context) = connect(context).await?;
    let reference_gas_price = chain_context.reference_gas_price;
    let vm = LocalVm::new(chain_context, store.clone())?;
    let (response, _) = run_dry_run(
        vm,
        &store,
        signer,
        kind,
        None,
        None,
        Vec::new(),
        None,
        None,
        None,
    )?;
    Ok(estimate_gas_budget_from_gas_cost(
        response.effects.gas_cost_summary(),
        reference_gas_price,
    ))
}

async fn connect(context: &WalletContext) -> Result<(GrpcStore, ChainContext)> {
    let client = context.get_grpc_client().await.context(
        "local simulation needs a gRPC endpoint; set `grpc` for the active env in client.yaml",
    )?;
    let store = GrpcStore::new(client);
    let chain_context = store.fetch_chain_context().await?;
    Ok((store, chain_context))
}

struct FetchedPackages(InMemoryStore);

#[async_trait]
impl PackageStore for FetchedPackages {
    async fn fetch(&self, address: Address) -> Result<Arc<Package>, PackageResolverError> {
        let id = ObjectId::from(address);
        match self.0.get_object(&id, None) {
            Ok(Some(object)) => Package::read_from_object(&object).map(Arc::new),
            _ => Err(PackageResolverError::PackageNotFound(id.into())),
        }
    }
}

fn run_dry_run(
    mut vm: LocalVm,
    store: &GrpcStore,
    signer: Address,
    kind: TransactionKind,
    gas_budget: Option<u64>,
    gas_price: Option<u64>,
    gas_payment: Vec<ObjectReference>,
    sponsor: Option<Address>,
    gas_profile: Option<Option<PathBuf>>,
    trace: Option<Option<PathBuf>>,
) -> Result<(DryRunTransactionBlockResponse, ExecutionStatus)> {
    let gas_price = gas_price.unwrap_or_else(|| vm.reference_gas_price());

    let tx_data = Transaction::new_with_gas_coins_allow_sponsor(
        kind,
        signer,
        gas_payment,
        gas_budget.unwrap_or_default(),
        gas_price,
        sponsor.unwrap_or(signer),
    );

    let result = execute(
        &mut vm,
        store,
        tx_data.clone(),
        ExecuteOptions::dry_run(),
        gas_profile,
        trace,
    )?;
    let status = result.effects.status().clone();
    Ok((dry_run_response(&vm, tx_data, result)?, status))
}

/// Run `tx_data` and write the run's gas profile when `gas_profile` is set,
/// to the given path or to `gas_profile_<DIGEST>.speedscope.json`, and its
/// execution trace when `trace` is set, to the given directory or to
/// `trace_<DIGEST>`.
fn execute(
    vm: &mut LocalVm,
    store: &GrpcStore,
    tx_data: Transaction,
    options: ExecuteOptions,
    gas_profile: Option<Option<PathBuf>>,
    trace: Option<Option<PathBuf>>,
) -> Result<ExecutionResult> {
    let mut debug = DebugConfig::default();
    if gas_profile.is_some() {
        debug = debug.with_profiling(ProfileSink::Capture);
    }
    if trace.is_some() {
        debug = debug.with_tracing();
    }
    let result = vm.execute(tx_data, options.with_debug(debug))?;
    let digest = result.effects.transaction_digest();
    let artifacts = result.debug.as_ref();

    if let Some(path) = gas_profile {
        match artifacts.and_then(|d| d.profile.as_ref()) {
            Some(ProfileOutput::Json(profile)) => {
                let path =
                    path.unwrap_or_else(|| format!("gas_profile_{digest}.speedscope.json").into());
                std::fs::write(&path, profile).with_context(|| {
                    format!("cannot write the gas profile to {}", path.display())
                })?;
                eprintln!(
                    "Gas profile written to {}; open it with https://www.speedscope.app",
                    path.display()
                );
            }
            _ => eprintln!("The run produced no gas profile"),
        }
    }

    if let Some(dir) = trace {
        match artifacts.and_then(|d| d.trace.as_ref()) {
            Some(trace) => {
                let dir = dir.unwrap_or_else(|| format!("trace_{digest}").into());
                // The packages the run loaded, and those it published, which a
                // dry run does not add to the store.
                let fetched = store.store();
                let packages = fetched
                    .iter()
                    .map(|(_, object)| object)
                    .chain(&result.output_objects)
                    .filter_map(|object| match &object.data {
                        ObjectData::Package(package) => Some(package),
                        _ => None,
                    });
                write_trace(&dir, trace, packages)
                    .with_context(|| format!("cannot write the trace to {}", dir.display()))?;
                eprintln!(
                    "Trace written to {}; open trace.json.zst in it with the Move trace debugger",
                    dir.display()
                );
            }
            None => eprintln!("The run produced no trace"),
        }
    }
    Ok(result)
}

/// Write `trace` to `<dir>/trace.json.zst` and the disassembled bytecode of
/// `packages` to `<dir>/bytecode`, the layout the Move trace debugger reads.
fn write_trace<'a>(
    dir: &Path,
    trace: &ExecutionTrace,
    packages: impl IntoIterator<Item = &'a MovePackage>,
) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("trace.json.zst"), trace.bytes())?;
    for package in packages {
        let package_dir = dir.join("bytecode").join(package.id.to_string());
        std::fs::create_dir_all(&package_dir)?;
        for (name, bytes) in package.serialized_module_map() {
            let module = CompiledModule::deserialize_with_defaults(bytes)?;
            let (disassembly, bytecode_map) =
                Disassembler::from_module(&module, Spanned::unsafe_no_loc(()).loc)?
                    .disassemble_with_source_map()?;
            let path = package_dir.join(name.as_str());
            std::fs::write(path.with_extension("mvb"), disassembly)?;
            std::fs::write(
                path.with_extension("json"),
                serialize_to_json_string(&bytecode_map)?,
            )?;
        }
    }
    Ok(())
}

/// Assemble a [`DryRunTransactionBlockResponse`] from a local run, resolving
/// Move layouts from the packages the run wrote and those in the VM's store.
fn dry_run_response(
    vm: &LocalVm,
    mut tx_data: Transaction,
    mut result: ExecutionResult,
) -> Result<DryRunTransactionBlockResponse> {
    let tx_digest = *result.effects.transaction_digest();

    let execution_error_source = result
        .execution_error
        .as_ref()
        .and_then(|error| error.source().as_ref().map(|source| source.to_string()));
    let object_changes = result
        .object_changes()?
        .into_iter()
        .map(TryInto::try_into)
        .collect::<Result<_, _>>()?;
    let balance_changes = result
        .balance_changes()?
        .into_iter()
        .map(Into::into)
        .collect();
    let raw_events = result.events.take().unwrap_or_default();

    // A dry run is not committed, so a package it published is not in the
    // store; the run's resolver reads it from the run's output first.
    let resolver = result.module_resolver(vm);
    let events = IotaTransactionBlockEvents::try_from_using_module_resolver(
        raw_events, tx_digest, None, &resolver,
    )?;
    // Report the gas the run used in place of whatever the caller left unset,
    // as the node does before it builds the response's input.
    report_simulation_gas(
        tx_data.gas_data_mut(),
        result.transaction.gas_data(),
        result.effects.gas_cost_summary().gas_used(),
    );
    let input =
        IotaTransactionBlockData::try_from_with_module_cache(tx_data, &resolver, tx_digest)?;

    let ExecutionResult {
        effects,
        suggested_gas_price,
        ..
    } = result;

    Ok(DryRunTransactionBlockResponse {
        effects: effects.try_into()?,
        events,
        object_changes,
        balance_changes,
        input,
        // Congestion is only observable on a node, so where the SDK withholds
        // a suggestion report the reference gas price — what a node suggests
        // when nothing is congested.
        suggested_gas_price: Some(suggested_gas_price.unwrap_or_else(|| vm.reference_gas_price())),
        execution_error_source,
    })
}
