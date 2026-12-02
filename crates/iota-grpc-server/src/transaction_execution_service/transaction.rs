// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use iota_grpc_types::{
    field::FieldMaskTree,
    proto::timestamp_ms_to_proto,
    v1::{
        bcs::{self as grpc_bcs, BcsData},
        command::{CommandOutput, CommandOutputs, CommandResult, CommandResults},
        event as grpc_event, signatures as grpc_sig, transaction as grpc_tx,
    },
};
use iota_sdk_types::{Transaction, TransactionEffects, TransactionEvents, TypeTag, UserSignature};

use crate::{
    GrpcReader,
    error::RpcError,
    merge::Merge,
    utils::{mask_names_field, render_json},
};

/// Source for building ExecutedTransaction using the Merge trait
pub struct TransactionReadSource<'a> {
    pub reader: Arc<GrpcReader>,
    pub config: &'a iota_config::node::GrpcApiConfig,
    pub transaction: Option<Transaction>,
    pub signatures: Option<Vec<UserSignature>>,
    pub effects: Option<TransactionEffects>,
    pub events: Option<TransactionEvents>,
    pub checkpoint: Option<u64>,
    pub timestamp_ms: Option<u64>,
    pub input_objects: Option<Vec<iota_types::object::Object>>,
    pub output_objects: Option<Vec<iota_types::object::Object>>,
    /// Simulate-only: gas coin mocked during simulation, excluded from derived
    /// balance changes.
    pub mocked_coin: Option<iota_sdk_types::ObjectId>,
}

impl Merge<&TransactionReadSource<'_>> for grpc_tx::ExecutedTransaction {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &TransactionReadSource<'_>,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Set transaction if requested
        if let Some(tx_mask) = mask.subtree(Self::TRANSACTION_FIELD.name) {
            self.transaction = Some(grpc_tx::Transaction::merge_from(source, &tx_mask)?);
        }

        // Set signatures if requested
        if let Some(signatures_mask) = mask.subtree(Self::SIGNATURES_FIELD.name) {
            self.signatures = Some(grpc_sig::UserSignatures::merge_from(
                source,
                &signatures_mask,
            )?);
        }

        // Set effects if requested
        if let Some(effects_mask) = mask.subtree(Self::EFFECTS_FIELD.name) {
            self.effects = Some(grpc_tx::TransactionEffects::merge_from(
                source,
                &effects_mask,
            )?);
        }

        if let Some(events_mask) = mask.subtree(Self::EVENTS_FIELD.name) {
            self.events = Some(grpc_tx::TransactionEvents::merge_from(
                source,
                &events_mask,
            )?);
        }

        // Set checkpoint if requested
        if mask.contains(Self::CHECKPOINT_FIELD.name) {
            self.checkpoint = source.checkpoint;
        }

        // Set timestamp if requested
        if mask.contains(Self::TIMESTAMP_FIELD.name) {
            self.timestamp = source.timestamp_ms.map(timestamp_ms_to_proto);
        }

        // Handle input_objects if requested
        if let Some(input_objects_mask) = mask.subtree(Self::INPUT_OBJECTS_FIELD.name) {
            self.input_objects = Some(crate::merge::merge_objects(
                source.input_objects.clone(),
                &source.reader,
                source.config.max_json_move_value_size,
                &input_objects_mask,
            )?);
        }

        // Handle output_objects if requested
        if let Some(output_objects_mask) = mask.subtree(Self::OUTPUT_OBJECTS_FIELD.name) {
            self.output_objects = Some(crate::merge::merge_objects(
                source.output_objects.clone(),
                &source.reader,
                source.config.max_json_move_value_size,
                &output_objects_mask,
            )?);
        }

        // Derive balance changes if requested. Every producer guarantees the
        // required source data is present when the mask requests them, so a
        // missing field here is a server bug — error out instead of silently
        // returning wrong (empty) changes.
        if mask.subtree(Self::BALANCE_CHANGES_FIELD.name).is_some() {
            let (effects, input_objects, output_objects) = source.changes_source()?;
            self.balance_changes = Some(
                grpc_tx::BalanceChanges::default().with_balance_changes(
                    effects
                        .as_v1()
                        .balance_changes(
                            input_objects.iter().map(|o| &**o),
                            output_objects.iter().map(|o| &**o),
                            source.mocked_coin,
                        )?
                        .into_iter()
                        .map(crate::changes::balance_change_to_proto)
                        .collect(),
                ),
            );
        }

        // Derive object changes if requested
        if mask.subtree(Self::OBJECT_CHANGES_FIELD.name).is_some() {
            use iota_types::transaction::TransactionAPI as _;

            let sender = source
                .transaction
                .as_ref()
                .ok_or_else(|| RpcError::internal().with_context("missing transaction"))?
                .sender();
            let (effects, input_objects, output_objects) = source.changes_source()?;
            self.object_changes = Some(
                grpc_tx::ObjectChanges::default().with_object_changes(
                    effects
                        .as_v1()
                        .object_changes(
                            sender,
                            input_objects.iter().map(|o| &**o),
                            output_objects.iter().map(|o| &**o),
                        )?
                        .into_iter()
                        .map(crate::changes::object_change_to_proto)
                        .collect(),
                ),
            );
        }

        Ok(())
    }
}

