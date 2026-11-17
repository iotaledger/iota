// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use iota_grpc_types::{
    field::FieldMaskTree,
    read_masks::SIMULATE_TRANSACTIONS_READ_MASK,
    v1::{
        bcs::{self as grpc_bcs},
        command::CommandResults,
        transaction::ExecutedTransaction,
        transaction_execution_service::{
            ExecutionError, SimulateTransactionItem, SimulateTransactionResult,
            SimulateTransactionsRequest, SimulateTransactionsResponse, SimulatedTransaction,
            simulate_transaction_item::TransactionCheckModes, simulate_transaction_result,
        },
    },
};
use iota_types::{
    effects::TransactionEffectsAPI,
    transaction::TransactionAPI,
    transaction_executor::{
        SimulateTransactionResult as InternalSimulateResult, TransactionExecutor, VmChecks,
    },
};

use super::TransactionReadSource;
use crate::{
    error::RpcError,
    merge::Merge,
    traffic_control::TallyHandle,
    transaction_execution_service::{CommandResultsReadSource, run_simulation},
    types::GrpcReader,
    validation::validate_read_mask,
};

/// Simulate a batch of transactions.
///
/// Each transaction is simulated independently against the current state, so
/// it does not see the effects of other transactions in the batch. Failure of
/// one does not abort the rest. Results are returned in the same order as the
/// input.
///
/// Each item is tallied on `tally_handle` as it ends, with its status code. An
/// item that still runs when the request is cut short is tallied with
/// `Code::Ok`.
///
/// ## Available Read Mask Fields
///
/// The `simulate_transactions` function supports the following `read_mask`
/// fields to control which data is included in each simulated transaction
/// result:
///
/// ## Transaction Fields
/// - `executed_transaction` - includes all executed transaction fields
///   - `executed_transaction.transaction` - includes all transaction fields
///     - `executed_transaction.transaction.digest` - the transaction digest
///     - `executed_transaction.transaction.bcs` - the full BCS-encoded transaction
///   - `executed_transaction.signatures` - includes all signature fields
///     - `executed_transaction.signatures.bcs` - the full BCS-encoded signature
///   - `executed_transaction.effects` - includes all effects fields
///     - `executed_transaction.effects.digest` - the effects digest
///     - `executed_transaction.effects.bcs` - the full BCS-encoded effects
///   - `executed_transaction.events` - includes all event fields
///     - `executed_transaction.events.digest` - the events digest
///     - `executed_transaction.events.events` - includes all event fields (all events of the
///       transaction)
///       - `executed_transaction.events.events.bcs` - the full BCS-encoded event
///       - `executed_transaction.events.events.package_id` - the ID of the package that emitted the
///         event
///       - `executed_transaction.events.events.module` - the module that emitted the event
///       - `executed_transaction.events.events.sender` - the sender that triggered the event
///       - `executed_transaction.events.events.event_type` - the type of the event
///       - `executed_transaction.events.events.bcs_contents` - the full BCS-encoded contents of the
///         event
///       - `executed_transaction.events.events.json_contents` - the JSON-encoded contents of the
///         event, returned only when this exact path is named in the read mask (a `*` wildcard or
///         bare parent does not include it)
///   - `executed_transaction.checkpoint` - the checkpoint that included the transaction (not
///     available for just-executed transactions)
///   - `executed_transaction.timestamp` - the timestamp of the checkpoint (not available for
///     just-executed transactions)
///   - `executed_transaction.input_objects` - includes all input object fields
///     - `executed_transaction.input_objects.reference` - includes all reference fields
///       - `executed_transaction.input_objects.reference.object_id` - the ID of the input object
///       - `executed_transaction.input_objects.reference.version` - the version of the input object
///       - `executed_transaction.input_objects.reference.digest` - the digest of the input object
///         contents
///     - `executed_transaction.input_objects.bcs` - the full BCS-encoded object
///   - `executed_transaction.output_objects` - includes all output object fields
///     - `executed_transaction.output_objects.reference` - includes all reference fields
///       - `executed_transaction.output_objects.reference.object_id` - the ID of the output object
///       - `executed_transaction.output_objects.reference.version` - the version of the output
///         object
///       - `executed_transaction.output_objects.reference.digest` - the digest of the output object
///         contents
///     - `executed_transaction.output_objects.bcs` - the full BCS-encoded object
///   - `executed_transaction.balance_changes` - per-owner, per-coin-type balance deltas derived
///     from the simulated effects and input/output objects; a mocked gas coin is excluded. For a
///     failed transaction this contains only the gas charge.
///   - `executed_transaction.object_changes` - structured object changes (created, mutated,
///     deleted, wrapped, unwrapped, published) derived from the simulated effects and input/output
///     objects.
///
/// ## Gas Fields
/// - `suggested_gas_price` - the suggested gas price for the transaction, denominated in NANOS
///
/// ## Execution Result Fields
/// - `execution_result` - the execution result (oneof: command_results on success, execution_error
///   on failure)
///   - `execution_result.command_results` - includes all fields of per-command results if execution
///     succeeded
///     - `execution_result.command_results.mutated_by_ref` - includes all fields of objects mutated
///       by reference
///       - `execution_result.command_results.mutated_by_ref.argument` - the argument reference
///       - `execution_result.command_results.mutated_by_ref.type_tag` - the Move type tag
///       - `execution_result.command_results.mutated_by_ref.bcs` - the BCS-encoded value
///       - `execution_result.command_results.mutated_by_ref.json` - the JSON-encoded value,
///         returned only when this exact path is named in the read mask (a `*` wildcard or bare
///         parent does not include it)
///     - `execution_result.command_results.return_values` - includes all fields of return values
///       returned by the command
///       - `execution_result.command_results.return_values.argument` - the argument reference
///       - `execution_result.command_results.return_values.type_tag` - the Move type tag
///       - `execution_result.command_results.return_values.bcs` - the BCS-encoded value
///       - `execution_result.command_results.return_values.json` - the JSON-encoded value, returned
///         only when this exact path is named in the read mask (a `*` wildcard or bare parent does
///         not include it)
///   - `execution_result.execution_error` - includes all fields of the execution error if execution
///     failed
///     - `execution_result.execution_error.bcs_kind` - the BCS-encoded error kind
///     - `execution_result.execution_error.source` - the error source description
///     - `execution_result.execution_error.command_index` - the index of the command that failed
#[tracing::instrument(skip_all, fields(batch_size = request.transactions.len()))]
pub async fn simulate_transactions(
    reader: &Arc<GrpcReader>,
    executor: &Arc<dyn TransactionExecutor>,
    tally_handle: Option<&TallyHandle>,
    config: &iota_config::node::GrpcApiConfig,
    request: SimulateTransactionsRequest,
) -> Result<SimulateTransactionsResponse, RpcError> {
    super::validate_batch_size(
        request.transactions.len(),
        config.max_simulate_transaction_batch_size as usize,
    )?;
    let read_mask = validate_read_mask::<SimulatedTransaction>(
        request.read_mask,
        SIMULATE_TRANSACTIONS_READ_MASK,
    )?;

    // Simulate each transaction sequentially, collecting per-item results
    let mut transaction_results = Vec::with_capacity(request.transactions.len());
    for item in &request.transactions {
        let item_tally = tally_handle.map(TallyHandle::start_item_tally);
        let result = match simulate_single_transaction(
            reader,
            executor,
            tally_handle,
            config,
            item,
            &read_mask,
        )
        .await
        {
            Ok(tx) => SimulateTransactionResult::default().with_simulated_transaction(tx),
            Err(error) => {
                SimulateTransactionResult::default().with_error(error.into_status_proto())
            }
        };
        // Each item is invisible to the transport-level traffic control: tally
        // each one as it ends, so that a batch is charged per item, its per-item
        // errors feed the error policy, and the items that ran count also when
        // the request is cut short. A request cut short drops `item_tally`,
        // which tallies the running item.
        if let Some(item_tally) = item_tally {
            item_tally.tally(match &result.result {
                Some(simulate_transaction_result::Result::Error(error)) => {
                    tonic::Code::from(error.code)
                }
                _ => tonic::Code::Ok,
            });
        }
        transaction_results.push(result);
    }

    Ok(SimulateTransactionsResponse::default().with_transaction_results(transaction_results))
}

