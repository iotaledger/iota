// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

pub use enum_dispatch::enum_dispatch;
use iota_sdk_crypto::{Verifier, multisig::MultisigVerifier};
use iota_sdk_types::{
    Address, SigningDigest,
    crypto::{IntentMessage, MultisigAggregatedSignature},
};
use serde::Serialize;

use crate::{
    error::IotaError,
    signature::{AuthenticatorTrait, VerifyParams},
};

#[cfg(test)]
#[path = "unit_tests/multisig_tests.rs"]
mod multisig_tests;

impl AuthenticatorTrait for MultisigAggregatedSignature {
    fn verify_claims<T>(
        &self,
        intent_message: &IntentMessage<T>,
        multisig_address: Address,
        verify_params: &VerifyParams,
    ) -> Result<(), IotaError>
    where
        T: Serialize,
    {
        self.verify_signing_digest(
            &intent_message.signing_digest(),
            multisig_address,
            verify_params,
        )
    }

    fn verify_signing_digest(
        &self,
        digest: &SigningDigest,
        multisig_address: Address,
        verify_params: &VerifyParams,
    ) -> Result<(), IotaError> {
        let verifier = MultisigVerifier::new()
            .with_address(multisig_address)
            .with_accept_passkey_in_multisig(verify_params.accept_passkey_in_multisig)
            .with_additional_multisig_checks(verify_params.additional_multisig_checks)
            .with_reject_partially_signed_mixed_ed25519(
                verify_params.reject_partially_signed_mixed_ed25519_multisig,
            )
            .with_secp256r1_strict_public_keys(verify_params.secp256r1_strict_public_keys);

        verifier
            .verify(digest, self)
            .map_err(|e| IotaError::InvalidSignature {
                error: format!("Invalid multisig: {e}"),
            })
    }
}
