// Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_grpc_types::{google::rpc::bad_request::FieldViolation, v1::error_reason::ErrorReason};

use crate::error::RpcError;

/// Name of the response header carrying
/// [`IOTA_SDK_GRPC_CLIENT_VERSION_MIN`].
pub const X_IOTA_SDK_GRPC_CLIENT_VERSION_MIN: &str = "x-iota-sdk-grpc-client-version-min";

/// Lowest `iota-sdk-grpc-client` version able to decode this node's gRPC
/// responses, sent in the [`X_IOTA_SDK_GRPC_CLIENT_VERSION_MIN`] header of
/// every response.
///
/// Raise it to the SDK release that ships a wire-visible change (a new enum
/// variant, a new `oneof` case, ...) once that release is out, so clients on
/// an older SDK fail their calls instead of choking on values they cannot
/// decode. `scripts/check_min_iota_sdk_client_version.py` fails in CI when a
/// change to the BCS schema of `iota-sdk-types` requires raising it. A change
/// to the proto definitions is not checked and has to be raised by hand.
pub const IOTA_SDK_GRPC_CLIENT_VERSION_MIN: &str = "1.0.0";

/// The most index rows one page of `ListOwnedObjects` or `ListDynamicFields`
/// reads, counting the rows it skips because their object is gone. A page
/// that reaches it ends early with a token to continue from.
pub const MAX_ROWS_READ_PER_PAGE: usize = 10_000;

/// Maximum number of nested `All`, `Any` and `Not` filters in a transaction or
/// event filter. The event filter of a transaction filter adds one level.
pub const MAX_FILTER_DEPTH: usize = 10;

/// Maximum number of filters in a transaction or event filter, counting `All`,
/// `Any` and `Not` themselves, every filter inside them, and every transaction
/// kind of a `TransactionKind` filter.
pub const MAX_FILTER_NODES: usize = 256;

/// Adds `added` filters at nesting level `depth` to `nodes`, the number of
/// filters converted so far. Fails if `depth` is over [`MAX_FILTER_DEPTH`] or
/// `nodes` goes over [`MAX_FILTER_NODES`].
pub(crate) fn count_filters(depth: usize, nodes: &mut usize, added: usize) -> Result<(), String> {
    if depth > MAX_FILTER_DEPTH {
        return Err(format!(
            "filter nesting exceeds the limit of {MAX_FILTER_DEPTH} levels"
        ));
    }
    *nodes += added;
    if *nodes > MAX_FILTER_NODES {
        return Err(format!(
            "filter exceeds the limit of {MAX_FILTER_NODES} nodes"
        ));
    }
    Ok(())
}

/// Default maximum message size for chunked responses (4MB)
pub const DEFAULT_MAX_MESSAGE_SIZE_BYTES: usize = 4 * 1024 * 1024;

/// Minimum allowed message size (1MB)
pub const MIN_MESSAGE_SIZE_BYTES: usize = 1024 * 1024;

/// Returns the message size to use for a response: the client-requested
/// `client_max_message_size_bytes`, or [`DEFAULT_MAX_MESSAGE_SIZE_BYTES`] when
/// the client sets none, at most the operator-configured ceiling
/// (`GrpcApiConfig::max_message_size_bytes`).
///
/// Accepts `Option<u32>` (the proto field type) and converts internally.
/// Rejects a client value below [`MIN_MESSAGE_SIZE_BYTES`]; a value above the
/// operator ceiling is clamped down rather than rejected, so a client asking
/// for more than the operator allows still gets a response instead of an
/// error.
pub fn effective_max_message_size(
    client_max_message_size_bytes: Option<u32>,
    operator_max_message_size_bytes: u32,
) -> Result<usize, RpcError> {
    match client_max_message_size_bytes {
        Some(size) => {
            let size = size as usize;

            if size < MIN_MESSAGE_SIZE_BYTES {
                return Err(FieldViolation::new("max_message_size_bytes")
                    .with_description(format!("must be at least {MIN_MESSAGE_SIZE_BYTES} bytes"))
                    .with_reason(ErrorReason::FieldInvalid)
                    .into());
            }

            Ok(size.min(operator_max_message_size_bytes as usize))
        }
        None => Ok(DEFAULT_MAX_MESSAGE_SIZE_BYTES.min(operator_max_message_size_bytes as usize)),
    }
}

#[cfg(test)]
mod tests {
    use semver::Version;

    use super::*;

    #[test]
    fn iota_sdk_grpc_client_version_min_is_valid_semver() {
        Version::parse(IOTA_SDK_GRPC_CLIENT_VERSION_MIN).unwrap();
    }

    #[test]
    fn effective_max_message_size_clamps_the_client_value_to_the_operator_value() {
        const OPERATOR: u32 = 8 * 1024 * 1024;
        let operator = usize::try_from(OPERATOR).unwrap();
        let min = u32::try_from(MIN_MESSAGE_SIZE_BYTES).unwrap();
        for (client, expected) in [
            (None, DEFAULT_MAX_MESSAGE_SIZE_BYTES),
            (Some(min), MIN_MESSAGE_SIZE_BYTES),
            (Some(min + 1), MIN_MESSAGE_SIZE_BYTES + 1),
            (Some(OPERATOR - 1), operator - 1),
            (Some(OPERATOR), operator),
            (Some(OPERATOR + 1), operator),
            (Some(128 * 1024 * 1024 + 1), operator),
            (Some(u32::MAX), operator),
        ] {
            assert_eq!(
                effective_max_message_size(client, OPERATOR).unwrap(),
                expected,
                "client value {client:?}"
            );
        }
    }

    #[test]
    fn effective_max_message_size_gives_a_client_without_a_value_at_most_the_operator_value() {
        assert_eq!(
            effective_max_message_size(None, u32::try_from(MIN_MESSAGE_SIZE_BYTES).unwrap())
                .unwrap(),
            MIN_MESSAGE_SIZE_BYTES
        );
    }

    #[test]
    fn effective_max_message_size_rejects_a_client_value_below_the_minimum() {
        let min = u32::try_from(MIN_MESSAGE_SIZE_BYTES).unwrap();
        for client in [0, min - 1] {
            let status = tonic::Status::from(
                effective_max_message_size(Some(client), 8 * 1024 * 1024).unwrap_err(),
            );
            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
            assert!(status.message().contains(&min.to_string()), "{status:?}");
        }
    }
}
