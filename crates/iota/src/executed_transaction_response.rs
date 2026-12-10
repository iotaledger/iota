// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Converts a gRPC `ExecutedTransaction` into the JSON-RPC
//! `IotaTransactionBlockResponse` so the CLI's `--json` output keeps the
//! historical shape (`effects.status`, `objectChanges`, `balanceChanges`,
//! `events`).
//!
//! This lives in the CLI crate because it bridges `iota-grpc-types` and
//! `iota-json-rpc-types`; keeping it here avoids giving the shared
//! `iota-json-rpc-types` crate a dependency on `iota-grpc-types`.
//!
//! Events are built from the proto event fields, including the server-rendered
//! `json_contents`, so no Move type resolver is needed here.

use anyhow::{Context, Result};
use iota_grpc_types::v1::{
    command::CommandOutput,
    transaction::{
        BalanceChange as ProtoBalanceChange, ExecutedTransaction,
        ObjectChange as ProtoObjectChange, object_change::Kind as ProtoObjectChangeKind,
    },
    transaction_execution_service::SimulatedTransaction,
};
use iota_json_rpc_types::{
    BalanceChange, BcsEvent, DevInspectResults, DryRunTransactionBlockResponse, IotaArgument,
    IotaEvent, IotaExecutionResult, IotaTransactionBlock, IotaTransactionBlockData,
    IotaTransactionBlockEffects, IotaTransactionBlockEvents, IotaTransactionBlockResponse,
    IotaTypeTag, ObjectChange,
};
use iota_sdk_types::{StructTag, Transaction, TransactionDigest, TypeTag, Version};
use iota_types::event::EventID;
use move_binary_format::CompiledModule;
use move_bytecode_utils::module_cache::GetModule;
use move_core_types::language_storage::ModuleId;

/// A [`GetModule`] that resolves no modules. The offline conversion of a
/// transaction to [`IotaTransactionBlockData`] has no access to chain state, so
/// Move inputs render without their type layout; the sender, gas data and
/// command structure are still populated.
struct NoModuleResolver;

impl GetModule for NoModuleResolver {
    type Error = anyhow::Error;
    type Item = CompiledModule;

    fn get_module_by_id(&self, _id: &ModuleId) -> Result<Option<Self::Item>> {
        Ok(None)
    }
}

