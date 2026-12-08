// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Renders a Move abort from an executed transaction into a human-readable
//! Clever Error message.
//!
//! When a Move abort code encodes a Clever Error (a line number plus an error
//! constant), the aborting package's bytecode is fetched over gRPC and the
//! constant is decoded into a readable message. The gRPC execution result
//! carries the abort structurally (package / module / function / code), so no
//! string parsing is needed.

use fastcrypto::encoding::{Base64, Encoding};
use iota_grpc_client::{GrpcClient, read_mask_fields::ObjectField};
use iota_sdk_types::{ExecutionError, ExecutionStatus, ObjectData};
use move_binary_format::{
    CompiledModule, binary_config::BinaryConfig, file_format::SignatureToken,
};
use move_command_line_common::{
    display::{RenderResult, try_render_constant},
    error_bitset::ErrorBitset,
};

/// If `status` is a Move abort whose code encodes a Clever Error, fetch the
/// aborting package over gRPC and render the error constant into a readable
/// message. Returns `None` for non-abort failures, or when the package or
/// constant cannot be resolved, so callers fall back to the raw status.
pub(crate) async fn render_clever_error_opt(
    status: &ExecutionStatus,
    grpc_client: &GrpcClient,
) -> Option<String> {
    let ExecutionStatus::Failure {
        error: ExecutionError::MoveAbort { location, code },
        command,
    } = status
    else {
        return None;
    };
    let function = location
        .function_name
        .as_ref()
        .map(|name| name.to_string())
        .unwrap_or_else(|| location.function.to_string());
    let abort_code = *code;

    let error = 'error: {
        let Some(error_bitset) = ErrorBitset::from_u64(abort_code) else {
            break 'error format!(
                "function '{}::{}::{}' at instruction {} with code {}",
                location.package, location.module, function, location.instruction, abort_code
            );
        };

        let line_number = error_bitset.line_number()?;

        if error_bitset.constant_index().is_none() && error_bitset.identifier_index().is_none() {
            break 'error format!(
                "function '{}::{}::{}' at line {}",
                location.package, location.module, function, line_number
            );
        }

        // Fetch the aborting package over gRPC and pull the module's bytecode.
        let object = grpc_client
            .objects([location.package])
            .read_mask(ObjectField::BCS)
            .await
            .ok()?
            .into_inner()
            .into_iter()
            .next()?
            .ok()?
            .object()
            .ok()?;
        let ObjectData::Package(package) = object.data() else {
            return None;
        };
        let module_bytes = package.modules.get(&location.module)?;
        let module =
            CompiledModule::deserialize_with_config(module_bytes, &BinaryConfig::standard())
                .ok()?;

        let error_identifier_constant = module
            .constant_pool()
            .get(error_bitset.identifier_index()? as usize)?;
        let error_value_constant = module
            .constant_pool()
            .get(error_bitset.constant_index()? as usize)?;

        if !matches!(&error_identifier_constant.type_, SignatureToken::Vector(x) if x.as_ref() == &SignatureToken::U8)
        {
            return None;
        };

        let error_identifier = bcs::from_bytes::<Vec<u8>>(&error_identifier_constant.data)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())?;

        let const_str = match try_render_constant(error_value_constant) {
            RenderResult::NotRendered => {
                format!("'{}'", Base64::encode(&error_value_constant.data))
            }
            RenderResult::AsString(s) => format!("'{s}'"),
            RenderResult::AsValue(v_str) => v_str,
        };

        let code_str = match error_bitset.error_code() {
            Some(code) => format!("error code {code} --"),
            None => "".to_string(),
        };

        format!(
            "function '{}::{}::{}' at line {}. Aborted with {}'{}' -- {}",
            location.package,
            location.module,
            function,
            line_number,
            code_str,
            error_identifier,
            const_str
        )
    };

    // Convert the command index into an ordinal. 11/12/13 take "th" despite
    // ending in 1/2/3.
    let command = command.unwrap_or(0) + 1;
    let suffix = match (command % 10, command % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };

    Some(format!("{command}{suffix} command aborted within {error}"))
}
