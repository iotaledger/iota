// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_crypto::{Verifier, passkey::PasskeyVerifier};
use iota_sdk_types::{
    Address, SigningDigest,
    crypto::{IntentMessage, PasskeyAuthenticator},
};
use serde::Serialize;

use crate::{
    error::{IotaError, IotaResult},
    signature::{AuthenticatorTrait, VerifyParams},
};

#[cfg(test)]
#[path = "unit_tests/passkey_authenticator_test.rs"]
mod passkey_authenticator_test;

impl AuthenticatorTrait for PasskeyAuthenticator {
    /// Verify an intent message of a transaction with an passkey authenticator.
    fn verify_claims<T>(
        &self,
        intent_msg: &IntentMessage<T>,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult
    where
        T: Serialize,
    {
        self.verify_signing_digest(&intent_msg.signing_digest(), author, aux_verify_data)
    }

    fn verify_signing_digest(
        &self,
        digest: &SigningDigest,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult {
        // TODO(https://github.com/iotaledger/iota-rust-sdk/issues/1880): remove
        // once the SDK verifiers take the strict secp256r1 option.
        aux_verify_data.reject_compact_secp256r1_key(self.public_key().inner())?;

        PasskeyVerifier::new()
            .with_address(author)
            .verify(digest, self)
            .map_err(|e| IotaError::InvalidSignature {
                error: format!("Invalid passkey authentication: {e}"),
            })
    }
}