/// Converts a gRPC `ExecutedTransaction` into the JSON-RPC
/// `IotaTransactionBlockResponse` the CLI serializes for `--json`.
///
/// Every proto accessor is guarded, since the server's read mask may omit
/// fields. `events` are taken from the proto event fields (including the
/// server-rendered `json_contents`), so no Move type resolver is needed; they
/// stay unset only when the read mask omits them.
pub fn executed_transaction_to_response(
    executed: &ExecutedTransaction,
) -> Result<IotaTransactionBlockResponse> {
    let digest = executed
        .transaction()
        .context("missing transaction")?
        .digest()
        .context("missing transaction digest")?;

    let (effects, raw_effects) = match executed.effects().ok().and_then(|e| e.effects().ok()) {
        Some(sdk_effects) => {
            let raw = bcs::to_bytes(&sdk_effects).context("serializing effects")?;
            let effects =
                IotaTransactionBlockEffects::try_from(sdk_effects).context("converting effects")?;
            (Some(effects), raw)
        }
        None => (None, vec![]),
    };

    let object_changes = executed
        .object_changes()
        .ok()
        .map(|changes| {
            changes
                .object_changes
                .iter()
                .map(proto_object_change_to_json_rpc)
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;

    let balance_changes = executed
        .balance_changes()
        .ok()
        .map(|changes| {
            changes
                .balance_changes
                .iter()
                .map(proto_balance_change_to_json_rpc)
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;

    // The parsed and raw transaction. Both come from the proto transaction when
    // the read mask selected it. The parsed form is built without a chain module
    // resolver, so Move inputs render without their type layout, but the sender,
    // gas data and command structure are present.
    let sdk_transaction = executed
        .transaction()
        .ok()
        .and_then(|tx| tx.transaction().ok());
    let raw_transaction = sdk_transaction
        .as_ref()
        .map(bcs::to_bytes)
        .transpose()
        .context("serializing transaction")?
        .unwrap_or_default();
    let transaction = sdk_transaction.and_then(|tx| {
        IotaTransactionBlockData::try_from_with_module_cache(tx, &NoModuleResolver, digest)
            .ok()
            .map(|data| IotaTransactionBlock {
                data,
                tx_signatures: vec![],
            })
    });

    let timestamp_ms = executed.timestamp_ms().ok();

    Ok(IotaTransactionBlockResponse {
        digest,
        transaction,
        raw_transaction,
        effects,
        events: executed_events_to_json_rpc(executed, digest, timestamp_ms),
        object_changes,
        balance_changes,
        timestamp_ms,
        confirmed_local_execution: None,
        checkpoint: executed.checkpoint,
        errors: vec![],
        raw_effects,
    })
}

/// Builds the JSON-RPC events from the proto event fields.
///
/// Returns `None` when the read mask omitted events entirely. An event whose
/// server-rendered `json_contents` is absent is still kept (that field becomes
/// JSON `null`); an event is only skipped if one of its required fields
/// (package id, module, sender, type, BCS) is missing, which the standard masks
/// request, so in practice the list is complete. `timestamp_ms` is the
/// transaction's timestamp, matching the JSON-RPC output. `parsed_json` is the
/// server-rendered `json_contents` with whole-valued floats normalized back to
/// integers (the renderer widens `u8`/`u16`/`u32` to floats), so no Move type
/// resolver is needed.
fn executed_events_to_json_rpc(
    executed: &ExecutedTransaction,
    tx_digest: TransactionDigest,
    timestamp_ms: Option<u64>,
) -> Option<IotaTransactionBlockEvents> {
    let events = executed.events.as_ref()?.events.as_ref()?;
    let data = events
        .events
        .iter()
        .enumerate()
        .filter_map(|(i, event)| {
            Some(IotaEvent {
                id: EventID {
                    tx_digest,
                    event_seq: i as u64,
                },
                package_id: event.package_id().ok()?,
                transaction_module: event.module_name().ok()?,
                sender: event.sender().ok()?,
                struct_tag: event.type_name().ok()?,
                parsed_json: event
                    .json_contents()
                    .ok()
                    .map(crate::object_response::normalize_move_json_numbers)
                    .unwrap_or(serde_json::Value::Null),
                bcs: BcsEvent::new(event.bcs_contents().ok()?.to_vec()),
                timestamp_ms,
            })
        })
        .collect();
    Some(IotaTransactionBlockEvents { data })
}

/// Serialize an `ExecutedTransaction` field as an `IotaTransactionBlockResponse`
/// so `--json` emits the historical JSON-RPC shape. On conversion failure the
/// error message is serialized instead.
pub(crate) fn serialize_executed_transaction<S>(
    executed: &ExecutedTransaction,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match executed_transaction_to_response(executed) {
        Ok(response) => serde::Serialize::serialize(&response, serializer),
        Err(error) => {
            use serde::ser::SerializeStruct;
            let mut state = serializer.serialize_struct("ExecutedTransaction", 1)?;
            state.serialize_field("error", &error.to_string())?;
            state.end()
        }
    }
}

/// Serialize an executed transaction for `--json`, keeping only the response
/// fields the `--display` selection asked for (the historical JSON-RPC behavior,
/// where the show-* options narrowed the response). An empty selection means
/// every section. On conversion failure the error message is serialized instead.
pub(crate) fn serialize_executed_transaction_narrowed<S>(
    executed: &ExecutedTransaction,
    sections: &std::collections::HashSet<crate::client_commands::DisplayOption>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match executed_transaction_to_response(executed) {
        Ok(response) => {
            serde::Serialize::serialize(&narrow_response(response, sections), serializer)
        }
        Err(error) => {
            use serde::ser::SerializeStruct;
            let mut state = serializer.serialize_struct("ExecutedTransaction", 1)?;
            state.serialize_field("error", &error.to_string())?;
            state.end()
        }
    }
}

/// Null out the response fields that are not in the `--display` selection, so
/// `--json` shows only the requested sections. An empty selection keeps every
/// field. `digest`, `checkpoint` and `timestamp_ms` are always kept.
pub fn narrow_response(
    mut response: IotaTransactionBlockResponse,
    sections: &std::collections::HashSet<crate::client_commands::DisplayOption>,
) -> IotaTransactionBlockResponse {
    use crate::client_commands::DisplayOption;

    if sections.is_empty() {
        return response;
    }
    if !sections.contains(&DisplayOption::Input) {
        response.transaction = None;
        response.raw_transaction = vec![];
    }
    if !sections.contains(&DisplayOption::Effects) {
        response.effects = None;
        response.raw_effects = vec![];
    }
    if !sections.contains(&DisplayOption::Events) {
        response.events = None;
    }
    if !sections.contains(&DisplayOption::ObjectChanges) {
        response.object_changes = None;
    }
    if !sections.contains(&DisplayOption::BalanceChanges) {
        response.balance_changes = None;
    }
    response
}

/// Builds the historical `DryRunTransactionBlockResponse` `--json` shape from a
/// gRPC simulation and the transaction it simulated. Move inputs render without
/// their type layout (the offline CLI has no module cache), matching the
/// executed-transaction path.
pub fn simulated_to_dry_run_response(
    simulated: &SimulatedTransaction,
    transaction: &Transaction,
) -> Result<DryRunTransactionBlockResponse> {
    let executed = simulated
        .executed_transaction()
        .context("simulation result has no executed transaction")?;
    let base = executed_transaction_to_response(executed)?;
    // Prefer the transaction the node simulated: it has the gas payment and
    // budget filled in, so it matches `base.digest`. Fall back to the locally
    // built transaction (budget may be the unset-zero sentinel) only when the
    // read mask did not include the transaction.
    let input = match base.transaction {
        Some(block) => block.data,
        None => IotaTransactionBlockData::try_from_with_module_cache(
            transaction.clone(),
            &NoModuleResolver,
            base.digest,
        )
        .context("converting dry-run input transaction")?,
    };
    Ok(DryRunTransactionBlockResponse {
        effects: base.effects.context("dry-run result has no effects")?,
        events: base.events.unwrap_or_default(),
        object_changes: base.object_changes.unwrap_or_default(),
        balance_changes: base.balance_changes.unwrap_or_default(),
        input,
        suggested_gas_price: None,
        execution_error_source: simulated.execution_error().and_then(|e| e.source.clone()),
    })
}

/// Builds the historical `DevInspectResults` `--json` shape from a gRPC
/// simulation.
pub fn simulated_to_dev_inspect_results(
    simulated: &SimulatedTransaction,
) -> Result<DevInspectResults> {
    let executed = simulated
        .executed_transaction()
        .context("simulation result has no executed transaction")?;
    let base = executed_transaction_to_response(executed)?;
    let results = simulated
        .command_results()
        .map(|command_results| {
            command_results
                .results
                .iter()
                .map(command_result_to_execution_result)
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    Ok(DevInspectResults {
        effects: base.effects.context("dev-inspect result has no effects")?,
        events: base.events.unwrap_or_default(),
        results,
        error: simulated.execution_error().and_then(|e| e.source.clone()),
        raw_txn_data: base.raw_transaction,
        raw_effects: base.raw_effects,
    })
}

fn command_result_to_execution_result(
    result: &iota_grpc_types::v1::command::CommandResult,
) -> Result<IotaExecutionResult> {
    let mutable_reference_outputs = match result.mutated_by_ref() {
        Ok(outputs) => outputs
            .outputs
            .iter()
            .map(mutable_reference_output)
            .collect::<Result<Vec<_>>>()?,
        Err(_) => vec![],
    };
    let return_values = match result.return_values() {
        Ok(outputs) => outputs
            .outputs
            .iter()
            .map(return_value)
            .collect::<Result<Vec<_>>>()?,
        Err(_) => vec![],
    };
    Ok(IotaExecutionResult {
        mutable_reference_outputs,
        return_values,
    })
}

fn mutable_reference_output(
    output: &CommandOutput,
) -> Result<(IotaArgument, Vec<u8>, IotaTypeTag)> {
    Ok((
        IotaArgument::try_from(output.argument()?)?,
        output.output_bcs()?.to_vec(),
        IotaTypeTag::from(output.type_tag()?),
    ))
}

fn return_value(output: &CommandOutput) -> Result<(Vec<u8>, IotaTypeTag)> {
    Ok((
        output.output_bcs()?.to_vec(),
        IotaTypeTag::from(output.type_tag()?),
    ))
}

/// `serialize_with` for the dry-run `--json` field. On conversion failure the
/// error message is serialized instead.
pub(crate) fn serialize_dry_run<S>(
    simulated: &SimulatedTransaction,
    transaction: &Transaction,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serialize_or_error(
        simulated_to_dry_run_response(simulated, transaction),
        serializer,
    )
}

/// `serialize_with` for the dev-inspect `--json` field. On conversion failure
/// the error message is serialized instead.
pub(crate) fn serialize_dev_inspect<S>(
    simulated: &SimulatedTransaction,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serialize_or_error(simulated_to_dev_inspect_results(simulated), serializer)
}

fn serialize_or_error<T, S>(
    result: Result<T>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    T: serde::Serialize,
    S: serde::Serializer,
{
    match result {
        Ok(value) => value.serialize(serializer),
        Err(error) => {
            use serde::ser::SerializeStruct;
            let mut state = serializer.serialize_struct("SimulatedTransaction", 1)?;
            state.serialize_field("error", &error.to_string())?;
            state.end()
        }
    }
}

pub(crate) fn proto_balance_change_to_json_rpc(
    value: &ProtoBalanceChange,
) -> Result<BalanceChange> {
    Ok(BalanceChange {
        owner: value.owner()?,
        coin_type: value.coin_type()?,
        amount: value.amount_i128()?,
    })
}

fn struct_tag_from_type_tag(type_tag: TypeTag, context: &str) -> Result<StructTag> {
    type_tag
        .into_opt_struct_tag()
        .ok_or_else(|| anyhow::anyhow!("{context} object_type is not a struct"))
}

fn missing_version() -> anyhow::Error {
    anyhow::anyhow!("missing version")
}

pub(crate) fn proto_object_change_to_json_rpc(value: &ProtoObjectChange) -> Result<ObjectChange> {
    match value
        .kind
        .as_ref()
        .context("ObjectChange has no populated kind")?
    {
        ProtoObjectChangeKind::Published(c) => Ok(ObjectChange::Published {
            package_id: c.package_id()?,
            version: Version::from_u64(c.version.ok_or_else(missing_version)?),
            digest: c.digest()?,
            modules: c.modules.clone(),
        }),
        ProtoObjectChangeKind::Mutated(c) => Ok(ObjectChange::Mutated {
            sender: c.sender()?,
            owner: c.owner()?,
            object_type: struct_tag_from_type_tag(c.object_type()?, "mutated")?,
            object_id: c.object_id()?,
            version: Version::from_u64(c.version.ok_or_else(missing_version)?),
            previous_version: Version::from_u64(
                c.previous_version
                    .ok_or_else(|| anyhow::anyhow!("missing previous_version"))?,
            ),
            digest: c.digest()?,
        }),
        ProtoObjectChangeKind::Deleted(c) => Ok(ObjectChange::Deleted {
            sender: c.sender()?,
            object_type: struct_tag_from_type_tag(c.object_type()?, "deleted")?,
            object_id: c.object_id()?,
            version: Version::from_u64(c.version.ok_or_else(missing_version)?),
        }),
        ProtoObjectChangeKind::Wrapped(c) => Ok(ObjectChange::Wrapped {
            sender: c.sender()?,
            object_type: struct_tag_from_type_tag(c.object_type()?, "wrapped")?,
            object_id: c.object_id()?,
            version: Version::from_u64(c.version.ok_or_else(missing_version)?),
        }),
        ProtoObjectChangeKind::Unwrapped(c) => Ok(ObjectChange::Unwrapped {
            sender: c.sender()?,
            owner: c.owner()?,
            object_type: struct_tag_from_type_tag(c.object_type()?, "unwrapped")?,
            object_id: c.object_id()?,
            version: Version::from_u64(c.version.ok_or_else(missing_version)?),
            digest: c.digest()?,
        }),
        ProtoObjectChangeKind::Created(c) => Ok(ObjectChange::Created {
            sender: c.sender()?,
            owner: c.owner()?,
            object_type: struct_tag_from_type_tag(c.object_type()?, "created")?,
            object_id: c.object_id()?,
            version: Version::from_u64(c.version.ok_or_else(missing_version)?),
            digest: c.digest()?,
        }),
        _ => Err(anyhow::anyhow!("unknown ObjectChange kind")),
    }
}
