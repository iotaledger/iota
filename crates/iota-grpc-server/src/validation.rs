// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_grpc_types::{
    field::{FieldMaskTree, FieldMaskUtil, MessageFields, SERVER_RENDERED_FIELD_NAMES},
    google::rpc::bad_request::FieldViolation,
    v1::{
        error_reason::ErrorReason,
        types::{Address as GrpcAddress, ObjectId as ProtoObjectId},
    },
};
use iota_sdk_types::{Address, ObjectId};
use prost_types::FieldMask;

use crate::error::RpcError;

/// Parse and validate a read mask, falling back to a default if not provided.
pub(crate) fn validate_read_mask<M: MessageFields>(
    read_mask: Option<FieldMask>,
    default: &str,
) -> Result<FieldMaskTree, RpcError> {
    let read_mask = read_mask.unwrap_or_else(|| FieldMask::from_str(default));
    read_mask.validate::<M>().map_err(|path| {
        FieldViolation::new("read_mask")
            .with_description(format!("invalid read_mask path: {path}"))
            .with_reason(ErrorReason::FieldInvalid)
    })?;
    // Keep explicit-only leaves (`json`/`display`/`json_name`/`json_contents`)
    // alongside their parent path, so a request for a parent *and* one of these
    // fields renders the field rather than collapsing to the bare parent.
    Ok(FieldMaskTree::from_field_mask_with_exceptions(
        &read_mask,
        SERVER_RENDERED_FIELD_NAMES,
    ))
}

/// Validate and extract a required `ObjectId` proto field as an internal
/// `ObjectId`.
pub(crate) fn require_object_id(
    field: &Option<ProtoObjectId>,
    field_name: &str,
) -> Result<ObjectId, RpcError> {
    field
        .as_ref()
        .ok_or_else(|| {
            FieldViolation::new(field_name)
                .with_description(format!("{field_name} is required"))
                .with_reason(ErrorReason::FieldMissing)
        })?
        .object_id()
        .map_err(|e| {
            FieldViolation::new(field_name)
                .with_description(format!("invalid {field_name}: {e}"))
                .with_reason(ErrorReason::FieldInvalid)
                .into()
        })
}

/// Validate and clamp a `page_size` parameter.
///
/// - `None` → `default`
/// - `Some(0)` → `InvalidArgument`
/// - `Some(n)` where `n > max` → `max`
/// - Otherwise → `n`
pub(crate) fn validate_page_size(
    page_size: Option<u32>,
    default: u32,
    max: u32,
) -> Result<usize, RpcError> {
    match page_size {
        None => Ok(default as usize),
        Some(0) => Err(FieldViolation::new("page_size")
            .with_description("page_size must be greater than 0")
            .with_reason(ErrorReason::FieldInvalid)
            .into()),
        Some(n) => Ok(n.min(max) as usize),
    }
}

/// Decode and validate a BCS-encoded page token.
///
/// Returns `Ok(None)` when no token is provided.
/// Returns `Err(InvalidArgument)` when the token cannot be decoded.
pub(crate) fn decode_page_token<T: serde::de::DeserializeOwned>(
    token: &Option<prost::bytes::Bytes>,
) -> Result<Option<T>, RpcError> {
    match token {
        None => Ok(None),
        Some(bytes) => bcs::from_bytes(bytes).map(Some).map_err(|_| {
            FieldViolation::new("page_token")
                .with_description("invalid page_token")
                .with_reason(ErrorReason::FieldInvalid)
                .into()
        }),
    }
}

/// Encode a page token as BCS bytes.
pub(crate) fn encode_page_token<T: serde::Serialize>(token: &T) -> Vec<u8> {
    bcs::to_bytes(token).expect("page token serialization cannot fail")
}

/// Validate and extract a required `Address` proto field as an internal
/// [`Address`].
pub(crate) fn require_address(
    field: &Option<GrpcAddress>,
    field_name: &str,
) -> Result<Address, RpcError> {
    field
        .as_ref()
        .ok_or_else(|| {
            FieldViolation::new(field_name)
                .with_description(format!("{field_name} is required"))
                .with_reason(ErrorReason::FieldMissing)
        })?
        .address()
        .map_err(|e| {
            FieldViolation::new(field_name)
                .with_description(format!("invalid {field_name}: {e}"))
                .with_reason(ErrorReason::FieldInvalid)
                .into()
        })
}

/// Return an error indicating the page token does not match the current
/// request parameters (e.g. owner, parent, or package ID changed).
pub(crate) fn page_token_mismatch() -> RpcError {
    FieldViolation::new("page_token")
        .with_description("page_token does not match request parameters")
        .with_reason(ErrorReason::FieldInvalid)
        .into()
}

/// Convert an `ObjectId` to a gRPC `ObjectId` proto.
pub(crate) fn object_id_proto(id: &ObjectId) -> ProtoObjectId {
    ProtoObjectId::default().with_object_id(id.into_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `None` falls back to the default; positive sizes pass
    /// through up to `max` and are clamped above it.
    #[test]
    fn validate_page_size_defaults_and_clamps() {
        assert_eq!(validate_page_size(None, 50, 1000).unwrap(), 50);
        assert_eq!(validate_page_size(Some(7), 50, 1000).unwrap(), 7);
        assert_eq!(validate_page_size(Some(5000), 50, 1000).unwrap(), 1000);
    }

    #[test]
    fn validate_page_size_rejects_zero() {
        assert!(validate_page_size(Some(0), 50, 1000).is_err());
    }
}