impl TransactionReadSource<'_> {
    /// The (effects, input objects, output objects) triple the change
    /// derivation runs on, erroring on fields the producer failed to supply.
    fn changes_source(
        &self,
    ) -> Result<
        (
            &TransactionEffects,
            &[iota_types::object::Object],
            &[iota_types::object::Object],
        ),
        RpcError,
    > {
        let effects = self
            .effects
            .as_ref()
            .ok_or_else(|| RpcError::internal().with_context("missing effects"))?;
        let input_objects = self
            .input_objects
            .as_deref()
            .ok_or_else(|| RpcError::internal().with_context("missing input objects"))?;
        let output_objects = self
            .output_objects
            .as_deref()
            .ok_or_else(|| RpcError::internal().with_context("missing output objects"))?;
        Ok((effects, input_objects, output_objects))
    }
}

impl Merge<&TransactionReadSource<'_>> for grpc_tx::Transaction {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &TransactionReadSource<'_>,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if !mask.contains(Self::DIGEST_FIELD.name) && !mask.contains(Self::BCS_FIELD.name) {
            // No need to convert if no field is requested
            return Ok(());
        }

        let transaction = source
            .transaction
            .as_ref()
            .ok_or_else(|| RpcError::internal().with_context("missing transaction"))?;

        // Set digest if requested
        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = Some(transaction.digest().into());
        }

        // Set BCS if requested
        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = Some(grpc_bcs::BcsData::serialize(transaction)?);
        }

        Ok(())
    }
}

impl Merge<&TransactionReadSource<'_>> for grpc_tx::TransactionEffects {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &TransactionReadSource<'_>,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        let Some(effects) = source.effects.as_ref() else {
            return Ok(());
        };

        Merge::merge(self, effects, mask)
    }
}

impl Merge<&TransactionReadSource<'_>> for grpc_tx::TransactionEvents {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &TransactionReadSource<'_>,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Use unwrap_or_default so that when no events were emitted we still
        // compute a real digest (hash of the empty list) and populate an empty
        // events vec — to distinguish between "no events" and "events
        // not requested in the mask".
        let events = source.events.clone().unwrap_or_default();

        Self::merge(self, &events, mask)?;

        if mask
            .subtree(Self::EVENTS_FIELD.name)
            .is_some_and(|event_mask| {
                mask_names_field(&event_mask, grpc_event::Event::JSON_CONTENTS_FIELD.name)
            })
        {
            match self.events.as_mut() {
                None => return Ok(()),
                Some(proto_events) => {
                    for (message, event) in proto_events.events.iter_mut().zip(&events.0) {
                        // Populate json_contents if we have a valid datatype layout
                        message.json_contents = crate::utils::render_json(
                            source.reader.clone(),
                            source.config.max_json_move_value_size,
                            &TypeTag::Struct(Box::new(event.struct_tag.clone())),
                            &event.contents,
                        );
                    }
                }
            }
        }

        Ok(())
    }
}

// UserSignatures
//
impl Merge<&TransactionReadSource<'_>> for grpc_sig::UserSignatures {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &TransactionReadSource<'_>,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Use mask directly — UserSignatures is a transparent wrapper
        if let Some(signatures) = source.signatures.as_ref() {
            self.signatures = signatures
                .iter()
                .map(|sig| grpc_sig::UserSignature::merge_from(sig, mask))
                .collect::<Result<Vec<_>, _>>()?;
        }

        Ok(())
    }
}

