// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::hash::HashFunction;
use iota_sdk_move_types::iota_framework::public_key::PublicKey;
use iota_sdk_types::Identifier;

use crate::{
    IOTA_FRAMEWORK_PACKAGE_ID,
    account_abstraction::authenticator_function::AuthenticatorFunctionRefV1, crypto::DefaultHash,
};

pub const BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME: Identifier =
    Identifier::from_static("builtin_authenticator_functions");

pub const BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME: &str = "builtin_authenticator_v1";

/// The `#[error]` code of `builtin_authenticator_functions::EInvalidSignature`,
/// the abort raised when the built-in authenticator rejects a signature.
pub const INVALID_SIGNATURE_ERROR_CODE: u64 = 20;

/// Returns an authentication function that references the built-in
/// authenticator.
pub fn builtin_authenticator_function_ref_v1() -> AuthenticatorFunctionRefV1 {
    AuthenticatorFunctionRefV1 {
        package: IOTA_FRAMEWORK_PACKAGE_ID,
        module: BUILTIN_AUTHENTICATOR_FUNCTIONS_MODULE_NAME.to_string(),
        function: BUILTIN_AUTHENTICATOR_FUNCTION_V1_NAME.to_string(),
    }
}

/// Returns true if `authenticator_function_ref` references the built-in
/// authenticator.
pub fn is_builtin_authenticator_function_ref(
    authenticator_function_ref: &AuthenticatorFunctionRefV1,
) -> bool {
    *authenticator_function_ref == builtin_authenticator_function_ref_v1()
}

/// The id a public key is keyed on in the RPC `account_key` index: the
/// Blake2b-256 hash of the scheme flag followed by the raw key bytes. For
/// MultiSig the raw bytes are the BCS-encoded committee.
///
/// For a Secp256k1, Secp256r1 or Passkey key it equals the key's address. It
/// differs for an Ed25519 key, whose address hashes the key without the flag,
/// and for a MultiSig key, whose address hashes another encoding of the
/// committee.
pub fn account_key_id(key: &PublicKey) -> [u8; 32] {
    let mut hasher = DefaultHash::default();
    hasher.update([key.scheme.flag]);
    hasher.update(&key.raw_bytes);
    hasher.finalize().digest
}

#[cfg(test)]
#[path = "../unit_tests/account_abstraction/builtin_authenticator_functions_tests.rs"]
mod builtin_authenticator_functions_tests;
