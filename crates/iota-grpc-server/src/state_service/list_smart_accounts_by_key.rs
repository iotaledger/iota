// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use iota_grpc_types::{
    google::rpc::bad_request::FieldViolation,
    read_masks::LIST_OWNED_OBJECTS_READ_MASK,
    v1::{
        error_reason::ErrorReason,
        object::Object,
        state_service::{ListSmartAccountsByKeyRequest, ListSmartAccountsByKeyResponse},
    },
};
use iota_sdk_types::{ObjectId, SignatureScheme};
use iota_types::{
    account_abstraction::builtin_authenticator_functions::PublicKeyFieldName,
    dynamic_field::derive_dynamic_field_id, move_public_key::MovePublicKey,
};
use prost::Message;
use serde::{Deserialize, Serialize};

use crate::{
    constants::validate_max_message_size,
    error::RpcError,
    metrics::{RequestMetrics, ResponseItemKind},
    types::GrpcReader,
    validation::{
        decode_page_token, encode_page_token, page_token_mismatch, validate_page_size,
        validate_read_mask,
    },
};

const DEFAULT_PAGE_SIZE: u32 = 50;
const MAX_PAGE_SIZE: u32 = 1000;

#[derive(Serialize, Deserialize)]
struct PageToken {
    scheme: u8,
    public_key: Vec<u8>,
    cursor: ObjectId,
}

/// The public key of the request, checked as the Move `public_key::create`
/// function checks it.
fn require_public_key(
    scheme: Option<u32>,
    public_key: Option<prost::bytes::Bytes>,
) -> Result<MovePublicKey, RpcError> {
    let invalid = |field: &str, description: String| -> RpcError {
        FieldViolation::new(field)
            .with_description(description)
            .with_reason(ErrorReason::FieldInvalid)
            .into()
    };
    let missing = |field: &str| -> RpcError {
        FieldViolation::new(field)
            .with_description(format!("{field} is required"))
            .with_reason(ErrorReason::FieldMissing)
            .into()
    };

    let flag = scheme.ok_or_else(|| missing("scheme"))?;
    let scheme = u8::try_from(flag)
        .ok()
        .and_then(|flag| SignatureScheme::from_byte(flag).ok())
        .ok_or_else(|| invalid("scheme", format!("unknown signature scheme flag {flag}")))?;
    let public_key = public_key.ok_or_else(|| missing("public_key"))?;
    MovePublicKey::new(scheme, public_key.to_vec())
        .map_err(|e| invalid("public_key", format!("invalid public_key: {e}")))
}