/// Source for building CommandResults using the Merge trait
pub struct CommandResultsReadSource<'a> {
    pub reader: Arc<GrpcReader>,
    pub config: &'a iota_config::node::GrpcApiConfig,
    pub execution_results: Vec<iota_types::execution::ExecutionResult>,
}

impl Merge<&CommandResultsReadSource<'_>> for CommandResults {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &CommandResultsReadSource<'_>,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Use mask directly — CommandResults is a transparent wrapper
        self.results = source
            .execution_results
            .iter()
            .map(|(mutable_reference_outputs, return_values)| {
                let result_source = CommandResultReadSource {
                    reader: &source.reader,
                    config: source.config,
                    mutable_reference_outputs,
                    return_values,
                };
                CommandResult::merge_from(&result_source, mask)
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(())
    }
}

/// Source for building a single CommandResult
struct CommandResultReadSource<'a> {
    reader: &'a Arc<GrpcReader>,
    config: &'a iota_config::node::GrpcApiConfig,
    mutable_reference_outputs: &'a [(iota_sdk_types::Argument, Vec<u8>, TypeTag)],
    return_values: &'a [(Vec<u8>, TypeTag)],
}

impl Merge<&CommandResultReadSource<'_>> for CommandResult {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &CommandResultReadSource<'_>,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if let Some(mutated_mask) = mask.subtree(Self::MUTATED_BY_REF_FIELD.name) {
            let outputs_source = CommandOutputsReadSource {
                reader: source.reader,
                config: source.config,
                outputs: source
                    .mutable_reference_outputs
                    .iter()
                    .map(|(arg, bcs_bytes, ty)| (Some(*arg), bcs_bytes.as_slice(), ty))
                    .collect(),
            };
            self.mutated_by_ref = Some(CommandOutputs::merge_from(&outputs_source, &mutated_mask)?);
        }
        if let Some(return_values_mask) = mask.subtree(Self::RETURN_VALUES_FIELD.name) {
            let outputs_source = CommandOutputsReadSource {
                reader: source.reader,
                config: source.config,
                outputs: source
                    .return_values
                    .iter()
                    .map(|(bcs_bytes, ty)| (None, bcs_bytes.as_slice(), ty))
                    .collect(),
            };
            self.return_values = Some(CommandOutputs::merge_from(
                &outputs_source,
                &return_values_mask,
            )?);
        }

        Ok(())
    }
}

/// Source for building CommandOutputs
pub(crate) struct CommandOutputsReadSource<'a> {
    pub(crate) reader: &'a Arc<GrpcReader>,
    pub(crate) config: &'a iota_config::node::GrpcApiConfig,
    pub(crate) outputs: Vec<(Option<iota_sdk_types::Argument>, &'a [u8], &'a TypeTag)>,
}

impl Merge<&CommandOutputsReadSource<'_>> for CommandOutputs {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &CommandOutputsReadSource<'_>,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Use mask directly — CommandOutputs is a transparent wrapper
        self.outputs = source
            .outputs
            .iter()
            .map(|(arg, bcs_bytes, ty)| {
                let output_source = CommandOutputReadSource {
                    reader: source.reader,
                    config: source.config,
                    arg: *arg,
                    bcs_bytes,
                    ty,
                };
                CommandOutput::merge_from(&output_source, mask)
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(())
    }
}

/// Source for building a single CommandOutput
struct CommandOutputReadSource<'a> {
    reader: &'a Arc<GrpcReader>,
    config: &'a iota_config::node::GrpcApiConfig,
    arg: Option<iota_sdk_types::Argument>,
    bcs_bytes: &'a [u8],
    ty: &'a TypeTag,
}

impl Merge<&CommandOutputReadSource<'_>> for CommandOutput {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &CommandOutputReadSource<'_>,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::ARGUMENT_FIELD.name) {
            self.argument = source
                .arg
                .map(|arg| -> Result<_, RpcError> {
                    arg.try_into()
                        .map_err(|e| RpcError::from(e).with_context("failed to merge argument"))
                })
                .transpose()?;
        }

        if mask.contains(Self::TYPE_TAG_FIELD.name) {
            self.type_tag = Some(source.ty.into())
        }

        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = Some(BcsData::default().with_data(source.bcs_bytes.to_vec()));
        }

        if mask_names_field(mask, Self::JSON_FIELD.name) {
            self.json = render_json(
                source.reader.clone(),
                source.config.max_json_move_value_size,
                source.ty,
                source.bcs_bytes,
            );
        }

        Ok(())
    }
}
