// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::collections::VecDeque;

use iota_protocol_config::ProtocolConfig;
use iota_sdk_move_types::iota_framework::public_key::PublicKey as MovePublicKey;
use iota_sdk_types::{
    Address as IotaAddress, SignatureScheme, SigningDigest, UserSignature,
    crypto::{Intent, IntentMessage, MultisigCommittee, PersonalMessage},
};
use iota_types::{
    crypto::PublicKey,
    error::{IotaError, IotaResult},
    signature::{AuthenticatorTrait, VerifyParams},
};
use move_binary_format::errors::{PartialVMError, PartialVMResult};
use move_core_types::{
    account_address::AccountAddress,
    gas_algebra::InternalGas,
    runtime_value::{MoveStructLayout, MoveTypeLayout},
    vm_status::StatusCode,
};
use move_vm_runtime::{native_charge_gas_early_exit, native_functions::NativeContext};
use move_vm_types::{
    loaded_data::runtime_types::Type,
    natives::function::NativeResult,
    pop_arg,
    values::{StructRef, Value, VectorRef},
};
use smallvec::smallvec;

use crate::{
    NativesCostTable, authentication_context::AuthenticationContext, get_extension,
    object_runtime::ObjectRuntime, utils,
};

/// Raised when the `(flag, raw_bytes)` pair does not form a public key whose
/// address can be derived. `public_key::create` validates keys before calling
/// this native, so this abort is not expected to be reachable for
/// `public_key::PublicKey`-derived calls. Matches `EAddressDerivationFailed` in
/// the Move module.
const E_ADDRESS_DERIVATION_FAILED: u64 = 3;

#[derive(Clone)]
pub struct PublicKeyToIotaAddressImplCostParams {
    pub public_key_to_iota_address_impl_cost_base: Option<InternalGas>,
}
/// Implementation of the Move native function
/// `public_key::to_iota_address_impl(flag: u8, raw_bytes: &vector<u8>):
/// address`
///
/// Derives the IOTA address for the `flag`-typed public key with raw key
/// material `raw_bytes` (no scheme flag prefix), delegating to the node's
/// canonical address derivation so Move and Rust cannot diverge.
///
/// Aborts with `E_ADDRESS_DERIVATION_FAILED` if `flag` is unrecognized or `raw_bytes`
/// is not a valid public key for it.
///
/// gas cost: public_key_to_iota_address_impl_cost_base
pub fn to_iota_address_impl(
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut args: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    debug_assert!(ty_args.is_empty());
    debug_assert!(args.len() == 2);

    let cost_base = context
        .extensions()
        .get::<NativesCostTable>()?
        .public_key_to_iota_address_impl_cost_params
        .public_key_to_iota_address_impl_cost_base
        .ok_or_else(|| {
            PartialVMError::new(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR)
                .with_message("Gas cost for to_iota_address_impl not available".to_string())
        })?;
    native_charge_gas_early_exit!(context, cost_base);

    let raw_bytes = pop_arg!(args, VectorRef);
    let raw_bytes_ref = raw_bytes.as_bytes_ref();
    let flag = pop_arg!(args, u8);
    let cost = context.gas_used();

    let address = match SignatureScheme::from_byte(flag) {
        // MultiSig is not part of the `PublicKey` enum; derive from its committee bytes.
        Ok(SignatureScheme::Multisig) => bcs::from_bytes::<MultisigCommittee>(&raw_bytes_ref)
            .ok()
            .map(|committee| committee.derive_address()),
        Ok(scheme) => PublicKey::try_from_bytes(scheme, &raw_bytes_ref)
            .ok()
            .map(|public_key| IotaAddress::from(&public_key)),
        Err(_) => None,
    };

    Ok(match address {
        Some(address) => NativeResult::ok(
            cost,
            smallvec![Value::address(AccountAddress::new(address.into_bytes()))],
        ),
        None => NativeResult::err(cost, E_ADDRESS_DERIVATION_FAILED),
    })
}

