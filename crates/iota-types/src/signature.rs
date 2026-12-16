// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_protocol_config::ProtocolConfig;
use iota_sdk_crypto::{Verifier, simple::SimpleVerifier};
use iota_sdk_types::{
    Address, Secp256r1PublicKey, SigningDigest, UserSignature,
    crypto::{IntentMessage, SimpleSignature},
};
use serde::Serialize;

use crate::{
    crypto::is_secp256r1_compact_encoding,
    error::{IotaError, IotaResult},
};

#[derive(Debug, Clone)]
pub struct VerifyParams {
    pub accept_passkey_in_multisig: bool,
    pub additional_multisig_checks: bool,
    pub reject_partially_signed_mixed_ed25519_multisig: bool,
    pub secp256r1_strict_public_keys: bool,
}

impl VerifyParams {
    pub fn new(
        accept_passkey_in_multisig: bool,
        additional_multisig_checks: bool,
        reject_partially_signed_mixed_ed25519_multisig: bool,
    ) -> Self {
        Self {
            accept_passkey_in_multisig,
            additional_multisig_checks,
            reject_partially_signed_mixed_ed25519_multisig,
            secp256r1_strict_public_keys: false,
        }
    }

    /// The parameters the network applies at `config`'s protocol version.
    pub fn from_protocol_config(config: &ProtocolConfig) -> Self {
        Self::new(
            config.accept_passkey_in_multisig(),
            config.additional_multisig_checks(),
            config.reject_partially_signed_mixed_ed25519_multisig(),
        )
        .with_secp256r1_strict_public_keys(config.secp256r1_strict_public_keys())
    }

    /// Whether secp256r1 public keys in the SEC1 compact encoding are
    /// rejected. Set from the `secp256r1_strict_public_keys` protocol flag.
    pub fn with_secp256r1_strict_public_keys(mut self, strict: bool) -> Self {
        self.secp256r1_strict_public_keys = strict;
        self
    }

    /// If `secp256r1_strict_public_keys` is set, rejects `public_key` if it is
    /// in the SEC1 compact encoding.
    pub(crate) fn reject_compact_secp256r1_key(
        &self,
        public_key: &Secp256r1PublicKey,
    ) -> IotaResult {
        if self.secp256r1_strict_public_keys && is_secp256r1_compact_encoding(public_key.as_ref()) {
            return Err(IotaError::InvalidSignature {
                error: "secp256r1 public key in the SEC1 compact encoding".to_string(),
            });
        }
        Ok(())
    }

    /// If `secp256r1_strict_public_keys` is set, rejects `signature` if it is a
    /// secp256r1 signature whose public key is in the SEC1 compact encoding.
    pub(crate) fn reject_compact_signature_key(&self, signature: &SimpleSignature) -> IotaResult {
        if let SimpleSignature::Secp256r1 { public_key, .. } = signature {
            self.reject_compact_secp256r1_key(public_key)?;
        }
        Ok(())
    }
}

/// A lightweight trait that all members of [`UserSignature`] implement.
pub trait AuthenticatorTrait {
    fn verify_claims<T>(
        &self,
        value: &IntentMessage<T>,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult
    where
        T: Serialize;

    /// Like [`Self::verify_claims`], for the message whose signing digest is
    /// `digest`.
    ///
    /// An authenticator that has no signature of the digest to check returns
    /// an error.
    fn verify_signing_digest(
        &self,
        digest: &SigningDigest,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult;
}

impl AuthenticatorTrait for UserSignature {
    fn verify_claims<T>(
        &self,
        value: &IntentMessage<T>,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult
    where
        T: Serialize,
    {
        match self {
            UserSignature::Simple(s) => s.verify_claims(value, author, aux_verify_data),
            UserSignature::Multisig(s) => s.verify_claims(value, author, aux_verify_data),
            UserSignature::PasskeyAuthenticator(s) => {
                s.verify_claims(value, author, aux_verify_data)
            }
            UserSignature::MoveAuthenticator(s) => s.verify_claims(value, author, aux_verify_data),
            _ => unimplemented!("a new UserSignature variant was added and needs to be handled"),
        }
    }

    fn verify_signing_digest(
        &self,
        digest: &SigningDigest,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult {
        match self {
            UserSignature::Simple(s) => s.verify_signing_digest(digest, author, aux_verify_data),
            UserSignature::Multisig(s) => s.verify_signing_digest(digest, author, aux_verify_data),
            UserSignature::PasskeyAuthenticator(s) => {
                s.verify_signing_digest(digest, author, aux_verify_data)
            }
            UserSignature::MoveAuthenticator(s) => {
                s.verify_signing_digest(digest, author, aux_verify_data)
            }
            _ => unimplemented!("a new UserSignature variant was added and needs to be handled"),
        }
    }
}

impl AuthenticatorTrait for SimpleSignature {
    #[tracing::instrument(level = "trace", skip_all)]
    fn verify_claims<T>(
        &self,
        value: &IntentMessage<T>,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult
    where
        T: Serialize,
    {
        self.verify_signing_digest(&value.signing_digest(), author, aux_verify_data)
    }

    fn verify_signing_digest(
        &self,
        digest: &SigningDigest,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult {
        // `SimpleVerifier` only checks the signature against its embedded public
        // key, so the signer/author binding is enforced here.
        let address: Address = self.to_public_key().into();
        if author != address {
            return Err(IotaError::IncorrectSigner {
                error: format!("Incorrect signer, expected {author}, got {address}"),
            });
        }
        // TODO(https://github.com/iotaledger/iota-rust-sdk/issues/1880): remove
        // once the SDK verifiers take the strict secp256r1 option.
        aux_verify_data.reject_compact_signature_key(self)?;

        SimpleVerifier
            .verify(digest, self)
            .map_err(|e| IotaError::InvalidSignature {
                error: format!("Fail to verify user sig {e}"),
            })
    }
}
