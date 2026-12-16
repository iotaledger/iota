// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use iota_grpc_types::{
    google::rpc::bad_request::FieldViolation,
    read_masks::LIST_OWNED_OBJECTS_READ_MASK,
    v1::{
        error_reason::ErrorReason,
        object::Object,
        state_service::{ListOwnedObjectsRequest, ListOwnedObjectsResponse},
    },
};
use iota_node_storage::PageIter;
use iota_sdk_types::{Address, ObjectId, StructTag};
use iota_types::storage::PageSnapshotRef;
use prost::Message;
use serde::{Deserialize, Serialize};

use crate::{
    constants::{MAX_ROWS_READ_PER_PAGE, effective_max_message_size},
    error::RpcError,
    metrics::{RequestMetrics, ResponseItemKind},
    types::{GrpcReader, OwnedObjectCursor},
    utils::{ListPageMessageSizeBudget, shorten_parse_error},
    validation::{
        decode_page_token, encode_page_token, page_token_mismatch, require_address,
        validate_page_size, validate_read_mask,
    },
};

const DEFAULT_PAGE_SIZE: u32 = 50;
const MAX_PAGE_SIZE: u32 = 1000;

#[derive(Serialize, Deserialize)]
struct PageToken {
    owner: Address,
    object_type: Option<StructTag>,
    cursor: OwnedObjectCursor,
    /// The snapshot the next page reads from, so that the pages of one query
    /// do not change while the node keeps indexing checkpoints.
    snapshot: Option<PageSnapshotRef>,
}

#[tracing::instrument(skip(reader, metrics))]
pub(crate) fn list_owned_objects(
    reader: Arc<GrpcReader>,
    max_json_move_value_size: usize,
    metrics: &RequestMetrics,
    operator_max_message_size_bytes: u32,
    ListOwnedObjectsRequest {
        owner,
        page_size,
        page_token,
        read_mask,
        object_type,
        max_message_size_bytes: client_max_message_size_bytes,
        ..
    }: ListOwnedObjectsRequest,
) -> Result<ListOwnedObjectsResponse, RpcError> {
    metrics.record_requested_max_message_size(client_max_message_size_bytes);
    let owner_address = require_address(&owner, "owner")?;

    let read_mask = validate_read_mask::<Object>(read_mask, LIST_OWNED_OBJECTS_READ_MASK)?;

    // Parse optional object type filter
    let type_filter = object_type
        .as_deref()
        .map(|t| {
            iota_types::parse_iota_struct_tag(t).map_err(|e| {
                FieldViolation::new("object_type")
                    .with_description(format!("invalid object_type: {}", shorten_parse_error(e)))
                    .with_reason(ErrorReason::FieldInvalid)
            })
        })
        .transpose()?;

    let page_size = validate_page_size(page_size, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let max_message_size = effective_max_message_size(
        client_max_message_size_bytes,
        operator_max_message_size_bytes,
    )?;

    let page_token: Option<PageToken> = decode_page_token(&page_token)?;
    if let Some(ref t) = page_token {
        if t.owner != owner_address || t.object_type != type_filter {
            return Err(page_token_mismatch());
        }
    }

    let cursor = page_token.as_ref().map(|t| &t.cursor);
    let requested_snapshot = page_token.as_ref().and_then(|t| t.snapshot);

    let PageIter { mut iter, snapshot } = reader.account_owned_objects_info_page_iter(
        owner_address,
        cursor,
        type_filter.clone(),
        requested_snapshot,
    )?;
    let page_token = |cursor| PageToken {
        owner: owner_address,
        object_type: type_filter.clone(),
        cursor,
        snapshot,
    };
    let next_page_token = |cursor| {
        if let Some(snapshot) = snapshot {
            reader.extend_page_snapshot(snapshot);
        }
        encode_page_token(&page_token(cursor))
    };
    // A cursor with a balance gives the longest page token.
    let longest_page_token = encode_page_token(&page_token(OwnedObjectCursor {
        object_type_identifier: 0,
        object_type_params: 0,
        inverted_balance: Some(0),
        object_id: ObjectId::ZERO,
    }));
    let mut message_size_budget =
        ListPageMessageSizeBudget::new(max_message_size, longest_page_token.len());

    let mut objects = Vec::with_capacity(page_size);
    // The last row read, whether returned or skipped; the next page continues
    // after it.
    let mut last_cursor: Option<OwnedObjectCursor> = None;
    let mut read = 0usize;

    for result in iter.by_ref() {
        let (info, item_cursor) = result.map_err(RpcError::from)?;
        read += 1;

        let object = match reader.get_object_by_key(&info.object_id, info.version) {
            Ok(Some(obj)) => obj,
            Ok(None) => {
                tracing::debug!(
                    "object {}:{} not found while iterating owned objects, skipping",
                    info.object_id,
                    info.version,
                );

                // Skip any object that is no longer found (e.g. transferred or deleted between
                // the index scan and the fetch).
                last_cursor = Some(item_cursor);
                if read >= MAX_ROWS_READ_PER_PAGE {
                    break;
                }
                continue;
            }
            Err(e) => Err(RpcError::from(e))?,
        };

        let merged =
            crate::merge::merge_object(object, &reader, max_json_move_value_size, &read_mask)
                .map_err(|e| e.with_context("failed to merge object"))?;

        let item_size = merged.encoded_len();
        metrics.record_response_item(ResponseItemKind::OwnedObject, item_size);

        if !message_size_budget.try_add_item(item_size) {
            let response = ListOwnedObjectsResponse::default()
                .with_objects(objects)
                .with_next_page_token(next_page_token(last_cursor.expect("objects is non-empty")));
            return Ok(response);
        }

        last_cursor = Some(item_cursor);
        objects.push(merged);

        if objects.len() >= page_size || read >= MAX_ROWS_READ_PER_PAGE {
            break;
        }
    }

    // Check if there are more items.
    let has_more = iter.next().transpose().map_err(RpcError::from)?.is_some();

    let mut response = ListOwnedObjectsResponse::default().with_objects(objects);
    if has_more {
        if let Some(cursor) = last_cursor {
            response = response.with_next_page_token(next_page_token(cursor));
        }
    }

    Ok(response)
}