#[derive(Clone)]
pub struct PublicKeyVerifyPersonalMessageSignatureImplCostParams {
    /// Base cost for invoking the `verify_personal_message_signature_impl` function
    pub public_key_verify_personal_message_signature_impl_cost_base: Option<InternalGas>,
    /// Cost per byte of `message`
    pub public_key_verify_personal_message_signature_impl_msg_cost_per_byte: Option<InternalGas>,
    /// Cost per byte of `signature`
    pub public_key_verify_personal_message_signature_impl_sig_cost_per_byte: Option<InternalGas>,
}
/// Implementation of the Move native function
/// `public_key::verify_personal_message_signature_impl(public_key: &PublicKey,
/// signature: &vector<u8>, message: &vector<u8>): bool`
///
/// Returns `true` if `signature` is a valid signature, by the public key, of
/// `message` signed as an IOTA personal message, using the signature scheme of
/// the public key. Returns `false` for a MultiSig public key.
///
/// gas cost: public_key_verify_personal_message_signature_impl_cost_base
///     + public_key_verify_personal_message_signature_impl_msg_cost_per_byte * message.len()
///     + public_key_verify_personal_message_signature_impl_sig_cost_per_byte * signature.len()
pub fn verify_personal_message_signature_impl(
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut args: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    debug_assert!(ty_args.is_empty());
    debug_assert!(args.len() == 3);

    let cost_params = get_extension!(context, NativesCostTable)?
        .public_key_verify_personal_message_signature_impl_cost_params
        .clone();
    let (Some(cost_base), Some(msg_cost_per_byte), Some(sig_cost_per_byte)) = (
        cost_params.public_key_verify_personal_message_signature_impl_cost_base,
        cost_params.public_key_verify_personal_message_signature_impl_msg_cost_per_byte,
        cost_params.public_key_verify_personal_message_signature_impl_sig_cost_per_byte,
    ) else {
        return Err(
            PartialVMError::new(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR).with_message(
                "Gas cost for verify_personal_message_signature_impl not available".to_string(),
            ),
        );
    };
    native_charge_gas_early_exit!(context, cost_base);

    let message = pop_arg!(args, VectorRef);
    let message_ref = message.as_bytes_ref();
    let signature = pop_arg!(args, VectorRef);
    let signature_ref = signature.as_bytes_ref();
    let public_key: MovePublicKey = utils::from_value(
        pop_arg!(args, StructRef).read_ref()?,
        &move_public_key_layout(),
    )?;

    native_charge_gas_early_exit!(
        context,
        msg_cost_per_byte * (message_ref.len() as u64).into()
    );
    // Charged before the check decodes the signature, whose length the caller
    // chooses.
    native_charge_gas_early_exit!(
        context,
        sig_cost_per_byte * (signature_ref.len() as u64).into()
    );

    let protocol_config = get_extension!(context, ObjectRuntime)?.protocol_config;

    let is_valid = verify_personal_message_signature(
        protocol_config,
        &public_key,
        &signature_ref,
        &message_ref,
    )
    .is_ok();

    Ok(NativeResult::ok(
        context.gas_used(),
        smallvec![Value::bool(is_valid)],
    ))
}

#[derive(Clone)]
pub struct PublicKeyVerifyBuiltinAuthenticatorSignatureImplCostParams {
    pub public_key_verify_builtin_authenticator_signature_impl_cost_base: Option<InternalGas>,
    pub public_key_verify_builtin_authenticator_signature_impl_cost_per_byte: Option<InternalGas>,
    pub public_key_verify_builtin_authenticator_signature_impl_ed25519_cost: Option<InternalGas>,
    pub public_key_verify_builtin_authenticator_signature_impl_secp256k1_cost: Option<InternalGas>,
    pub public_key_verify_builtin_authenticator_signature_impl_secp256r1_cost: Option<InternalGas>,
    pub public_key_verify_builtin_authenticator_signature_impl_passkey_cost: Option<InternalGas>,
}

impl PublicKeyVerifyBuiltinAuthenticatorSignatureImplCostParams {
    /// The cost charged before the signature is decoded: the base, and a cost
    /// per byte of a signature of `signature_len` bytes.
    fn decoding_cost(&self, signature_len: usize) -> PartialVMResult<InternalGas> {
        let cost_base = self
            .public_key_verify_builtin_authenticator_signature_impl_cost_base
            .ok_or_else(|| missing_builtin_authenticator_cost("base"))?;
        let cost_per_byte = self
            .public_key_verify_builtin_authenticator_signature_impl_cost_per_byte
            .ok_or_else(|| missing_builtin_authenticator_cost("per byte"))?;
        Ok(cost_base + cost_per_byte * u64::try_from(signature_len).unwrap_or(u64::MAX).into())
    }

