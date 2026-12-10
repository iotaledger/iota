// Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Implementation of the `get_checkpoint` and `stream_checkpoints` methods
//! of the LedgerService.
//!
//! # Available Read Mask Fields
//!
//! All checkpoint query methods support the following `read_mask` fields to
//! control which data is included in the response:
//!
//! ## Checkpoint Fields
//! - `checkpoint` - includes all checkpoint fields
//!   - `checkpoint.sequence_number` - the sequence number of the checkpoint
//!   - `checkpoint.summary` - includes all checkpoint summary fields
//!     - `checkpoint.summary.digest` - the digest of the checkpoint summary
//!     - `checkpoint.summary.bcs` - the full BCS-encoded checkpoint summary
//!   - `checkpoint.contents` - includes all checkpoint contents fields
//!     - `checkpoint.contents.digest` - the digest of the checkpoint contents
//!     - `checkpoint.contents.bcs` - the full BCS-encoded checkpoint contents
//!   - `checkpoint.signature` - the validator aggregated signature for the checkpoint
//!
//! ## Transaction Fields
//! - `transactions` - includes all executed transaction fields
//!   - `transactions.transaction` - includes all transaction fields
//!     - `transactions.transaction.digest` - the transaction digest
//!     - `transactions.transaction.bcs` - the full BCS-encoded transaction
//!   - `transactions.signatures` - includes all signature fields
//!     - `transactions.signatures.bcs` - the full BCS-encoded signature
//!   - `transactions.effects` - includes all effects fields
//!     - `transactions.effects.digest` - the effects digest
//!     - `transactions.effects.bcs` - the full BCS-encoded effects
//!   - `transactions.events` - includes all event fields (all events of the transaction)
//!     - `transactions.events.digest` - the events digest
//!     - `transactions.events.events` - includes all event fields
//!       - `transactions.events.events.bcs` - the full BCS-encoded event
//!       - `transactions.events.events.package_id` - the ID of the package that emitted the event
//!       - `transactions.events.events.module` - the module that emitted the event
//!       - `transactions.events.events.sender` - the sender that triggered the event
//!       - `transactions.events.events.event_type` - the type of the event
//!       - `transactions.events.events.bcs_contents` - the full BCS-encoded contents of the event
//!       - `transactions.events.events.json_contents` - the JSON-encoded contents of the event
//!   - `transactions.checkpoint` - the checkpoint that included the transaction
//!   - `transactions.timestamp` - the timestamp of the checkpoint that included the transaction
//!   - `transactions.input_objects` - includes all input object fields
//!     - `transactions.input_objects.reference` - includes all reference fields
//!       - `transactions.input_objects.reference.object_id` - the ID of the input object
//!       - `transactions.input_objects.reference.version` - the version of the input object
//!       - `transactions.input_objects.reference.digest` - the digest of the input object contents
//!     - `transactions.input_objects.bcs` - the full BCS-encoded object
//!   - `transactions.output_objects` - includes all output object fields
//!     - `transactions.output_objects.reference` - includes all reference fields
//!       - `transactions.output_objects.reference.object_id` - the ID of the output object
//!       - `transactions.output_objects.reference.version` - the version of the output object
//!       - `transactions.output_objects.reference.digest` - the digest of the output object
//!         contents
//!     - `transactions.output_objects.bcs` - the full BCS-encoded object
//!     - `transactions.output_objects.json` - the object's contents rendered as JSON (only rendered
//!       when named explicitly)
//!     - `transactions.output_objects.display` - the object's on-chain Display fields (only
//!       rendered when named explicitly)
//!   - `transactions.balance_changes` - per-owner, per-coin-type balance deltas derived from the
//!     transaction's effects and input/output objects. For a failed transaction this contains only
//!     the gas charge.
//!   - `transactions.object_changes` - structured object changes (created, mutated, deleted,
//!     wrapped, unwrapped, published) derived from the transaction's effects and input/output
//!     objects.
//!
//! A read whose mask needs an object the node has pruned fails with
//! `FAILED_PRECONDITION`; narrow the `read_mask`.
//!
//! ## Event Fields
//! - `events` - includes all event fields (all events of all transactions in the checkpoint)
//!   - `events.bcs` - the full BCS-encoded event
//!   - `events.package_id` - the ID of the package that emitted the event
//!   - `events.module` - the module that emitted the event
//!   - `events.sender` - the sender that triggered the event
//!   - `events.event_type` - the type of the event
//!   - `events.bcs_contents` - the full BCS-encoded contents of the event
//!   - `events.json_contents` - the JSON-encoded contents of the event

