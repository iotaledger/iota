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
use iota_sdk_move_types::iota_framework::public_key::{AccountPublicKeyError, PublicKey};
use iota_sdk_types::{ObjectId, SignatureScheme};
use iota_types::account_abstraction::builtin_authenticator_functions::account_key_id;
use prost::Message;
use serde::{Deserialize, Serialize};

use crate::{
    constants::effective_max_message_size,
    error::RpcError,
    metrics::{RequestMetrics, ResponseItemKind},
    types::GrpcReader,
    utils::ListPageMessageSizeBudget,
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
    raw_bytes: Option<prost::bytes::Bytes>,
) -> Result<PublicKey, RpcError> {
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
    let raw_bytes = raw_bytes.ok_or_else(|| missing("raw_bytes"))?;
    PublicKey::new(scheme, raw_bytes.to_vec()).map_err(|e| match e {
        AccountPublicKeyError::Scheme(_) => invalid(
            "scheme",
            format!("scheme cannot be used by an account: {e}"),
        ),
        _ => invalid("raw_bytes", format!("invalid raw_bytes: {e}")),
    })
}

/// Lists the `SmartAccount`s the request's public key is attached to.
///
/// A MultiSig key is keyed on its whole committee, so a request with one
/// member's key does not return the account.
#[tracing::instrument(skip(reader, metrics))]
pub(crate) fn list_smart_accounts_by_key(
    reader: Arc<GrpcReader>,
    max_json_move_value_size: usize,
    metrics: &RequestMetrics,
    operator_max_message_size_bytes: u32,
    ListSmartAccountsByKeyRequest {
        scheme,
        raw_bytes,
        page_size,
        page_token,
        read_mask,
        max_message_size_bytes: client_max_message_size_bytes,
        ..
    }: ListSmartAccountsByKeyRequest,
) -> Result<ListSmartAccountsByKeyResponse, RpcError> {
    metrics.record_requested_max_message_size(client_max_message_size_bytes);
    let public_key = require_public_key(scheme, raw_bytes)?;
    let key_id = account_key_id(&public_key);
    let read_mask = validate_read_mask::<Object>(read_mask, LIST_OWNED_OBJECTS_READ_MASK)?;
    let page_size = validate_page_size(page_size, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let max_message_size = effective_max_message_size(
        client_max_message_size_bytes,
        operator_max_message_size_bytes,
    )?;

    let page_token: Option<PageToken> = decode_page_token(&page_token)?;
    if let Some(ref t) = page_token {
        if t.scheme != public_key.scheme.flag || t.public_key != public_key.raw_bytes {
            return Err(page_token_mismatch());
        }
    }
    let next_page_token = |cursor: ObjectId| {
        encode_page_token(&PageToken {
            scheme: public_key.scheme.flag,
            public_key: public_key.raw_bytes.clone(),
            cursor,
        })
    };
    // Every cursor gives a page token of the same length.
    let mut message_size_budget =
        ListPageMessageSizeBudget::new(max_message_size, next_page_token(ObjectId::ZERO).len());

    let mut iter = reader.account_key_iter_by_id(key_id, page_token.map(|t| t.cursor))?;

    // A row can briefly outlive a key rotation or detach: the index trails the
    // node's executed checkpoints by at most the checkpoint being committed, so
    // right after a rotation a row names the account for about one checkpoint
    // before it is removed. That lag is within this endpoint's contract and
    // self-corrects on the next request, and a wallet re-reads each returned
    // account anyway, so the rows are listed as the index holds them.
    let mut accounts = Vec::with_capacity(page_size);
    let mut last_cursor: Option<ObjectId> = None;

    for result in iter.by_ref() {
        let account_id = result.map_err(RpcError::from)?;

        let Some(account) = reader.get_object(&account_id).map_err(RpcError::from)? else {
            // An index row whose account is not in the object store is
            // skipped rather than failing the page.
            tracing::debug!("account {account_id} not found while listing a key's accounts");
            continue;
        };

        let merged =
            crate::merge::merge_object(account, &reader, max_json_move_value_size, &read_mask)
                .map_err(|e| e.with_context("failed to merge object"))?;

        let item_size = merged.encoded_len();

        if !message_size_budget.try_add_item(item_size) {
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