    /// The cost of checking signatures of `schemes`, one cost per signature by
    /// its scheme.
    fn signatures_cost(&self, schemes: &[SignatureScheme]) -> PartialVMResult<InternalGas> {
        schemes
            .iter()
            .try_fold(InternalGas::zero(), |total, scheme| {
                let cost =
                    match scheme {
                        SignatureScheme::Ed25519 => {
                            self.public_key_verify_builtin_authenticator_signature_impl_ed25519_cost
                        }
                        SignatureScheme::Secp256k1 => self
                            .public_key_verify_builtin_authenticator_signature_impl_secp256k1_cost,
                        SignatureScheme::Secp256r1 => self
                            .public_key_verify_builtin_authenticator_signature_impl_secp256r1_cost,
                        SignatureScheme::PasskeyAuthenticator => {
                            self.public_key_verify_builtin_authenticator_signature_impl_passkey_cost
                        }
                        _ => None,
                    };
                cost.map(|cost| total + cost)
                    .ok_or_else(|| missing_builtin_authenticator_cost(&format!("{scheme:?}")))
            })
    }
}

fn missing_builtin_authenticator_cost(cost: &str) -> PartialVMError {
    PartialVMError::new(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR).with_message(format!(
        "Gas cost {cost} for built-in authenticators not available"
    ))
}

/// Implementation of the Move native function
/// `public_key::verify_builtin_authenticator_signature_impl(public_key: &PublicKey,
/// signature: &vector<u8>): bool`
///
/// Returns `true` if `signature` is a valid signature, by the public key, of
/// the transaction being authenticated, using the signature scheme of the
/// public key. Only the built-in authenticator calls it, while it
/// authenticates a transaction: the transaction comes from the
/// `AuthenticationContext`.
///
/// gas cost: public_key_verify_builtin_authenticator_signature_impl_cost_base
///  + public_key_verify_builtin_authenticator_signature_impl_cost_per_byte * signature length
///  + for each signature the decoded signature carries, the cost of its scheme:
///    public_key_verify_builtin_authenticator_signature_impl_{ed25519, secp256k1, secp256r1,
///    passkey}_cost
///
/// The first two are charged before the signature is decoded, and the rest
/// before it is verified, so a signature that decodes but fails verification
/// costs what a valid one does.
pub fn verify_builtin_authenticator_signature_impl(
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut args: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    debug_assert!(ty_args.is_empty());
    debug_assert!(args.len() == 2);

    let cost_params = get_extension!(context, NativesCostTable)?
        .public_key_verify_builtin_authenticator_signature_impl_cost_params
        .clone();

    let signature = pop_arg!(args, VectorRef);
    let signature_bytes = signature.as_bytes_ref();

    native_charge_gas_early_exit!(context, cost_params.decoding_cost(signature_bytes.len())?);

    let public_key: MovePublicKey = utils::from_value(
        pop_arg!(args, StructRef).read_ref()?,
        &move_public_key_layout(),
    )?;

    let Ok(builtin_signature) =
        BuiltinAuthenticatorSignature::decode(&public_key, &signature_bytes)
    else {
        return Ok(NativeResult::ok(
            context.gas_used(),
            smallvec![Value::bool(false)],
        ));
    };

    native_charge_gas_early_exit!(
        context,
        cost_params.signatures_cost(&builtin_signature.signature_schemes())?
    );

    let protocol_config = get_extension!(context, ObjectRuntime)?.protocol_config;

    let tx_signing_digest = get_extension!(context, AuthenticationContext)?
        .auth_context
        .borrow_mut()
        .tx_signing_digest();

    let is_valid = builtin_signature
        .verify(protocol_config, &tx_signing_digest)
        .is_ok();

    Ok(NativeResult::ok(
        context.gas_used(),
        smallvec![Value::bool(is_valid)],
    ))
}

/// Returns the runtime layout of the Move `public_key::PublicKey` struct.
fn move_public_key_layout() -> MoveTypeLayout {
    let scheme = MoveTypeLayout::Struct(Box::new(MoveStructLayout(Box::new(vec![
        MoveTypeLayout::U8,
    ]))));
    let raw_bytes = MoveTypeLayout::Vector(Box::new(MoveTypeLayout::U8));
    MoveTypeLayout::Struct(Box::new(MoveStructLayout(Box::new(vec![
        scheme, raw_bytes,
    ]))))
}

/// A built-in authenticator signature, decoded for the public key it is
/// checked against.
///
/// It is decoded and verified in two steps, so that a caller can act between
/// them, for example to charge for each signature it carries before verifying
/// them.
struct BuiltinAuthenticatorSignature {
    signature: UserSignature,
    address: IotaAddress,
}