use std::sync::Arc;

use futures::Stream;
use iota_grpc_types::{
    field::{FIELD_PATH_WILDCARD, FieldMaskTree, FieldMaskUtil, SERVER_RENDERED_FIELD_NAMES},
    google::rpc::bad_request::FieldViolation,
    read_masks::GET_CHECKPOINT_READ_MASK,
    v1::{
        checkpoint::Checkpoint, error_reason::ErrorReason, event::Event,
        ledger_service as grpc_ledger_service, transaction::ExecutedTransaction,
    },
};
use prost_types::FieldMask;
use tonic::{Request, Status};
use tracing::debug;

use super::LedgerGrpcService;
use crate::{
    error::RpcError,
    event_filter::EventFilter,
    metrics::RequestMetrics,
    transaction_filter::TransactionFilter,
    types::{CheckpointMasksAndFilters, CheckpointStreamResult},
};

/// Converts the proto filters to internal filters. Returns `invalid_argument`
/// if a filter is malformed or exceeds the depth or size limits.
fn convert_filters(
    transactions_filter: Option<iota_grpc_types::v1::filter::TransactionFilter>,
    events_filter: Option<iota_grpc_types::v1::filter::EventFilter>,
) -> Result<(Option<TransactionFilter>, Option<EventFilter>), Status> {
    // Convert proto filters to internal filters
    let transaction_filter = transactions_filter
        .map(TransactionFilter::try_from)
        .transpose()
        .map_err(|e| Status::invalid_argument(format!("invalid transaction filter: {e}")))?;

    let event_filter = events_filter
        .map(EventFilter::try_from)
        .transpose()
        .map_err(|e| Status::invalid_argument(format!("invalid event filter: {e}")))?;

    Ok((transaction_filter, event_filter))
}

fn is_valid_checkpoint_data_path(path: &str) -> bool {
    if path == FIELD_PATH_WILDCARD {
        return true;
    }
    let (head, rest) = match path.split_once('.') {
        Some((head, rest)) if !rest.is_empty() => (head, Some(rest)),
        Some((head, _)) => (head, None),
        None => (path, None),
    };
    let Some(rest) = rest else {
        return matches!(head, "checkpoint" | "transactions" | "events");
    };
    if rest == FIELD_PATH_WILDCARD {
        return false;
    }
    let rest = FieldMask::from_paths([rest]);
    match head {
        "checkpoint" => rest.validate::<Checkpoint>().is_ok(),
        "transactions" => rest.validate::<ExecutedTransaction>().is_ok(),
        "events" => rest.validate::<Event>().is_ok(),
        _ => false,
    }
}

