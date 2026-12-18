// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use iota_grpc_types::{
    field::FieldMaskTree,
    read_masks::LIST_DYNAMIC_FIELDS_READ_MASK,
    v1::{
        bcs::BcsData,
        dynamic_field::DynamicField,
        state_service::{ListDynamicFieldsRequest, ListDynamicFieldsResponse},
    },
};
use iota_node_storage::PageIter;
use iota_sdk_types::{ObjectId, TypeTag};
use iota_types::{dynamic_field::visitor as DFV, object::Object, storage::PageSnapshotRef};
use prost::Message;
use serde::{Deserialize, Serialize};

use crate::{
    constants::{MAX_ROWS_READ_PER_PAGE, effective_max_message_size},
    error::RpcError,
    metrics::{RequestMetrics, ResponseItemKind},
    types::GrpcReader,
    utils::ListPageMessageSizeBudget,
    validation::{
        decode_page_token, encode_page_token, page_token_mismatch, require_object_id,
        validate_page_size, validate_read_mask,
    },
};

const DEFAULT_PAGE_SIZE: u32 = 50;
const MAX_PAGE_SIZE: u32 = 1000;

#[derive(Serialize, Deserialize)]
struct PageToken {
    parent: ObjectId,
    cursor: ObjectId,
    /// The snapshot the next page reads from, so that the pages of one query
    /// do not change while the node keeps indexing checkpoints.
    snapshot: Option<PageSnapshotRef>,
}

/// Check whether the read mask requests any field that requires loading the
/// actual field object from storage.
///
/// Only `parent` and `field_id` come from the index key; all other fields
/// require loading and deserializing the `Field<Name, Value>` object.
fn should_load_field(mask: &FieldMaskTree) -> bool {
    [
        DynamicField::KIND_FIELD.name,
        DynamicField::NAME_FIELD.name,
        DynamicField::VALUE_FIELD.name,
        DynamicField::VALUE_TYPE_FIELD.name,
        DynamicField::CHILD_ID_FIELD.name,
        DynamicField::FIELD_OBJECT_FIELD.name,
        DynamicField::CHILD_OBJECT_FIELD.name,
        DynamicField::JSON_NAME_FIELD.name,
    ]
    .into_iter()
    .any(|field| mask.contains(field))
}

/// Build a [`DynamicField`] proto for a single dynamic field entry.
///
/// `parent` and `field_id` are set from the index key.  All other fields
/// (kind, name, value, child_id, etc.) are populated by loading the actual
/// field object when the read mask requests them; `None` when that object is
/// gone.
fn get_dynamic_field(
    reader: &Arc<GrpcReader>,
    parent: &ObjectId,
    field_id: &ObjectId,
    max_json_move_value_size: usize,
    read_mask: &FieldMaskTree,
    load_field: bool,
) -> Result<Option<DynamicField>, RpcError> {
    let mut message = DynamicField::default();

    if read_mask.contains(DynamicField::PARENT_FIELD.name) {
        message.parent = Some(crate::validation::object_id_proto(parent));
    }

    if read_mask.contains(DynamicField::FIELD_ID_FIELD.name) {
        message.field_id = Some(crate::validation::object_id_proto(field_id));
    }

    // Conditionally load the field object to populate the heavy fields.
    // Loading is best-effort: on a recoverable failure (missing layout,
    // deserialization error) the item is still returned with whatever fields
    // were populated before the failure — the index fields and, when requested,
    // `field_object` — so clients see every item and can detect partial data
    // from the absence of the fields they asked for. A field whose object is
    // gone is skipped.
    if load_field {
        let field_object = match reader.get_object(field_id) {
            Ok(Some(field_object)) => field_object,
            Ok(None) => {
                // Removed since the index row was read, so it has nothing
                // left to show.
                tracing::debug!(
                    "dynamic field object {field_id} referenced by index but not found in object store"
                );
                return Ok(None);
            }
            Err(e) => {
                tracing::warn!("error loading dynamic field object {field_id}: {e}");
                return Ok(Some(message));
            }
        };
        if let Err(e) = load_dynamic_field(
            reader,
            field_id,
            &field_object,
            max_json_move_value_size,
            read_mask,
            &mut message,
        ) {
            tracing::warn!("error loading dynamic field object {field_id}: {e}");
            // Return the item with its already-populated fields rather than
            // silently dropping it.
        }
    }

    Ok(Some(message))
}