impl BuiltinAuthenticatorSignature {
    /// Decodes `signature_bytes`, a `UserSignature` in wire format
    /// (`flag || payload`) whose scheme must be the scheme of `public_key`.
    /// This format is consistent for all schemes: Ed25519, Secp256k1,
    /// Secp256r1, MultiSig, and Passkey.
    ///
    /// A signature of another scheme is refused before it is decoded.
    fn decode(public_key: &MovePublicKey, signature_bytes: &[u8]) -> IotaResult<Self> {
        let (signature, address) = parse_signature_of_public_key(public_key, signature_bytes)?;
        Ok(Self { signature, address })
    }

    /// The scheme of each signature it carries: its own for an Ed25519,
    /// Secp256k1, Secp256r1 or Passkey signature, and that of each member
    /// signature for a MultiSig signature. Committee members that did not
    /// sign are not included.
    ///
    /// # Panics
    ///
    /// Never in practice: [`Self::decode`], the only way to build it, refuses
    /// a signature of any other scheme by its flag byte before decoding it.
    fn signature_schemes(&self) -> Vec<SignatureScheme> {
        match &self.signature {
            UserSignature::Simple(signature) => vec![signature.scheme()],
            UserSignature::PasskeyAuthenticator(_) => vec![SignatureScheme::PasskeyAuthenticator],
            UserSignature::Multisig(multisig) => multisig
                .signatures()
                .iter()
                .map(|signature| signature.scheme())
                .collect(),
            _ => unreachable!("decode refuses every other scheme by its flag byte"),
        }
    }

    /// Verifies that the signature signs `tx_signing_digest`, the signing
    /// digest of the transaction: the digest of
    /// `IntentMessage(Intent::iota_transaction(), tx_data)`.
    ///
    /// The multisig and passkey verification rules are taken from
    /// `protocol_config`.
    fn verify(
        &self,
        protocol_config: &ProtocolConfig,
        tx_signing_digest: &SigningDigest,
    ) -> IotaResult<()> {
        let verify_params = VerifyParams::from_protocol_config(protocol_config);
        self.signature
            .verify_signing_digest(tx_signing_digest, self.address, &verify_params)
    }
}

/// Verifies a signature, by `public_key`, of a personal message.
///
/// `signature_bytes` is a `UserSignature` in wire format (`flag || payload`)
/// whose scheme must be the scheme of `public_key`: Ed25519, Secp256k1,
/// Secp256r1 or Passkey. A MultiSig `public_key` is refused.
///
/// `message` is the content of the personal message. The signing message is
/// `IntentMessage(Intent::personal_message(), PersonalMessage(message))`.
///
/// The verification rules are taken from `protocol_config`. A MultiSig key is
/// refused first, so the MultiSig rules have no effect here.
fn verify_personal_message_signature(
    protocol_config: &ProtocolConfig,
    public_key: &MovePublicKey,
    signature_bytes: &[u8],
    message: &[u8],
) -> IotaResult<()> {
    if scheme_of_public_key(public_key)? == SignatureScheme::Multisig {
        return Err(IotaError::InvalidSignature {
            error: "A MultiSig public key is not accepted for a personal message".into(),
        });
    }

    let (signature, address) = parse_signature_of_public_key(public_key, signature_bytes)?;

    let intent_msg =
        IntentMessage::new(Intent::personal_message(), PersonalMessage(message.into()));

    let verify_params = VerifyParams::from_protocol_config(protocol_config);

    signature.verify_claims(&intent_msg, address, &verify_params)
}

/// Parses `signature_bytes` as a `UserSignature` whose scheme is the scheme of
/// `public_key`, and returns it with the address of `public_key`.
///
/// A signature of another scheme is refused before it is decoded.
fn parse_signature_of_public_key(
    public_key: &MovePublicKey,
    signature_bytes: &[u8],
) -> IotaResult<(UserSignature, IotaAddress)> {
    let expected_scheme = scheme_of_public_key(public_key)?;

    // The scheme is read from the flag byte, because decoding the whole
    // signature costs more: for a Passkey signature it parses
    // `clientDataJSON` as JSON.
    let flag = signature_bytes
        .first()
        .ok_or_else(|| IotaError::InvalidSignature {
            error: "Invalid signature bytes: missing signature scheme flag".into(),
        })?;
    let actual_scheme = match SignatureScheme::from_byte(*flag) {
        Ok(
            scheme @ (SignatureScheme::Ed25519
            | SignatureScheme::Secp256k1
            | SignatureScheme::Secp256r1
            | SignatureScheme::Multisig
            | SignatureScheme::PasskeyAuthenticator),
        ) => scheme,
        Ok(_) => {
            return Err(IotaError::InvalidSignature {
                error: "Unsupported signature type".into(),
            });
        }
        Err(e) => {
            return Err(IotaError::InvalidSignature {
                error: format!("Invalid signature bytes: {e}"),
            });
        }
    };
    if actual_scheme != expected_scheme {
        return Err(IotaError::InvalidSignature {
            error: format!(
                "Signature scheme mismatch: expected {expected_scheme:?}, got {actual_scheme:?}"
            ),
        });
    }

    let signature =
        UserSignature::from_bytes(signature_bytes).map_err(|e| IotaError::InvalidSignature {
            error: format!("Invalid signature bytes: {e}"),
        })?;

    let address = public_key
        .derive_address()
        .map_err(|e| IotaError::InvalidSignature {
            error: format!("Invalid public key bytes: {e}"),
        })?;

    Ok((signature, address))
}