/// Parses the read mask and filters of a checkpoint request. Returns
/// `invalid_argument` if either is malformed, or if a filter is set while
/// its part of the read mask is not.
fn parse_masks_and_filters(
    read_mask: Option<FieldMask>,
    transactions_filter: Option<iota_grpc_types::v1::filter::TransactionFilter>,
    events_filter: Option<iota_grpc_types::v1::filter::EventFilter>,
) -> Result<CheckpointMasksAndFilters, RpcError> {
    let read_mask = read_mask.unwrap_or_else(|| FieldMask::from_str(GET_CHECKPOINT_READ_MASK));
    if let Some(path) = read_mask
        .paths
        .iter()
        .find(|path| !is_valid_checkpoint_data_path(path))
    {
        Err(FieldViolation::new("read_mask")
            .with_description(format!("invalid read_mask path: {path}"))
            .with_reason(ErrorReason::FieldInvalid))?;
    }
    // Keep the server-rendered leaves (`json`/`display`/`json_name`/`json_contents`)
    // alongside their parent path, matching `validate_read_mask` on the object and
    // transaction endpoints, so a checkpoint request for an object subtree *and* one
    // of these fields renders the field instead of collapsing to the bare parent.
    let read_mask =
        FieldMaskTree::from_field_mask_with_exceptions(&read_mask, SERVER_RENDERED_FIELD_NAMES);

    // Extract checkpoint-related fields mask
    let checkpoint_mask = read_mask.subtree("checkpoint").unwrap_or_default();

    // Extract transactions mask if requested
    let transactions_mask = read_mask.subtree("transactions");

    // Extract the mask applied to each event if events are requested
    let events_mask = read_mask.subtree("events");

    // Convert proto filters to internal filters
    let (transaction_filter, event_filter) = convert_filters(transactions_filter, events_filter)?;

    if transaction_filter.is_some() && transactions_mask.is_none() {
        return Err(Status::invalid_argument(
            "transactions_filter requires transactions in read_mask",
        )
        .into());
    }
    if event_filter.is_some() && events_mask.is_none() {
        return Err(Status::invalid_argument("events_filter requires events in read_mask").into());
    }

    Ok(CheckpointMasksAndFilters {
        checkpoint_mask,
        transactions_mask,
        events_mask,
        transaction_filter,
        event_filter,
    })
}

/// Get checkpoint data based on the provided checkpoint ID (sequence number,
/// digest, or latest) and read mask.
///
/// # Request parameters
/// * `read_mask` - Optional field mask specifying which fields to include. If `None`, uses
///   [`GET_CHECKPOINT_READ_MASK`] as default. See [module-level
///   documentation](crate::ledger_service::get_checkpoint) for all available fields.
/// * `transactions_filter` - Optional filter to apply to transactions included in the checkpoint.
///   Only transactions matching the filter will be included in the response.
/// * `events_filter` - Optional filter to apply to events included in the checkpoint. Only events
///   matching the filter will be included in the response.
/// * `max_message_size_bytes` - Optional maximum message size in bytes that the client can handle.
///   The server will use this to limit the size of the response and avoid sending messages that are
///   too large.
/// * `checkpoint_id` - The identifier for the checkpoint to fetch. This can be one of:
///   - `sequence_number` - the sequence number of the checkpoint to fetch
///   - `digest` - the digest of the checkpoint to fetch
///   - `latest` - if set, fetches the latest checkpoint
pub(crate) fn get_checkpoint(
    service: &LedgerGrpcService,
    request: Request<grpc_ledger_service::GetCheckpointRequest>,
) -> Result<impl Stream<Item = CheckpointStreamResult> + Send, RpcError> {
    let metrics = RequestMetrics::from_extensions(request.extensions());
    let req = request.into_inner();
    metrics.record_requested_max_message_size(req.max_message_size_bytes);

    // determine if we need to get the checkpoint based on the sequential number,
    // digest or the latest one.
    let sequence_number = match req.checkpoint_id {
        Some(grpc_ledger_service::get_checkpoint_request::CheckpointId::SequenceNumber(seq)) => seq,
        Some(grpc_ledger_service::get_checkpoint_request::CheckpointId::Digest(digest)) => {
            let digest = (&digest)
                .try_into()
                .map_err(|e| Status::invalid_argument(format!("invalid checkpoint digest: {e}")))?;
            service
                .reader
                .get_checkpoint_sequence_number_by_digest(&digest)
                .map_err(|e| Status::internal(format!("failed to get checkpoint by digest: {e}")))?
                .ok_or(Status::not_found("checkpoint not found"))?
        }
        Some(grpc_ledger_service::get_checkpoint_request::CheckpointId::Latest(_)) => service
            .reader
            .get_latest_checkpoint_sequence_number()
            .map_err(|e| Status::internal(format!("failed to get latest checkpoint: {e}")))?
            .ok_or(Status::not_found("latest checkpoint not found"))?,
        None => {
            return Err(Status::invalid_argument("checkpoint_id must be provided").into());
        }
        Some(_) => {
            return Err(Status::invalid_argument("unknown checkpoint_id type").into());
        }
    };

    // Check if the requested checkpoint has been pruned
    let lowest_available = service
        .reader
        .get_lowest_available_checkpoint()
        .map_err(|e| Status::internal(format!("failed to get lowest available checkpoint: {e}")))?;
    if sequence_number < lowest_available {
        return Err(Status::not_found(format!(
            "Requested checkpoint {sequence_number} is below the lowest available checkpoint {lowest_available}"
        ))
        .into());
    }

    let client_max_message_size_bytes = req.max_message_size_bytes;

    debug!(
        "get_checkpoint called for seq={} with max_size={:?}",
        sequence_number, client_max_message_size_bytes
    );

    let max_message_size_bytes = service
        .config
        .max_message_size_client_bytes(client_max_message_size_bytes);

    // Parse the read_mask to determine what data to include
    let masks_and_filters =
        parse_masks_and_filters(req.read_mask, req.transactions_filter, req.events_filter)?;

    debug!(
        "Parsed read_mask: checkpoint_mask={}, transactions={}, events={}",
        masks_and_filters.checkpoint_mask,
        masks_and_filters.transactions_mask.is_some(),
        masks_and_filters.events_mask.is_some()
    );

    Ok(service.reader.get_checkpoint_data(
        sequence_number,
        Arc::new(masks_and_filters),
        max_message_size_bytes,
        service.config.max_json_move_value_size,
        metrics,
    ))
}

