// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

pub use enum_dispatch::enum_dispatch;
use iota_sdk_crypto::{Verifier, multisig::MultisigVerifier};
use iota_sdk_types::{
    Address, PublicKey, SigningDigest,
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
        // TODO(https://github.com/iotaledger/iota-rust-sdk/issues/1880): remove
        // once the SDK verifiers take the strict secp256r1 option.
        // Only the members that sign are checked. An invalid bitmap or member
        // index is left to the verifier, which rejects it.
        if let Ok(indices) = self.indices() {
            for (member_idx, _) in indices.into_iter().zip(self.signatures()) {
                match self
                    .committee()
                    .members()
                    .get(usize::from(member_idx))
                    .map(|member| member.public_key())
                {
                    Some(PublicKey::Secp256r1(public_key)) => {
                        verify_params.reject_compact_secp256r1_key(public_key)?
                    }
                    Some(PublicKey::Passkey(public_key)) => {
                        verify_params.reject_compact_secp256r1_key(public_key.inner())?
                    }
                    _ => {}
                }
            }
        }

        let verifier = MultisigVerifier::new()
            .with_address(multisig_address)
            .with_accept_passkey_in_multisig(verify_params.accept_passkey_in_multisig)
            .with_additional_multisig_checks(verify_params.additional_multisig_checks)
            .with_reject_partially_signed_mixed_ed25519(
                verify_params.reject_partially_signed_mixed_ed25519_multisig,
            );

        verifier
            .verify(digest, self)
            .map_err(|e| IotaError::InvalidSignature {
                error: format!("Invalid multisig: {e}"),
            })
    }
}