/// Populate fields from `field_object`, the object of the field `field_id`,
/// based on the read mask.
///
/// Populates: `kind`, `name`, `json_name`, `value`, `value_type`, `child_id`,
/// `field_object`, `child_object`.
fn load_dynamic_field(
    reader: &Arc<GrpcReader>,
    field_id: &ObjectId,
    field_object: &Object,
    max_json_move_value_size: usize,
    read_mask: &FieldMaskTree,
    message: &mut DynamicField,
) -> Result<(), RpcError> {
    let Some(move_object) = field_object.data.as_opt_struct() else {
        return Ok(());
    };

    let struct_tag = move_object.struct_tag();

    // Only proceed if this is actually a `Field<Name, Value>` type.
    if !struct_tag.is_dynamic_field() {
        return Ok(());
    }

    // Every decoded field below comes from the `Field<Name, Value>` layout.
    // Resolving that layout is the expensive step, so resolve it at most once:
    // skip it entirely when no decoded field is requested, and reuse it for
    // `field_object`'s `json` rather than resolving the same type again.
    let needs_field = read_mask.contains(DynamicField::KIND_FIELD.name)
        || read_mask.contains(DynamicField::NAME_FIELD.name)
        || crate::utils::mask_names_field(read_mask, DynamicField::JSON_NAME_FIELD.name)
        || read_mask.contains(DynamicField::VALUE_FIELD.name)
        || read_mask.contains(DynamicField::VALUE_TYPE_FIELD.name)
        || read_mask.contains(DynamicField::CHILD_ID_FIELD.name)
        || read_mask
            .subtree(DynamicField::CHILD_OBJECT_FIELD.name)
            .is_some();

    let field_layout = if needs_field {
        match reader
            .get_type_layout(&TypeTag::from(struct_tag.clone()))
            .map_err(RpcError::from)?
        {
            Some(layout) => Some(layout),
            None => {
                tracing::warn!(
                    "unable to load layout for dynamic field object {field_id}, \
                     returning partial fields"
                );
                None
            }
        }
    } else {
        None
    };

    // The decoded index fields and the `field_object` merge below are
    // independent best-effort steps: run each so a failure in one does not drop
    // the fields the other already populated. `get_dynamic_field` logs the
    // returned error and keeps whatever was populated.
    let decoded_fields: Result<(), RpcError> = (|| {
        if let Some(layout) = field_layout.as_ref() {
            let field =
                DFV::FieldVisitor::deserialize(move_object.contents(), layout).map_err(|e| {
                    RpcError::from(e).with_context("failed to deserialize dynamic field")
                })?;

            if read_mask.contains(DynamicField::KIND_FIELD.name) {
                use iota_grpc_types::v1::dynamic_field::dynamic_field::DynamicFieldKind;
                let kind = match field.kind {
                    iota_types::dynamic_field::DynamicFieldType::DynamicField => {
                        DynamicFieldKind::Field.into()
                    }
                    iota_types::dynamic_field::DynamicFieldType::DynamicObject => {
                        DynamicFieldKind::Object.into()
                    }
                };
                message.kind = Some(kind);
            }

            if read_mask.contains(DynamicField::NAME_FIELD.name) {
                message.name = Some(BcsData::default().with_data(field.name_bytes.to_vec()));
            }

            // The field's layout is already resolved above, so render the name's
            // JSON directly from it rather than resolving the type again.
            if crate::utils::mask_names_field(read_mask, DynamicField::JSON_NAME_FIELD.name) {
                message.json_name = crate::utils::render_json_with_layout(
                    max_json_move_value_size,
                    field.name_layout,
                    field.name_bytes,
                );
            }

            if read_mask.contains(DynamicField::VALUE_FIELD.name) {
                message.value = Some(BcsData::default().with_data(field.value_bytes.to_vec()));
            }

            match field
                .value_metadata()
                .map_err(|e| RpcError::from(anyhow::Error::from(e)))?
            {
                DFV::ValueMetadata::DynamicField(type_tag) => {
                    if read_mask.contains(DynamicField::VALUE_TYPE_FIELD.name) {
                        message.value_type = Some(type_tag.to_canonical_string(true));
                    }
                }
                DFV::ValueMetadata::DynamicObjectField(object_id) => {
                    if read_mask.contains(DynamicField::CHILD_ID_FIELD.name) {
                        message.child_id = Some(crate::validation::object_id_proto(&object_id));
                    }

                    if read_mask.contains(DynamicField::VALUE_TYPE_FIELD.name)
                        || read_mask.contains(DynamicField::CHILD_OBJECT_FIELD.name)
                    {
                        // Missing child object is recoverable (eventually-consistent
                        // index) — leave the child-dependent fields unset.
                        if let Some(child_object) =
                            reader.get_object(&object_id).map_err(RpcError::from)?
                        {
                            // For DynamicObjectField entries, `value` contains the
                            // BCS-encoded ObjectId of the child (the on-chain
                            // `Field<Name, ID>` wrapper), while `value_type` is set
                            // to the child object's actual type (e.g.
                            // `0x2::coin::Coin<0x2::iota::IOTA>`).
                            //
                            // Clients should use `child_object` to access the full
                            // object, not BCS-decode `value` using `value_type`.
                            if read_mask.contains(DynamicField::VALUE_TYPE_FIELD.name) {
                                if let Some(struct_tag) = child_object.struct_tag() {
                                    let type_tag = TypeTag::from(struct_tag);
                                    message.value_type = Some(type_tag.to_canonical_string(true));
                                }
                            }

                            if let Some(submask) =
                                read_mask.subtree(DynamicField::CHILD_OBJECT_FIELD.name)
                            {
                                let merged = crate::merge::merge_object(
                                    child_object,
                                    reader,
                                    max_json_move_value_size,
                                    &submask,
                                )
                                .map_err(|e: RpcError| {
                                    e.with_context("failed to merge child object")
                                })?;
                                message.child_object = Some(merged);
                            }
                        } else {
                            tracing::warn!(
                                "child object {object_id} referenced by dynamic field {field_id} \
                             not found, leaving child fields unset"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    })();

    // `field_object` is the `Field<Name, Value>` wrapper object itself. Its
    // reference and `bcs` fields render straight from the already-loaded object;
    // its `json`, when requested, reuses `field_layout` resolved above instead
    // of resolving the same type a second time (`None` falls back to resolving
    // on demand, which happens only when no decoded field pulled the layout in).
    // Run independently of the decoded fields above, so neither failure drops
    // the other's fields.
    let field_object_merged: Result<(), RpcError> = (|| {
        if let Some(submask) = read_mask.subtree(DynamicField::FIELD_OBJECT_FIELD.name) {
            let merged = crate::merge::merge_object_with_layout(
                field_object.clone(),
                reader,
                max_json_move_value_size,
                &submask,
                field_layout.as_ref(),
            )
            .map_err(|e: RpcError| e.with_context("failed to merge field object"))?;
            message.field_object = Some(merged);
        }
        Ok(())
    })();

    decoded_fields.and(field_object_merged)
}

#[tracing::instrument(skip(reader, metrics))]
pub(crate) fn list_dynamic_fields(
    reader: Arc<GrpcReader>,
    max_json_move_value_size: usize,
    metrics: &RequestMetrics,
    operator_max_message_size_bytes: u32,
    ListDynamicFieldsRequest {
        parent,
        page_size,
        page_token,
        read_mask,
        max_message_size_bytes: client_max_message_size_bytes,
        ..
    }: ListDynamicFieldsRequest,
) -> Result<ListDynamicFieldsResponse, RpcError> {
    metrics.record_requested_max_message_size(client_max_message_size_bytes);
    let parent_id = require_object_id(&parent, "parent")?;
    let read_mask = validate_read_mask::<DynamicField>(read_mask, LIST_DYNAMIC_FIELDS_READ_MASK)?;
    let page_size = validate_page_size(page_size, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let max_message_size = effective_max_message_size(
        client_max_message_size_bytes,
        operator_max_message_size_bytes,
    )?;

    let page_token: Option<PageToken> = decode_page_token(&page_token)?;
    if let Some(ref t) = page_token {
        if t.parent != parent_id {
            return Err(page_token_mismatch());
        }
    }

    let cursor = page_token.as_ref().map(|t| t.cursor);
    let requested_snapshot = page_token.and_then(|t| t.snapshot);
    let load_field = should_load_field(&read_mask);

    let PageIter { mut iter, snapshot } =
        reader.dynamic_field_page_iter(parent_id, cursor, requested_snapshot)?;
    let page_token = |cursor| PageToken {
        parent: parent_id,
        cursor,
        snapshot,
    };
    let next_page_token = |cursor| {
        if let Some(snapshot) = snapshot {
            reader.extend_page_snapshot(snapshot);
        }
        encode_page_token(&page_token(cursor))
    };
    // Every cursor gives a page token of the same length.
    let mut message_size_budget = ListPageMessageSizeBudget::new(
        max_message_size,
        encode_page_token(&page_token(ObjectId::ZERO)).len(),
    );

    let mut items = Vec::with_capacity(page_size);
    // The last row read, whether returned or skipped; the next page continues
    // after it.
    let mut last_read: Option<ObjectId> = None;
    let mut read = 0usize;

    for result in iter.by_ref() {
        let key = result.map_err(RpcError::from)?;
        let field_id = key.field_id;
        read += 1;

        let Some(df) = get_dynamic_field(
            &reader,
            &parent_id,
            &field_id,
            max_json_move_value_size,
            &read_mask,
            load_field,
        )?
        else {
            last_read = Some(field_id);
            if read >= MAX_ROWS_READ_PER_PAGE {
                break;
            }
            continue;
        };

        let item_size = df.encoded_len();
        metrics.record_response_item(ResponseItemKind::DynamicField, item_size);

        // If adding this item would exceed the message size limit, stop.
        // Always include at least one item to guarantee forward progress.
        // The current item doesn't fit — it becomes the start of the next
        // page, which continues after the last row read before it.
        if !message_size_budget.try_add_item(item_size) {
            let response = ListDynamicFieldsResponse::default()
                .with_dynamic_fields(items)
                .with_next_page_token(next_page_token(last_read.expect("items is non-empty")));
            return Ok(response);
        }

        items.push(df);
        last_read = Some(field_id);

        if items.len() >= page_size || read >= MAX_ROWS_READ_PER_PAGE {
            break;
        }
    }

    // Check if there are more items beyond what we returned.
    let has_more = iter.next().transpose().map_err(RpcError::from)?.is_some();

    let mut response = ListDynamicFieldsResponse::default().with_dynamic_fields(items);
    if has_more {
        if let Some(cursor_id) = last_read {
            response = response.with_next_page_token(next_page_token(cursor_id));
        }
    }

    Ok(response)
}