/// Stream checkpoint data based on the provided start and end sequence numbers
/// and read mask. This will continuously stream new checkpoints as they are
/// produced until the end sequence number is reached (if provided) or the
/// client disconnects.
///
/// # Request parameters
/// * `start_sequence_number` - Optional sequence number to start streaming from. If not provided,
///   starts from the next checkpoint produced after the request is received.
/// * `end_sequence_number` - Optional sequence number to end streaming at. If not provided,
///   continues streaming indefinitely until the client disconnects.
/// * `read_mask` - Optional field mask specifying which fields to include. If `None`, uses
///   [`GET_CHECKPOINT_READ_MASK`] as default. See [module-level
///   documentation](crate::ledger_service::get_checkpoint) for all available fields.
/// * `transactions_filter` - Optional filter to apply to transactions included in the streamed
///   checkpoints. Only transactions matching the filter will be included in the response.
/// * `events_filter` - Optional filter to apply to events included in the streamed checkpoints.
///   Only events matching the filter will be included in the response.
/// * `max_message_size_bytes` - Optional maximum message size in bytes that the client can handle.
///   The server will use this to limit the size of the response and avoid sending messages that are
///   too large.
pub(crate) fn stream_checkpoints(
    service: &LedgerGrpcService,
    request: Request<grpc_ledger_service::StreamCheckpointsRequest>,
) -> Result<impl Stream<Item = CheckpointStreamResult> + Send, RpcError> {
    let metrics = RequestMetrics::from_extensions(request.extensions());
    let req = request.into_inner();
    let start_sequence_number = req.start_sequence_number;
    let end_sequence_number = req.end_sequence_number;
    let client_max_message_size_bytes = req.max_message_size_bytes;
    metrics.record_requested_max_message_size(client_max_message_size_bytes);
    let filter_checkpoints = req.filter_checkpoints.unwrap_or(false);
    let progress_interval =
        std::time::Duration::from_millis(req.progress_interval_ms.unwrap_or(2000).max(500) as u64);

    debug!(
        "stream_checkpoints called with start={:?}, end={:?}, max_size={:?}, filter_checkpoints={}, progress_interval={:?}",
        start_sequence_number,
        end_sequence_number,
        client_max_message_size_bytes,
        filter_checkpoints,
        progress_interval
    );

    let max_message_size_bytes = service
        .config
        .max_message_size_client_bytes(client_max_message_size_bytes);

    // Parse the read_mask to determine what data to include
    let masks_and_filters =
        parse_masks_and_filters(req.read_mask, req.transactions_filter, req.events_filter)?;

    debug!(
        "Parsed read_mask: checkpoint_mask={}, transactions={}, events={}",
        masks_and_filters.checkpoint_mask,
        masks_and_filters.transactions_mask.is_some(),
        masks_and_filters.events_mask.is_some()
    );

    // Check if the requested checkpoint has been pruned
    if let Some(start) = start_sequence_number {
        let lowest_available = service
            .reader
            .get_lowest_available_checkpoint()
            .map_err(|e| {
                Status::internal(format!("failed to get lowest available checkpoint: {e}"))
            })?;
        if start < lowest_available {
            return Err(Status::not_found(format!(
                "Requested checkpoint {start} is below the lowest available checkpoint {lowest_available}"
            ))
            .into());
        }
    }

    // Validate filter_checkpoints constraints
    if filter_checkpoints
        && masks_and_filters.transaction_filter.is_none()
        && masks_and_filters.event_filter.is_none()
    {
        return Err(Status::invalid_argument(
            "filter_checkpoints requires at least one of transactions_filter or events_filter",
        )
        .into());
    }

    let subscription = service
        .checkpoint_data_broadcaster
        .subscribe()
        .ok_or_else(|| Status::unavailable("maximum concurrent stream subscribers reached"))?;
    let stream = Box::pin(service.reader.create_checkpoint_data_stream(
        subscription,
        start_sequence_number,
        end_sequence_number,
        Arc::new(masks_and_filters),
        max_message_size_bytes,
        service.config.max_json_move_value_size,
        service.cancellation_token.clone(),
        filter_checkpoints,
        progress_interval,
        metrics,
    ));
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use iota_grpc_types::v1::filter as proto_filter;

    use super::*;
    use crate::constants::MAX_FILTER_DEPTH;

    #[test]
    fn filters_over_the_limits_are_invalid_arguments() {
        let mut filter = proto_filter::TransactionFilter::default();
        filter.filter = Some(proto_filter::transaction_filter::Filter::TransactionKinds(
            Default::default(),
        ));
        for _ in 0..=MAX_FILTER_DEPTH {
            let mut not = proto_filter::NotTransactionFilter::default();
            not.filter = Some(Box::new(filter));
            filter = proto_filter::TransactionFilter::default();
            filter.filter = Some(proto_filter::transaction_filter::Filter::Negation(
                Box::new(not),
            ));
        }

        let status = convert_filters(Some(filter), None).unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(status.message().contains("levels"), "{}", status.message());
    }

    #[test]
    fn invalid_move_call_names_are_invalid_arguments() {
        let mut package_id = iota_grpc_types::v1::types::ObjectId::default();
        package_id.object_id = vec![0; 32].into();
        let mut move_call = proto_filter::MoveCallCommandFilter::default();
        move_call.package_id = Some(package_id);
        move_call.module = Some("my-module".to_string());
        let mut command = proto_filter::CommandFilter::default();
        command.filter = Some(proto_filter::command_filter::Filter::MoveCall(move_call));
        let mut filter = proto_filter::TransactionFilter::default();
        filter.filter = Some(proto_filter::transaction_filter::Filter::Command(command));

        let status = convert_filters(Some(filter), None).unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(
            status.message().contains("invalid module name"),
            "{}",
            status.message()
        );
    }

    #[test]
    fn default_read_mask_paths_are_valid() {
        for path in FieldMask::from_str(GET_CHECKPOINT_READ_MASK).paths {
            assert!(is_valid_checkpoint_data_path(&path), "{path}");
        }
    }

    #[test]
    fn checkpoint_data_paths() {
        for path in [
            "*",
            "checkpoint",
            "transactions",
            "events",
            "transactions.effects",
            "transactions.transaction",
        ] {
            assert!(is_valid_checkpoint_data_path(path), "{path}");
        }
        for path in [
            "",
            "transaction",
            "executed_transactions",
            "transactions.no_such_field",
            "checkpoint.*",
            "transactions.*",
            "events.*",
        ] {
            assert!(!is_valid_checkpoint_data_path(path), "{path}");
        }
    }
}