/// Simulate a single transaction item.
async fn simulate_single_transaction(
    reader: &Arc<GrpcReader>,
    executor: &Arc<dyn TransactionExecutor>,
    tally_handle: Option<&TallyHandle>,
    config: &iota_config::node::GrpcApiConfig,
    item: &SimulateTransactionItem,
    read_mask: &FieldMaskTree,
) -> Result<SimulatedTransaction, RpcError> {
    let mut transaction_data = super::parse_transaction_proto(item.transaction.as_ref())?;

    // Determine VM checks from request
    let vm_checks = if item
        .tx_checks
        .contains(&(TransactionCheckModes::DisableVmChecks as i32))
    {
        VmChecks::Disabled
    } else {
        VmChecks::Enabled
    };

    let system_state = if read_mask.contains(SimulatedTransaction::SUGGESTED_GAS_PRICE_FIELD.name) {
        Some(reader.get_system_state_summary().map_err(|e| {
            RpcError::new(
                tonic::Code::Internal,
                format!("failed to get system state: {e}"),
            )
        })?)
    } else {
        None
    };

    // Simulate the transaction
    let InternalSimulateResult {
        effects,
        events,
        input_objects,
        output_objects,
        execution_result,
        mock_gas_id,
        suggested_gas_price,
        gas_data,
    } = run_simulation(executor, tally_handle, transaction_data.clone(), vm_checks).await?;

    // Build the response
    let mut response = SimulatedTransaction::default();

    // Only include transaction if requested
    if let Some(tx_mask) = read_mask.subtree(SimulatedTransaction::EXECUTED_TRANSACTION_FIELD.name)
    {
        // Report the transaction the simulation ran, gas payment included, so it
        // hashes to the digest the effects below are keyed by. Same rule as the
        // JSON-RPC dry run, which shares the helper.
        iota_types::gas::report_simulation_gas(
            transaction_data.gas_data_mut(),
            &gas_data,
            effects.gas_cost_summary().gas_used(),
        );

        // Create a source for the merge
        let source = TransactionReadSource {
            reader: reader.clone(),
            config,
            transaction: Some(transaction_data),
            signatures: None,
            effects: Some(effects),
            events,
            checkpoint: None,
            timestamp_ms: None,
            input_objects: Some(input_objects.into_values().collect()),
            output_objects: Some(output_objects.into_values().collect()),
            mocked_coin: mock_gas_id,
        };

        response.executed_transaction = Some(
            ExecutedTransaction::merge_from(&source, &tx_mask)
                .map_err(|e| e.with_context("failed to merge executed transaction"))?,
        );
    }

    // Only include suggested gas price if requested
    if read_mask.contains(SimulatedTransaction::SUGGESTED_GAS_PRICE_FIELD.name) {
        response.suggested_gas_price = Some(suggested_gas_price.unwrap_or_else(|| {
            system_state
                .as_ref()
                .expect("system state should be available")
                .reference_gas_price()
        }));
    }

    // Only include the result if requested
    if let Some(result_mask) = read_mask.subtree(SimulatedTransaction::EXECUTION_RESULT_ONEOF) {
        match execution_result {
            Ok(ref execution_results) => {
                if let Some(command_results_mask) =
                    result_mask.subtree(SimulatedTransaction::COMMAND_RESULTS_FIELD.name)
                {
                    // Only build command results if the execution was successful
                    let cmd_source = CommandResultsReadSource {
                        reader: reader.clone(),
                        config,
                        execution_results: execution_results.clone(),
                    };

                    let command_results =
                        CommandResults::merge_from(&cmd_source, &command_results_mask)
                            .map_err(|e| e.with_context("failed to merge command results"))?;

                    response.execution_result = Some(
                        iota_grpc_types::v1::transaction_execution_service::simulated_transaction::ExecutionResult::CommandResults(command_results),
                    );
                }
            }
            Err(ref execution_error) => {
                if let Some(error_mask) =
                    result_mask.subtree(SimulatedTransaction::EXECUTION_ERROR_FIELD.name)
                {
                    let mut exec_error = ExecutionError::default();

                    // Serialize the execution error kind as BCS
                    if error_mask.contains(ExecutionError::BCS_KIND_FIELD.name) {
                        exec_error.bcs_kind = Some(
                            grpc_bcs::BcsData::serialize(execution_error.kind()).map_err(|e| {
                                RpcError::new(
                                    tonic::Code::Internal,
                                    format!("failed to serialize execution error kind: {e}"),
                                )
                            })?,
                        );
                    }

                    if error_mask.contains(ExecutionError::SOURCE_FIELD.name) {
                        exec_error.source = execution_error
                            .source()
                            .as_ref()
                            .map(|source| source.to_string());
                    }

                    // Set the command index if available
                    if error_mask.contains(ExecutionError::COMMAND_INDEX_FIELD.name) {
                        if let Some(command_idx) = execution_error.command() {
                            exec_error.command_index = Some(command_idx);
                        }
                    }

                    response.execution_result = Some(
                        iota_grpc_types::v1::transaction_execution_service::simulated_transaction::ExecutionResult::ExecutionError(exec_error),
                    );
                }
            }
        }
    }

    Ok(response)
}