#[tracing::instrument(skip(reader, metrics))]
pub(crate) fn list_smart_accounts_by_key(
    reader: Arc<GrpcReader>,
    max_json_move_value_size: usize,
    metrics: &RequestMetrics,
    ListSmartAccountsByKeyRequest {
        scheme,
        public_key,
        page_size,
        page_token,
        read_mask,
        max_message_size_bytes,
        ..
    }: ListSmartAccountsByKeyRequest,
) -> Result<ListSmartAccountsByKeyResponse, RpcError> {
    metrics.record_requested_max_message_size(max_message_size_bytes);
    let public_key = require_public_key(scheme, public_key)?;
    let read_mask = validate_read_mask::<Object>(read_mask, LIST_OWNED_OBJECTS_READ_MASK)?;
    let page_size = validate_page_size(page_size, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE);
    let max_message_size = validate_max_message_size(max_message_size_bytes)?;

    let page_token: Option<PageToken> = decode_page_token(&page_token)?;
    if let Some(ref t) = page_token {
        if t.scheme != public_key.scheme_flag() || t.public_key != public_key.raw_bytes() {
            return Err(page_token_mismatch());
        }
    }
    let next_page_token = |cursor: ObjectId| {
        encode_page_token(&PageToken {
            scheme: public_key.scheme_flag(),
            public_key: public_key.raw_bytes().to_vec(),
            cursor,
        })
    };

    let mut iter = reader.account_key_iter(&public_key, page_token.map(|t| t.cursor))?;

    // The object store is indexed ahead of the RPC index, so an index row can
    // name an account that has since rotated or detached the key. When the
    // index has caught up to the latest executed checkpoint every row is
    // current; otherwise each returned account is re-checked below.
    //
    // The two reads are not atomic: a checkpoint committed between them can
    // leave this `true` while the object store has already moved past the
    // index, so a row at most one checkpoint stale may be returned without the
    // re-check. That lag is within this endpoint's contract (the index follows
    // the node's executed checkpoints) and self-corrects on the next request,
    // so it is accepted rather than guarded against.
    let index_current =
        reader.indexed_checkpoint()? == reader.get_latest_checkpoint_sequence_number()?;

    let mut accounts = Vec::with_capacity(page_size);
    let mut size_bytes = 0usize;
    let mut last_cursor: Option<ObjectId> = None;

    for result in iter.by_ref() {
        let account_id = result.map_err(RpcError::from)?;

        let Some(account) = reader.get_object(&account_id).map_err(RpcError::from)? else {
            // An index row whose account is not in the object store is
            // skipped rather than failing the page.
            tracing::debug!("account {account_id} not found while listing a key's accounts");
            continue;
        };

        if !index_current && !account_still_holds_key(&reader, &account_id, &public_key)? {
            // The index lags the object store, and this account has rotated or
            // detached the key since it was indexed.
            tracing::debug!("account {account_id} no longer holds the queried key; skipping");
            continue;
        }

        let merged =
            crate::merge::merge_object(account, &reader, max_json_move_value_size, &read_mask)
                .map_err(|e| e.with_context("failed to merge object"))?;

        let item_size = merged.encoded_len();

        if !accounts.is_empty() && size_bytes + item_size > max_message_size {
            return Ok(ListSmartAccountsByKeyResponse::default()
                .with_smart_accounts(accounts)
                .with_next_page_token(next_page_token(
                    last_cursor.expect("accounts is non-empty"),
                )));
        }

        // Recorded only for items kept in this page, so the boundary item that
        // rolls to the next page is not counted twice.
        metrics.record_response_item(ResponseItemKind::SmartAccount, item_size);
        last_cursor = Some(account_id);
        accounts.push(merged);
        size_bytes += item_size;

        if accounts.len() >= page_size {
            break;
        }
    }

    let has_more = iter.next().transpose().map_err(RpcError::from)?.is_some();

    let mut response = ListSmartAccountsByKeyResponse::default().with_smart_accounts(accounts);
    if has_more {
        if let Some(cursor) = last_cursor {
            response = response.with_next_page_token(next_page_token(cursor));
        }
    }
    Ok(response)
}

/// Whether the object store still shows `account_id`'s built-in authenticator
/// key as `public_key`. The object store is indexed ahead of the RPC index, so
/// this drops an index row for a key the account has since rotated or detached.
///
/// Reads the account's singleton `PublicKeyFieldName` dynamic field and
/// compares its key: a missing field (detached) or a different key (rotated)
/// both read as no longer held.
fn account_still_holds_key(
    reader: &GrpcReader,
    account_id: &ObjectId,
    public_key: &MovePublicKey,
) -> Result<bool, RpcError> {
    let field_id = derive_dynamic_field_id(
        *account_id,
        &PublicKeyFieldName::tag().into(),
        &PublicKeyFieldName::default().to_bcs_bytes(),
    )
    .map_err(RpcError::from)?;
    let Some(field) = reader.get_object(&field_id).map_err(RpcError::from)? else {
        return Ok(false);
    };
    let Some(move_object) = field.data.as_opt_struct() else {
        return Ok(false);
    };
    let decoded: Result<(ObjectId, PublicKeyFieldName, MovePublicKey), _> =
        bcs::from_bytes(move_object.contents());
    Ok(matches!(decoded, Ok((_, _, key)) if &key == public_key))
}