/// Returns the signature scheme of `public_key`.
fn scheme_of_public_key(public_key: &MovePublicKey) -> IotaResult<SignatureScheme> {
    public_key
        .signature_scheme()
        .map_err(|e| IotaError::InvalidSignature {
            error: format!("Invalid public key scheme: {e}"),
        })
}

#[cfg(test)]
#[path = "unit_tests/public_key_tests.rs"]
mod public_key_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn cost_params() -> PublicKeyVerifyBuiltinAuthenticatorSignatureImplCostParams {
        PublicKeyVerifyBuiltinAuthenticatorSignatureImplCostParams {
            public_key_verify_builtin_authenticator_signature_impl_cost_base: Some(500.into()),
            public_key_verify_builtin_authenticator_signature_impl_cost_per_byte: Some(1.into()),
            public_key_verify_builtin_authenticator_signature_impl_ed25519_cost: Some(2_600.into()),
            public_key_verify_builtin_authenticator_signature_impl_secp256k1_cost: Some(
                2_100.into(),
            ),
            public_key_verify_builtin_authenticator_signature_impl_secp256r1_cost: Some(
                4_900.into(),
            ),
            public_key_verify_builtin_authenticator_signature_impl_passkey_cost: Some(5_000.into()),
        }
    }

    #[test]
    fn decoding_cost_is_the_base_plus_the_cost_per_byte() {
        assert_eq!(
            cost_params().decoding_cost(0).unwrap(),
            InternalGas::new(500)
        );
        assert_eq!(
            cost_params().decoding_cost(97).unwrap(),
            InternalGas::new(500 + 97)
        );
    }

    #[test]
    fn signatures_cost_is_the_sum_of_the_cost_of_each_scheme() {
        let params = cost_params();
        assert_eq!(
            params.signatures_cost(&[SignatureScheme::Ed25519]).unwrap(),
            InternalGas::new(2_600)
        );
        assert_eq!(
            params
                .signatures_cost(&[
                    SignatureScheme::Ed25519,
                    SignatureScheme::Secp256k1,
                    SignatureScheme::Secp256r1,
                    SignatureScheme::PasskeyAuthenticator,
                ])
                .unwrap(),
            InternalGas::new(2_600 + 2_100 + 4_900 + 5_000)
        );
        assert_eq!(
            params
                .signatures_cost(&[SignatureScheme::Secp256r1; 10])
                .unwrap(),
            InternalGas::new(10 * 4_900)
        );
    }

    #[test]
    fn signatures_cost_of_no_signature_is_zero() {
        assert_eq!(
            cost_params().signatures_cost(&[]).unwrap(),
            InternalGas::zero()
        );
    }

    #[test]
    fn signatures_cost_without_the_cost_of_a_scheme_is_an_invariant_violation() {
        let mut params = cost_params();
        params.public_key_verify_builtin_authenticator_signature_impl_passkey_cost = None;
        let error = params
            .signatures_cost(&[SignatureScheme::PasskeyAuthenticator])
            .unwrap_err();
        assert_eq!(
            error.major_status(),
            StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR
        );

        let error = cost_params()
            .signatures_cost(&[SignatureScheme::Multisig])
            .unwrap_err();
        assert_eq!(
            error.major_status(),
            StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR
        );
    }

    #[test]
    fn decoding_cost_without_the_cost_per_byte_is_an_invariant_violation() {
        let mut params = cost_params();
        params.public_key_verify_builtin_authenticator_signature_impl_cost_per_byte = None;
        assert_eq!(
            params.decoding_cost(1).unwrap_err().major_status(),
            StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR
        );
    }
}
