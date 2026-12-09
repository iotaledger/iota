// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use better_any::{Tid, TidAble};
use crypto::vdf::{self, VDFCostParams};
use iota_protocol_config::ProtocolConfig;
use iota_types::{IOTA_FRAMEWORK_ADDRESS, IOTA_SYSTEM_ADDRESS, MOVE_STDLIB_ADDRESS};
use move_binary_format::errors::{PartialVMError, PartialVMResult};
use move_core_types::{
    annotated_value as A,
    gas_algebra::InternalGas,
    identifier::Identifier,
    language_storage::{StructTag, TypeTag},
    runtime_value as R,
    vm_status::StatusCode,
};
use move_stdlib_natives::{self as MSN, GasParameters};
use move_vm_runtime::{
    native_extensions::NativeExtensionMarker,
    native_functions::{NativeContext, NativeFunction, NativeFunctionTable},
};
use move_vm_types::{
    loaded_data::runtime_types::Type,
    natives::function::NativeResult,
    values::{Struct, Value},
};
use transfer::TransferReceiveObjectInternalCostParams;

use self::{
    address::{AddressFromBytesCostParams, AddressFromU256CostParams, AddressToU256CostParams},
    config::ConfigReadSettingImplCostParams,
    crypto::{
        bls12381,
        bls12381::{Bls12381Bls12381MinPkVerifyCostParams, Bls12381Bls12381MinSigVerifyCostParams},
        ecdsa_k1,
        ecdsa_k1::{
            EcdsaK1DecompressPubkeyCostParams, EcdsaK1EcrecoverCostParams,
            EcdsaK1Secp256k1ValidatePubkeyCostParams, EcdsaK1Secp256k1VerifyCostParams,
        },
        ecdsa_r1,
        ecdsa_r1::{
            EcdsaR1EcrecoverCostParams, EcdsaR1Secp256R1VerifyCostParams,
            EcdsaR1Secp256r1ValidatePubkeyCostParams,
        },
        ecvrf,
        ecvrf::EcvrfEcvrfVerifyCostParams,
        ed25519,
        ed25519::{Ed25519ValidatePubkeyCostParams, Ed25519VerifyCostParams},
        groth16,
        groth16::{
            Groth16PrepareVerifyingKeyCostParams, Groth16VerifyGroth16ProofInternalCostParams,
        },
        hash,
        hash::{HashBlake2b256CostParams, HashKeccak256CostParams},
        hmac,
        hmac::HmacHmacSha3256CostParams,
        multisig,
        multisig::MultisigValidatePubkeyCostParams,
        poseidon,
    },
    dynamic_field::{
        DynamicFieldAddChildObjectCostParams, DynamicFieldBorrowChildObjectCostParams,
        DynamicFieldHasChildObjectCostParams, DynamicFieldHasChildObjectWithTyCostParams,
        DynamicFieldHashTypeAndKeyCostParams, DynamicFieldRemoveChildObjectCostParams,
    },
    event::EventEmitCostParams,
    object::{BorrowUidCostParams, DeleteImplCostParams, RecordNewIdCostParams},
    transfer::{
        TransferFreezeObjectCostParams, TransferInternalCostParams, TransferShareObjectCostParams,
    },
    tx_context::{
        TxContextChainIdentifierCostParams, TxContextDeriveIdCostParams, TxContextEpochCostParams,
        TxContextEpochTimestampMsCostParams, TxContextFreshIdCostParams,
        TxContextGasBudgetCostParams, TxContextGasPriceCostParams, TxContextIdsCreatedCostParams,
        TxContextRGPCostParams, TxContextReplaceCostParams, TxContextSenderCostParams,
        TxContextSponsorCostParams, TxContextTxNonceCostParams,
    },
    types::TypesIsOneTimeWitnessCostParams,
    validator::ValidatorValidateMetadataBcsCostParams,
};
use crate::{
    auth_context::{
        AuthContextAuthenticatorFunctionInfoV1CostParams, AuthContextDigestCostParams,
        AuthContextReplaceCostParams, AuthContextTxCommandsCostParams,
        AuthContextTxDataBytesCostParams, AuthContextTxInputsCostParams,
    },
    crypto::{
        group_ops::{self, GroupOpsCostParams},
        poseidon::PoseidonBN254CostParams,
        zklogin,
    },
    public_key::{
        PublicKeyToIotaAddressImplCostParams,
        PublicKeyVerifyBuiltinAuthenticatorSignatureImplCostParams,
        PublicKeyVerifyPersonalMessageSignatureImplCostParams,
    },
    smart_account_builtin_authenticator::SmartAccountBuiltinAuthenticatorKeyProofMessageCostParams,
    tx_context::TxContextDigestCostParams,
};

mod address;
mod auth_context;
pub mod authentication_context;
mod config;
mod crypto;
mod dynamic_field;
mod event;
mod object;
pub mod object_runtime;
pub mod protocol_config;
mod public_key;
mod random;
mod smart_account_builtin_authenticator;
pub mod test_scenario;
mod test_utils;
pub mod transaction_context;
mod transfer;
mod tx_context;
mod types;
mod utils;
mod validator;

impl NativeExtensionMarker<'_> for NativesCostTable {}

// TODO: remove in later PRs once we define the proper cost of native functions
const DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST: u64 = 10;

#[derive(Tid)]
pub struct NativesCostTable {
    // Address natives
    pub address_from_bytes_cost_params: AddressFromBytesCostParams,
    pub address_to_u256_cost_params: AddressToU256CostParams,
    pub address_from_u256_cost_params: AddressFromU256CostParams,

    // Config
    pub config_read_setting_impl_cost_params: ConfigReadSettingImplCostParams,

    // Dynamic field natives
    pub dynamic_field_hash_type_and_key_cost_params: DynamicFieldHashTypeAndKeyCostParams,
    pub dynamic_field_add_child_object_cost_params: DynamicFieldAddChildObjectCostParams,
    pub dynamic_field_borrow_child_object_cost_params: DynamicFieldBorrowChildObjectCostParams,
    pub dynamic_field_remove_child_object_cost_params: DynamicFieldRemoveChildObjectCostParams,
    pub dynamic_field_has_child_object_cost_params: DynamicFieldHasChildObjectCostParams,
    pub dynamic_field_has_child_object_with_ty_cost_params:
        DynamicFieldHasChildObjectWithTyCostParams,

    // Event natives
    pub event_emit_cost_params: EventEmitCostParams,

    // Object
    pub borrow_uid_cost_params: BorrowUidCostParams,
    pub delete_impl_cost_params: DeleteImplCostParams,
    pub record_new_id_cost_params: RecordNewIdCostParams,

    // Transfer
    pub transfer_transfer_internal_cost_params: TransferInternalCostParams,
    pub transfer_freeze_object_cost_params: TransferFreezeObjectCostParams,
    pub transfer_share_object_cost_params: TransferShareObjectCostParams,

    // TxContext
    pub tx_context_derive_id_cost_params: TxContextDeriveIdCostParams,
    pub tx_context_fresh_id_cost_params: TxContextFreshIdCostParams,
    pub tx_context_sender_cost_params: TxContextSenderCostParams,
    pub tx_context_digest_cost_params: TxContextDigestCostParams,
    pub tx_context_epoch_cost_params: TxContextEpochCostParams,
    pub tx_context_epoch_timestamp_ms_cost_params: TxContextEpochTimestampMsCostParams,
    pub tx_context_sponsor_cost_params: TxContextSponsorCostParams,
    pub tx_context_rgp_cost_params: TxContextRGPCostParams,
    pub tx_context_gas_price_cost_params: TxContextGasPriceCostParams,
    pub tx_context_gas_budget_cost_params: TxContextGasBudgetCostParams,
    pub tx_context_ids_created_cost_params: TxContextIdsCreatedCostParams,
    pub tx_context_replace_cost_params: TxContextReplaceCostParams,
    pub tx_context_chain_identifier_cost_params: TxContextChainIdentifierCostParams,
    pub tx_context_tx_nonce_cost_params: TxContextTxNonceCostParams,

    // AuthContext
    pub auth_context_digest_cost_params: AuthContextDigestCostParams,
    pub auth_context_tx_data_bytes_cost_params: AuthContextTxDataBytesCostParams,
    pub auth_context_tx_commands_cost_params: AuthContextTxCommandsCostParams,
    pub auth_context_tx_inputs_cost_params: AuthContextTxInputsCostParams,
    pub auth_context_replace_cost_params: AuthContextReplaceCostParams,
    pub auth_context_authenticator_function_info_v1_cost_params:
        AuthContextAuthenticatorFunctionInfoV1CostParams,

    // Type
    pub type_is_one_time_witness_cost_params: TypesIsOneTimeWitnessCostParams,

    // Validator
    pub validator_validate_metadata_bcs_cost_params: ValidatorValidateMetadataBcsCostParams,

    // Crypto natives
    pub crypto_invalid_arguments_cost: InternalGas,
    // bls12381
    pub bls12381_bls12381_min_sig_verify_cost_params: Bls12381Bls12381MinSigVerifyCostParams,
    pub bls12381_bls12381_min_pk_verify_cost_params: Bls12381Bls12381MinPkVerifyCostParams,

    // ecdsak1
    pub ecdsa_k1_ecrecover_cost_params: EcdsaK1EcrecoverCostParams,
    pub ecdsa_k1_decompress_pubkey_cost_params: EcdsaK1DecompressPubkeyCostParams,
    pub ecdsa_k1_secp256k1_validate_pubkey_cost_params: EcdsaK1Secp256k1ValidatePubkeyCostParams,
    pub ecdsa_k1_secp256k1_verify_cost_params: EcdsaK1Secp256k1VerifyCostParams,

    // ecdsar1
    pub ecdsa_r1_ecrecover_cost_params: EcdsaR1EcrecoverCostParams,
    pub ecdsa_r1_secp256r1_validate_pubkey_cost_params: EcdsaR1Secp256r1ValidatePubkeyCostParams,
    pub ecdsa_r1_secp256_r1_verify_cost_params: EcdsaR1Secp256R1VerifyCostParams,

    // ecvrf
    pub ecvrf_ecvrf_verify_cost_params: EcvrfEcvrfVerifyCostParams,

    // ed25519
    pub ed25519_verify_cost_params: Ed25519VerifyCostParams,
    pub ed25519_validate_pubkey_cost_params: Ed25519ValidatePubkeyCostParams,

    // multisig
    pub multisig_validate_pubkey_cost_params: MultisigValidatePubkeyCostParams,

    // public_key
    pub public_key_to_iota_address_impl_cost_params: PublicKeyToIotaAddressImplCostParams,
    pub public_key_verify_personal_message_signature_impl_cost_params:
        PublicKeyVerifyPersonalMessageSignatureImplCostParams,
    pub public_key_verify_builtin_authenticator_signature_impl_cost_params:
        PublicKeyVerifyBuiltinAuthenticatorSignatureImplCostParams,
    pub smart_account_builtin_authenticator_key_proof_message_cost_params:
        SmartAccountBuiltinAuthenticatorKeyProofMessageCostParams,

    // groth16
    pub groth16_prepare_verifying_key_cost_params: Groth16PrepareVerifyingKeyCostParams,
    pub groth16_verify_groth16_proof_internal_cost_params:
        Groth16VerifyGroth16ProofInternalCostParams,

    // hash
    pub hash_blake2b256_cost_params: HashBlake2b256CostParams,
    pub hash_keccak256_cost_params: HashKeccak256CostParams,

    // poseidon
    pub poseidon_bn254_cost_params: PoseidonBN254CostParams,

    // hmac
    pub hmac_hmac_sha3_256_cost_params: HmacHmacSha3256CostParams,

    // group ops
    pub group_ops_cost_params: GroupOpsCostParams,

    // vdf
    pub vdf_cost_params: VDFCostParams,

    // Receive object
    pub transfer_receive_object_internal_cost_params: TransferReceiveObjectInternalCostParams,
}

impl NativesCostTable {
    pub fn from_protocol_config(protocol_config: &ProtocolConfig) -> NativesCostTable {
        Self {
            // address
            address_from_bytes_cost_params: AddressFromBytesCostParams {
                address_from_bytes_cost_base: protocol_config.address_from_bytes_cost_base().into(),
            },
            address_to_u256_cost_params: AddressToU256CostParams {
                address_to_u256_cost_base: protocol_config.address_to_u256_cost_base().into(),
            },
            address_from_u256_cost_params: AddressFromU256CostParams {
                address_from_u256_cost_base: protocol_config.address_from_u256_cost_base().into(),
            },

            config_read_setting_impl_cost_params: ConfigReadSettingImplCostParams {
                config_read_setting_impl_cost_base: protocol_config
                    .config_read_setting_impl_cost_base_as_option()
                    .map(Into::into),
                config_read_setting_impl_cost_per_byte: protocol_config
                    .config_read_setting_impl_cost_per_byte_as_option()
                    .map(Into::into),
            },

            dynamic_field_hash_type_and_key_cost_params: DynamicFieldHashTypeAndKeyCostParams {
                dynamic_field_hash_type_and_key_cost_base: protocol_config
                    .dynamic_field_hash_type_and_key_cost_base()
                    .into(),
                dynamic_field_hash_type_and_key_type_cost_per_byte: protocol_config
                    .dynamic_field_hash_type_and_key_type_cost_per_byte()
                    .into(),
                dynamic_field_hash_type_and_key_value_cost_per_byte: protocol_config
                    .dynamic_field_hash_type_and_key_value_cost_per_byte()
                    .into(),
                dynamic_field_hash_type_and_key_type_tag_cost_per_byte: protocol_config
                    .dynamic_field_hash_type_and_key_type_tag_cost_per_byte()
                    .into(),
            },
            dynamic_field_add_child_object_cost_params: DynamicFieldAddChildObjectCostParams {
                dynamic_field_add_child_object_cost_base: protocol_config
                    .dynamic_field_add_child_object_cost_base()
                    .into(),
                dynamic_field_add_child_object_type_cost_per_byte: protocol_config
                    .dynamic_field_add_child_object_type_cost_per_byte()
                    .into(),
                dynamic_field_add_child_object_value_cost_per_byte: protocol_config
                    .dynamic_field_add_child_object_value_cost_per_byte()
                    .into(),
                dynamic_field_add_child_object_struct_tag_cost_per_byte: protocol_config
                    .dynamic_field_add_child_object_struct_tag_cost_per_byte()
                    .into(),
            },
            dynamic_field_borrow_child_object_cost_params:
                DynamicFieldBorrowChildObjectCostParams {
                    dynamic_field_borrow_child_object_cost_base: protocol_config
                        .dynamic_field_borrow_child_object_cost_base()
                        .into(),
                    dynamic_field_borrow_child_object_child_ref_cost_per_byte: protocol_config
                        .dynamic_field_borrow_child_object_child_ref_cost_per_byte()
                        .into(),
                    dynamic_field_borrow_child_object_type_cost_per_byte: protocol_config
                        .dynamic_field_borrow_child_object_type_cost_per_byte()
                        .into(),
                },
            dynamic_field_remove_child_object_cost_params:
                DynamicFieldRemoveChildObjectCostParams {
                    dynamic_field_remove_child_object_cost_base: protocol_config
                        .dynamic_field_remove_child_object_cost_base()
                        .into(),
                    dynamic_field_remove_child_object_child_cost_per_byte: protocol_config
                        .dynamic_field_remove_child_object_child_cost_per_byte()
                        .into(),
                    dynamic_field_remove_child_object_type_cost_per_byte: protocol_config
                        .dynamic_field_remove_child_object_type_cost_per_byte()
                        .into(),
                },
            dynamic_field_has_child_object_cost_params: DynamicFieldHasChildObjectCostParams {
                dynamic_field_has_child_object_cost_base: protocol_config
                    .dynamic_field_has_child_object_cost_base()
                    .into(),
            },
            dynamic_field_has_child_object_with_ty_cost_params:
                DynamicFieldHasChildObjectWithTyCostParams {
                    dynamic_field_has_child_object_with_ty_cost_base: protocol_config
                        .dynamic_field_has_child_object_with_ty_cost_base()
                        .into(),
                    dynamic_field_has_child_object_with_ty_type_cost_per_byte: protocol_config
                        .dynamic_field_has_child_object_with_ty_type_cost_per_byte()
                        .into(),
                    dynamic_field_has_child_object_with_ty_type_tag_cost_per_byte: protocol_config
                        .dynamic_field_has_child_object_with_ty_type_tag_cost_per_byte()
                        .into(),
                },

            event_emit_cost_params: EventEmitCostParams {
                event_emit_value_size_derivation_cost_per_byte: protocol_config
                    .event_emit_value_size_derivation_cost_per_byte()
                    .into(),
                event_emit_tag_size_derivation_cost_per_byte: protocol_config
                    .event_emit_tag_size_derivation_cost_per_byte()
                    .into(),
                event_emit_output_cost_per_byte: protocol_config
                    .event_emit_output_cost_per_byte()
                    .into(),
                event_emit_cost_base: protocol_config.event_emit_cost_base().into(),
            },

            borrow_uid_cost_params: BorrowUidCostParams {
                object_borrow_uid_cost_base: protocol_config.object_borrow_uid_cost_base().into(),
            },
            delete_impl_cost_params: DeleteImplCostParams {
                object_delete_impl_cost_base: protocol_config.object_delete_impl_cost_base().into(),
            },
            record_new_id_cost_params: RecordNewIdCostParams {
                object_record_new_uid_cost_base: protocol_config
                    .object_record_new_uid_cost_base()
                    .into(),
            },

            // Crypto
            crypto_invalid_arguments_cost: protocol_config.crypto_invalid_arguments_cost().into(),
            // ed25519
            ed25519_verify_cost_params: Ed25519VerifyCostParams {
                ed25519_ed25519_verify_cost_base: protocol_config
                    .ed25519_ed25519_verify_cost_base()
                    .into(),
                ed25519_ed25519_verify_msg_cost_per_byte: protocol_config
                    .ed25519_ed25519_verify_msg_cost_per_byte()
                    .into(),
                ed25519_ed25519_verify_msg_cost_per_block: protocol_config
                    .ed25519_ed25519_verify_msg_cost_per_block()
                    .into(),
            },
            // ed25519_validate_pubkey
            ed25519_validate_pubkey_cost_params: Ed25519ValidatePubkeyCostParams {
                ed25519_ed25519_validate_pubkey_cost_base: protocol_config
                    .ed25519_ed25519_validate_pubkey_cost_base_as_option()
                    .map(Into::into),
            },
            // multisig_validate_pubkey
            multisig_validate_pubkey_cost_params: MultisigValidatePubkeyCostParams {
                multisig_multisig_validate_pubkey_cost_base: protocol_config
                    .multisig_multisig_validate_pubkey_cost_base_as_option()
                    .map(Into::into),
            },
            // to_iota_address_impl
            public_key_to_iota_address_impl_cost_params: PublicKeyToIotaAddressImplCostParams {
                public_key_to_iota_address_impl_cost_base: protocol_config
                    .public_key_to_iota_address_impl_cost_base_as_option()
                    .map(Into::into),
            },
            public_key_verify_personal_message_signature_impl_cost_params:
                PublicKeyVerifyPersonalMessageSignatureImplCostParams {
                    public_key_verify_personal_message_signature_impl_cost_base: protocol_config
                        .public_key_verify_personal_message_signature_impl_cost_base_as_option()
                        .map(Into::into),
                    public_key_verify_personal_message_signature_impl_msg_cost_per_byte: protocol_config
                        .public_key_verify_personal_message_signature_impl_msg_cost_per_byte_as_option()
                        .map(Into::into),
                    public_key_verify_personal_message_signature_impl_sig_cost_per_byte: protocol_config
                        .public_key_verify_personal_message_signature_impl_sig_cost_per_byte_as_option()
                        .map(Into::into),
                },
            public_key_verify_builtin_authenticator_signature_impl_cost_params:
                PublicKeyVerifyBuiltinAuthenticatorSignatureImplCostParams {
                    public_key_verify_builtin_authenticator_signature_impl_cost_base: protocol_config
                        .public_key_verify_builtin_authenticator_signature_impl_cost_base_as_option()
                        .map(Into::into),
                    public_key_verify_builtin_authenticator_signature_impl_cost_per_byte: protocol_config
                        .public_key_verify_builtin_authenticator_signature_impl_cost_per_byte_as_option()
                        .map(Into::into),
                    public_key_verify_builtin_authenticator_signature_impl_ed25519_cost: protocol_config
                        .public_key_verify_builtin_authenticator_signature_impl_ed25519_cost_as_option()
                        .map(Into::into),
                    public_key_verify_builtin_authenticator_signature_impl_secp256k1_cost: protocol_config
                        .public_key_verify_builtin_authenticator_signature_impl_secp256k1_cost_as_option()
                        .map(Into::into),
                    public_key_verify_builtin_authenticator_signature_impl_secp256r1_cost: protocol_config
                        .public_key_verify_builtin_authenticator_signature_impl_secp256r1_cost_as_option()
                        .map(Into::into),
                    public_key_verify_builtin_authenticator_signature_impl_passkey_cost: protocol_config
                        .public_key_verify_builtin_authenticator_signature_impl_passkey_cost_as_option()
                        .map(Into::into),
                },
            smart_account_builtin_authenticator_key_proof_message_cost_params:
                SmartAccountBuiltinAuthenticatorKeyProofMessageCostParams {
                    smart_account_builtin_authenticator_key_proof_message_cost_base: protocol_config
                        .smart_account_builtin_authenticator_key_proof_message_cost_base_as_option()
                        .map(Into::into),
                },
            // hash
            hash_blake2b256_cost_params: HashBlake2b256CostParams {
                hash_blake2b256_cost_base: protocol_config.hash_blake2b256_cost_base().into(),
                hash_blake2b256_data_cost_per_byte: protocol_config
                    .hash_blake2b256_data_cost_per_byte()
                    .into(),
                hash_blake2b256_data_cost_per_block: protocol_config
                    .hash_blake2b256_data_cost_per_block()
                    .into(),
            },
            hash_keccak256_cost_params: HashKeccak256CostParams {
                hash_keccak256_cost_base: protocol_config.hash_keccak256_cost_base().into(),
                hash_keccak256_data_cost_per_byte: protocol_config
                    .hash_keccak256_data_cost_per_byte()
                    .into(),
                hash_keccak256_data_cost_per_block: protocol_config
                    .hash_keccak256_data_cost_per_block()
                    .into(),
            },
            transfer_transfer_internal_cost_params: TransferInternalCostParams {
                transfer_transfer_internal_cost_base: protocol_config
                    .transfer_transfer_internal_cost_base()
                    .into(),
            },
            transfer_freeze_object_cost_params: TransferFreezeObjectCostParams {
                transfer_freeze_object_cost_base: protocol_config
                    .transfer_freeze_object_cost_base()
                    .into(),
            },
            transfer_share_object_cost_params: TransferShareObjectCostParams {
                transfer_share_object_cost_base: protocol_config
                    .transfer_share_object_cost_base()
                    .into(),
            },
            tx_context_derive_id_cost_params: TxContextDeriveIdCostParams {
                tx_context_derive_id_cost_base: protocol_config
                    .tx_context_derive_id_cost_base()
                    .into(),
            },
            tx_context_fresh_id_cost_params: TxContextFreshIdCostParams {
                tx_context_fresh_id_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_fresh_id_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_sender_cost_params: TxContextSenderCostParams {
                tx_context_sender_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_sender_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_digest_cost_params: TxContextDigestCostParams {
                tx_context_digest_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_digest_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_epoch_cost_params: TxContextEpochCostParams {
                tx_context_epoch_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_epoch_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_epoch_timestamp_ms_cost_params: TxContextEpochTimestampMsCostParams {
                tx_context_epoch_timestamp_ms_cost_base: if protocol_config.move_native_tx_context()
                {
                    protocol_config
                        .tx_context_epoch_timestamp_ms_cost_base()
                        .into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_tx_nonce_cost_params: TxContextTxNonceCostParams {
                tx_context_tx_nonce_cost_base: protocol_config
                    .tx_context_tx_nonce_cost_base_as_option()
                    .map(Into::into),
            },
            tx_context_sponsor_cost_params: TxContextSponsorCostParams {
                tx_context_sponsor_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_sponsor_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_rgp_cost_params: TxContextRGPCostParams {
                tx_context_rgp_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_rgp_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_gas_price_cost_params: TxContextGasPriceCostParams {
                tx_context_gas_price_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_gas_price_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_gas_budget_cost_params: TxContextGasBudgetCostParams {
                tx_context_gas_budget_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_gas_budget_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_ids_created_cost_params: TxContextIdsCreatedCostParams {
                tx_context_ids_created_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_ids_created_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_replace_cost_params: TxContextReplaceCostParams {
                tx_context_replace_cost_base: if protocol_config.move_native_tx_context() {
                    protocol_config.tx_context_replace_cost_base().into()
                } else {
                    DEFAULT_UNUSED_TX_CONTEXT_ENTRY_COST.into()
                },
            },
            tx_context_chain_identifier_cost_params: TxContextChainIdentifierCostParams {
                tx_context_chain_identifier_cost_base: protocol_config
                    .tx_context_chain_identifier_cost_base_as_option()
                    .map(Into::into),
            },
            auth_context_digest_cost_params: AuthContextDigestCostParams {
                auth_context_digest_cost_base: protocol_config
                    .auth_context_digest_cost_base_as_option()
                    .map(Into::into),
            },
            auth_context_tx_data_bytes_cost_params: AuthContextTxDataBytesCostParams {
                auth_context_tx_data_bytes_cost_base: protocol_config
                    .auth_context_tx_data_bytes_cost_base_as_option()
                    .map(Into::into),
                auth_context_tx_data_bytes_cost_per_byte: protocol_config
                    .auth_context_tx_data_bytes_cost_per_byte_as_option()
                    .map(Into::into),
            },
            auth_context_tx_commands_cost_params: AuthContextTxCommandsCostParams {
                auth_context_tx_commands_cost_base: protocol_config
                    .auth_context_tx_commands_cost_base_as_option()
                    .map(Into::into),
                auth_context_tx_commands_cost_per_byte: protocol_config
                    .auth_context_tx_commands_cost_per_byte_as_option()
                    .map(Into::into),
            },
            auth_context_tx_inputs_cost_params: AuthContextTxInputsCostParams {
                auth_context_tx_inputs_cost_base: protocol_config
                    .auth_context_tx_inputs_cost_base_as_option()
                    .map(Into::into),
                auth_context_tx_inputs_cost_per_byte: protocol_config
                    .auth_context_tx_inputs_cost_per_byte_as_option()
                    .map(Into::into),
            },
            auth_context_replace_cost_params: AuthContextReplaceCostParams {
                auth_context_replace_cost_base: protocol_config
                    .auth_context_replace_cost_base_as_option()
                    .map(Into::into),
                auth_context_replace_cost_per_byte: protocol_config
                    .auth_context_replace_cost_per_byte_as_option()
                    .map(Into::into),
            },
            auth_context_authenticator_function_info_v1_cost_params:
                AuthContextAuthenticatorFunctionInfoV1CostParams {
                    auth_context_authenticator_function_info_v1_cost_base: protocol_config
                        .auth_context_authenticator_function_info_v1_cost_base_as_option()
                        .map(Into::into),
                },
            type_is_one_time_witness_cost_params: TypesIsOneTimeWitnessCostParams {
                types_is_one_time_witness_cost_base: protocol_config
                    .types_is_one_time_witness_cost_base()
                    .into(),
                types_is_one_time_witness_type_tag_cost_per_byte: protocol_config
                    .types_is_one_time_witness_type_tag_cost_per_byte()
                    .into(),
                types_is_one_time_witness_type_cost_per_byte: protocol_config
                    .types_is_one_time_witness_type_cost_per_byte()
                    .into(),
            },
            validator_validate_metadata_bcs_cost_params: ValidatorValidateMetadataBcsCostParams {
                validator_validate_metadata_cost_base: protocol_config
                    .validator_validate_metadata_cost_base()
                    .into(),
                validator_validate_metadata_data_cost_per_byte: protocol_config
                    .validator_validate_metadata_data_cost_per_byte()
                    .into(),
            },
            bls12381_bls12381_min_sig_verify_cost_params: Bls12381Bls12381MinSigVerifyCostParams {
                bls12381_bls12381_min_sig_verify_cost_base: protocol_config
                    .bls12381_bls12381_min_sig_verify_cost_base()
                    .into(),
                bls12381_bls12381_min_sig_verify_msg_cost_per_byte: protocol_config
                    .bls12381_bls12381_min_sig_verify_msg_cost_per_byte()
                    .into(),
                bls12381_bls12381_min_sig_verify_msg_cost_per_block: protocol_config
                    .bls12381_bls12381_min_sig_verify_msg_cost_per_block()
                    .into(),
            },
            bls12381_bls12381_min_pk_verify_cost_params: Bls12381Bls12381MinPkVerifyCostParams {
                bls12381_bls12381_min_pk_verify_cost_base: protocol_config
                    .bls12381_bls12381_min_pk_verify_cost_base()
                    .into(),
                bls12381_bls12381_min_pk_verify_msg_cost_per_byte: protocol_config
                    .bls12381_bls12381_min_pk_verify_msg_cost_per_byte()
                    .into(),
                bls12381_bls12381_min_pk_verify_msg_cost_per_block: protocol_config
                    .bls12381_bls12381_min_pk_verify_msg_cost_per_block()
                    .into(),
            },
            ecdsa_k1_ecrecover_cost_params: EcdsaK1EcrecoverCostParams {
                ecdsa_k1_ecrecover_keccak256_cost_base: protocol_config
                    .ecdsa_k1_ecrecover_keccak256_cost_base()
                    .into(),
                ecdsa_k1_ecrecover_keccak256_msg_cost_per_byte: protocol_config
                    .ecdsa_k1_ecrecover_keccak256_msg_cost_per_byte()
                    .into(),
                ecdsa_k1_ecrecover_keccak256_msg_cost_per_block: protocol_config
                    .ecdsa_k1_ecrecover_keccak256_msg_cost_per_block()
                    .into(),
                ecdsa_k1_ecrecover_sha256_cost_base: protocol_config
                    .ecdsa_k1_ecrecover_sha256_cost_base()
                    .into(),
                ecdsa_k1_ecrecover_sha256_msg_cost_per_byte: protocol_config
                    .ecdsa_k1_ecrecover_sha256_msg_cost_per_byte()
                    .into(),
                ecdsa_k1_ecrecover_sha256_msg_cost_per_block: protocol_config
                    .ecdsa_k1_ecrecover_sha256_msg_cost_per_block()
                    .into(),
            },
            ecdsa_k1_decompress_pubkey_cost_params: EcdsaK1DecompressPubkeyCostParams {
                ecdsa_k1_decompress_pubkey_cost_base: protocol_config
                    .ecdsa_k1_decompress_pubkey_cost_base()
                    .into(),
            },
            ecdsa_k1_secp256k1_validate_pubkey_cost_params:
                EcdsaK1Secp256k1ValidatePubkeyCostParams {
                    ecdsa_k1_secp256k1_validate_pubkey_cost_base: protocol_config
                        .ecdsa_k1_secp256k1_validate_pubkey_cost_base_as_option()
                        .map(Into::into),
                },
            ecdsa_k1_secp256k1_verify_cost_params: EcdsaK1Secp256k1VerifyCostParams {
                ecdsa_k1_secp256k1_verify_keccak256_cost_base: protocol_config
                    .ecdsa_k1_secp256k1_verify_keccak256_cost_base()
                    .into(),
                ecdsa_k1_secp256k1_verify_keccak256_msg_cost_per_byte: protocol_config
                    .ecdsa_k1_secp256k1_verify_keccak256_msg_cost_per_byte()
                    .into(),
                ecdsa_k1_secp256k1_verify_keccak256_msg_cost_per_block: protocol_config
                    .ecdsa_k1_secp256k1_verify_keccak256_msg_cost_per_block()
                    .into(),
                ecdsa_k1_secp256k1_verify_sha256_cost_base: protocol_config
                    .ecdsa_k1_secp256k1_verify_sha256_cost_base()
                    .into(),
                ecdsa_k1_secp256k1_verify_sha256_msg_cost_per_byte: protocol_config
                    .ecdsa_k1_secp256k1_verify_sha256_msg_cost_per_byte()
                    .into(),
                ecdsa_k1_secp256k1_verify_sha256_msg_cost_per_block: protocol_config
                    .ecdsa_k1_secp256k1_verify_sha256_msg_cost_per_block()
                    .into(),
            },
            ecdsa_r1_ecrecover_cost_params: EcdsaR1EcrecoverCostParams {
                ecdsa_r1_ecrecover_keccak256_cost_base: protocol_config
                    .ecdsa_r1_ecrecover_keccak256_cost_base()
                    .into(),
                ecdsa_r1_ecrecover_keccak256_msg_cost_per_byte: protocol_config
                    .ecdsa_r1_ecrecover_keccak256_msg_cost_per_byte()
                    .into(),
                ecdsa_r1_ecrecover_keccak256_msg_cost_per_block: protocol_config
                    .ecdsa_r1_ecrecover_keccak256_msg_cost_per_block()
                    .into(),
                ecdsa_r1_ecrecover_sha256_cost_base: protocol_config
                    .ecdsa_r1_ecrecover_sha256_cost_base()
                    .into(),
                ecdsa_r1_ecrecover_sha256_msg_cost_per_byte: protocol_config
                    .ecdsa_r1_ecrecover_sha256_msg_cost_per_byte()
                    .into(),
                ecdsa_r1_ecrecover_sha256_msg_cost_per_block: protocol_config
                    .ecdsa_r1_ecrecover_sha256_msg_cost_per_block()
                    .into(),
            },
            ecdsa_r1_secp256r1_validate_pubkey_cost_params:
                EcdsaR1Secp256r1ValidatePubkeyCostParams {
                    ecdsa_r1_secp256r1_validate_pubkey_cost_base: protocol_config
                        .ecdsa_r1_secp256r1_validate_pubkey_cost_base_as_option()
                        .map(Into::into),
                },
            ecdsa_r1_secp256_r1_verify_cost_params: EcdsaR1Secp256R1VerifyCostParams {
                ecdsa_r1_secp256r1_verify_keccak256_cost_base: protocol_config
                    .ecdsa_r1_secp256r1_verify_keccak256_cost_base()
                    .into(),
                ecdsa_r1_secp256r1_verify_keccak256_msg_cost_per_byte: protocol_config
                    .ecdsa_r1_secp256r1_verify_keccak256_msg_cost_per_byte()
                    .into(),
                ecdsa_r1_secp256r1_verify_keccak256_msg_cost_per_block: protocol_config
                    .ecdsa_r1_secp256r1_verify_keccak256_msg_cost_per_block()
                    .into(),
                ecdsa_r1_secp256r1_verify_sha256_cost_base: protocol_config
                    .ecdsa_r1_secp256r1_verify_sha256_cost_base()
                    .into(),
                ecdsa_r1_secp256r1_verify_sha256_msg_cost_per_byte: protocol_config
                    .ecdsa_r1_secp256r1_verify_sha256_msg_cost_per_byte()
                    .into(),
                ecdsa_r1_secp256r1_verify_sha256_msg_cost_per_block: protocol_config
                    .ecdsa_r1_secp256r1_verify_sha256_msg_cost_per_block()
                    .into(),
            },
            ecvrf_ecvrf_verify_cost_params: EcvrfEcvrfVerifyCostParams {
                ecvrf_ecvrf_verify_cost_base: protocol_config.ecvrf_ecvrf_verify_cost_base().into(),
                ecvrf_ecvrf_verify_alpha_string_cost_per_byte: protocol_config
                    .ecvrf_ecvrf_verify_alpha_string_cost_per_byte()
                    .into(),
                ecvrf_ecvrf_verify_alpha_string_cost_per_block: protocol_config
                    .ecvrf_ecvrf_verify_alpha_string_cost_per_block()
                    .into(),
            },
            groth16_prepare_verifying_key_cost_params: Groth16PrepareVerifyingKeyCostParams {
                groth16_prepare_verifying_key_bls12381_cost_base: protocol_config
                    .groth16_prepare_verifying_key_bls12381_cost_base()
                    .into(),
                groth16_prepare_verifying_key_bn254_cost_base: protocol_config
                    .groth16_prepare_verifying_key_bn254_cost_base()
                    .into(),
            },
            groth16_verify_groth16_proof_internal_cost_params:
                Groth16VerifyGroth16ProofInternalCostParams {
                    groth16_verify_groth16_proof_internal_bls12381_cost_base: protocol_config
                        .groth16_verify_groth16_proof_internal_bls12381_cost_base()
                        .into(),
                    groth16_verify_groth16_proof_internal_bls12381_cost_per_public_input:
                        protocol_config
                            .groth16_verify_groth16_proof_internal_bls12381_cost_per_public_input()
                            .into(),
                    groth16_verify_groth16_proof_internal_bn254_cost_base: protocol_config
                        .groth16_verify_groth16_proof_internal_bn254_cost_base()
                        .into(),
                    groth16_verify_groth16_proof_internal_bn254_cost_per_public_input:
                        protocol_config
                            .groth16_verify_groth16_proof_internal_bn254_cost_per_public_input()
                            .into(),
                    groth16_verify_groth16_proof_internal_public_input_cost_per_byte:
                        protocol_config
                            .groth16_verify_groth16_proof_internal_public_input_cost_per_byte()
                            .into(),
                },
            hmac_hmac_sha3_256_cost_params: HmacHmacSha3256CostParams {
                hmac_hmac_sha3_256_cost_base: protocol_config.hmac_hmac_sha3_256_cost_base().into(),
                hmac_hmac_sha3_256_input_cost_per_byte: protocol_config
                    .hmac_hmac_sha3_256_input_cost_per_byte()
                    .into(),
                hmac_hmac_sha3_256_input_cost_per_block: protocol_config
                    .hmac_hmac_sha3_256_input_cost_per_block()
                    .into(),
            },
            transfer_receive_object_internal_cost_params: TransferReceiveObjectInternalCostParams {
                transfer_receive_object_internal_cost_base: protocol_config
                    .transfer_receive_object_cost_base_as_option()
                    .unwrap_or(0)
                    .into(),
            },
            poseidon_bn254_cost_params: PoseidonBN254CostParams {
                poseidon_bn254_cost_base: protocol_config
                    .poseidon_bn254_cost_base_as_option()
                    .map(Into::into),
                poseidon_bn254_data_cost_per_block: protocol_config
                    .poseidon_bn254_cost_per_block_as_option()
                    .map(Into::into),
            },
            group_ops_cost_params: GroupOpsCostParams {
                bls12381_decode_scalar_cost: protocol_config
                    .group_ops_bls12381_decode_scalar_cost_as_option()
                    .map(Into::into),
                bls12381_decode_g1_cost: protocol_config
                    .group_ops_bls12381_decode_g1_cost_as_option()
                    .map(Into::into),
                bls12381_decode_g2_cost: protocol_config
                    .group_ops_bls12381_decode_g2_cost_as_option()
                    .map(Into::into),
                bls12381_decode_gt_cost: protocol_config
                    .group_ops_bls12381_decode_gt_cost_as_option()
                    .map(Into::into),
                bls12381_scalar_add_cost: protocol_config
                    .group_ops_bls12381_scalar_add_cost_as_option()
                    .map(Into::into),
                bls12381_g1_add_cost: protocol_config
                    .group_ops_bls12381_g1_add_cost_as_option()
                    .map(Into::into),
                bls12381_g2_add_cost: protocol_config
                    .group_ops_bls12381_g2_add_cost_as_option()
                    .map(Into::into),
                bls12381_gt_add_cost: protocol_config
                    .group_ops_bls12381_gt_add_cost_as_option()
                    .map(Into::into),
                bls12381_scalar_sub_cost: protocol_config
                    .group_ops_bls12381_scalar_sub_cost_as_option()
                    .map(Into::into),
                bls12381_g1_sub_cost: protocol_config
                    .group_ops_bls12381_g1_sub_cost_as_option()
                    .map(Into::into),
                bls12381_g2_sub_cost: protocol_config
                    .group_ops_bls12381_g2_sub_cost_as_option()
                    .map(Into::into),
                bls12381_gt_sub_cost: protocol_config
                    .group_ops_bls12381_gt_sub_cost_as_option()
                    .map(Into::into),
                bls12381_scalar_mul_cost: protocol_config
                    .group_ops_bls12381_scalar_mul_cost_as_option()
                    .map(Into::into),
                bls12381_g1_mul_cost: protocol_config
                    .group_ops_bls12381_g1_mul_cost_as_option()
                    .map(Into::into),
                bls12381_g2_mul_cost: protocol_config
                    .group_ops_bls12381_g2_mul_cost_as_option()
                    .map(Into::into),
                bls12381_gt_mul_cost: protocol_config
                    .group_ops_bls12381_gt_mul_cost_as_option()
                    .map(Into::into),
                bls12381_scalar_div_cost: protocol_config
                    .group_ops_bls12381_scalar_div_cost_as_option()
                    .map(Into::into),
                bls12381_g1_div_cost: protocol_config
                    .group_ops_bls12381_g1_div_cost_as_option()
                    .map(Into::into),
                bls12381_g2_div_cost: protocol_config
                    .group_ops_bls12381_g2_div_cost_as_option()
                    .map(Into::into),
                bls12381_gt_div_cost: protocol_config
                    .group_ops_bls12381_gt_div_cost_as_option()
                    .map(Into::into),
                bls12381_g1_hash_to_base_cost: protocol_config
                    .group_ops_bls12381_g1_hash_to_base_cost_as_option()
                    .map(Into::into),
                bls12381_g2_hash_to_base_cost: protocol_config
                    .group_ops_bls12381_g2_hash_to_base_cost_as_option()
                    .map(Into::into),
                bls12381_g1_hash_to_cost_per_byte: protocol_config
                    .group_ops_bls12381_g1_hash_to_cost_per_byte_as_option()
                    .map(Into::into),
                bls12381_g2_hash_to_cost_per_byte: protocol_config
                    .group_ops_bls12381_g2_hash_to_cost_per_byte_as_option()
                    .map(Into::into),
                bls12381_g1_msm_base_cost: protocol_config
                    .group_ops_bls12381_g1_msm_base_cost_as_option()
                    .map(Into::into),
                bls12381_g2_msm_base_cost: protocol_config
                    .group_ops_bls12381_g2_msm_base_cost_as_option()
                    .map(Into::into),
                bls12381_g1_msm_base_cost_per_input: protocol_config
                    .group_ops_bls12381_g1_msm_base_cost_per_input_as_option()
                    .map(Into::into),
                bls12381_g2_msm_base_cost_per_input: protocol_config
                    .group_ops_bls12381_g2_msm_base_cost_per_input_as_option()
                    .map(Into::into),
                bls12381_msm_max_len: protocol_config.group_ops_bls12381_msm_max_len_as_option(),
                bls12381_pairing_cost: protocol_config
                    .group_ops_bls12381_pairing_cost_as_option()
                    .map(Into::into),
                bls12381_g1_to_uncompressed_g1_cost: protocol_config
                    .group_ops_bls12381_g1_to_uncompressed_g1_cost_as_option()
                    .map(Into::into),
                bls12381_uncompressed_g1_to_g1_cost: protocol_config
                    .group_ops_bls12381_uncompressed_g1_to_g1_cost_as_option()
                    .map(Into::into),
                bls12381_uncompressed_g1_sum_base_cost: protocol_config
                    .group_ops_bls12381_uncompressed_g1_sum_base_cost_as_option()
                    .map(Into::into),
                bls12381_uncompressed_g1_sum_cost_per_term: protocol_config
                    .group_ops_bls12381_uncompressed_g1_sum_cost_per_term_as_option()
                    .map(Into::into),
                bls12381_uncompressed_g1_sum_max_terms: protocol_config
                    .group_ops_bls12381_uncompressed_g1_sum_max_terms_as_option(),
            },
            vdf_cost_params: VDFCostParams {
                vdf_verify_cost: protocol_config
                    .vdf_verify_vdf_cost_as_option()
                    .map(Into::into),
                hash_to_input_cost: protocol_config
                    .vdf_hash_to_input_cost_as_option()
                    .map(Into::into),
            },
        }
    }
}

pub fn make_stdlib_gas_params_for_protocol_config(
    protocol_config: &ProtocolConfig,
) -> GasParameters {
    macro_rules! get_gas_cost_or_default {
        ($name: ident) => {{
            debug_assert!(
                protocol_config.version.as_u64() < 53 || protocol_config.$name().is_some()
            );
            protocol_config.$name().map(Into::into).unwrap_or(0.into())
        }};
    }
    GasParameters::new(
        MSN::bcs::GasParameters {
            to_bytes: MSN::bcs::ToBytesGasParameters {
                per_input_abstract_unit: protocol_config
                    .bcs_per_input_abstract_unit_cost_as_option()
                    .map(Into::into),
                per_byte_serialized: get_gas_cost_or_default!(
                    bcs_per_byte_serialized_cost_as_option
                ),
                legacy_min_output_size: get_gas_cost_or_default!(
                    bcs_legacy_min_output_size_cost_as_option
                ),
                failure: get_gas_cost_or_default!(bcs_failure_cost_as_option),
            },
        },
        MSN::debug::GasParameters {
            print: MSN::debug::PrintGasParameters {
                base_cost: get_gas_cost_or_default!(debug_print_base_cost_as_option),
            },
            print_stack_trace: MSN::debug::PrintStackTraceGasParameters {
                base_cost: get_gas_cost_or_default!(debug_print_stack_trace_base_cost_as_option),
            },
        },
        MSN::hash::GasParameters {
            sha2_256: MSN::hash::Sha2_256GasParameters {
                base: get_gas_cost_or_default!(hash_sha2_256_base_cost_as_option),
                per_byte: get_gas_cost_or_default!(hash_sha2_256_per_byte_cost_as_option),
                legacy_min_input_len: get_gas_cost_or_default!(
                    hash_sha2_256_legacy_min_input_len_cost_as_option
                ),
            },
            sha3_256: MSN::hash::Sha3_256GasParameters {
                base: get_gas_cost_or_default!(hash_sha3_256_base_cost_as_option),
                per_byte: get_gas_cost_or_default!(hash_sha3_256_per_byte_cost_as_option),
                legacy_min_input_len: get_gas_cost_or_default!(
                    hash_sha3_256_legacy_min_input_len_cost_as_option
                ),
            },
        },
        MSN::string::GasParameters {
            check_utf8: MSN::string::CheckUtf8GasParameters {
                base: get_gas_cost_or_default!(string_check_utf8_base_cost_as_option),
                per_byte: get_gas_cost_or_default!(string_check_utf8_per_byte_cost_as_option),
            },
            is_char_boundary: MSN::string::IsCharBoundaryGasParameters {
                base: get_gas_cost_or_default!(string_is_char_boundary_base_cost_as_option),
            },
            sub_string: MSN::string::SubStringGasParameters {
                base: get_gas_cost_or_default!(string_sub_string_base_cost_as_option),
                per_byte: get_gas_cost_or_default!(string_sub_string_per_byte_cost_as_option),
            },
            index_of: MSN::string::IndexOfGasParameters {
                base: get_gas_cost_or_default!(string_index_of_base_cost_as_option),
                per_byte_pattern: get_gas_cost_or_default!(
                    string_index_of_per_byte_pattern_cost_as_option
                ),
                per_byte_searched: get_gas_cost_or_default!(
                    string_index_of_per_byte_searched_cost_as_option
                ),
            },
        },
        MSN::type_name::GasParameters {
            get: MSN::type_name::GetGasParameters {
                base: get_gas_cost_or_default!(type_name_get_base_cost_as_option),
                per_byte: get_gas_cost_or_default!(type_name_get_per_byte_cost_as_option),
            },
        },
        MSN::vector::GasParameters {
            empty: MSN::vector::EmptyGasParameters {
                base: get_gas_cost_or_default!(vector_empty_base_cost_as_option),
            },
            length: MSN::vector::LengthGasParameters {
                base: get_gas_cost_or_default!(vector_length_base_cost_as_option),
            },
            push_back: MSN::vector::PushBackGasParameters {
                base: get_gas_cost_or_default!(vector_push_back_base_cost_as_option),
                legacy_per_abstract_memory_unit: get_gas_cost_or_default!(
                    vector_push_back_legacy_per_abstract_memory_unit_cost_as_option
                ),
            },
            borrow: MSN::vector::BorrowGasParameters {
                base: get_gas_cost_or_default!(vector_borrow_base_cost_as_option),
            },
            pop_back: MSN::vector::PopBackGasParameters {
                base: get_gas_cost_or_default!(vector_pop_back_base_cost_as_option),
            },
            destroy_empty: MSN::vector::DestroyEmptyGasParameters {
                base: get_gas_cost_or_default!(vector_destroy_empty_base_cost_as_option),
            },
            swap: MSN::vector::SwapGasParameters {
                base: get_gas_cost_or_default!(vector_swap_base_cost_as_option),
            },
        },
    )
}

pub fn all_natives(silent: bool, protocol_config: &ProtocolConfig) -> NativeFunctionTable {
    let iota_framework_natives: &[(&str, &str, NativeFunction)] = &[
        ("address", "from_bytes", make_native!(address::from_bytes)),
        ("address", "to_u256", make_native!(address::to_u256)),
        ("address", "from_u256", make_native!(address::from_u256)),
        (
            "account",
            "borrow_account_uid_mut",
            make_native!(object::borrow_uid),
        ),
        (
            "account",
            "create_account_v1_impl",
            make_native!(transfer::share_object),
        ),
        (
            "account",
            "create_immutable_account_v1_impl",
            make_native!(transfer::freeze_object),
        ),
        (
            "auth_context",
            "native_digest",
            make_native!(auth_context::native_digest),
        ),
        (
            "auth_context",
            "native_sender_auth_digest",
            make_native!(auth_context::native_sender_auth_digest),
        ),
        (
            "auth_context",
            "native_sponsor_auth_digest",
            make_native!(auth_context::native_sponsor_auth_digest),
        ),
        (
            "auth_context",
            "native_sender_authenticator_function_info_v1",
            make_native!(auth_context::native_sender_authenticator_function_info_v1),
        ),
        (
            "auth_context",
            "native_sponsor_authenticator_function_info_v1",
            make_native!(auth_context::native_sponsor_authenticator_function_info_v1),
        ),
        (
            "auth_context",
            "native_tx_data_bytes",
            make_native!(auth_context::native_tx_data_bytes),
        ),
        (
            "auth_context",
            "native_tx_commands",
            make_native!(auth_context::native_tx_commands),
        ),
        (
            "auth_context",
            "native_tx_inputs",
            make_native!(auth_context::native_tx_inputs),
        ),
        (
            "auth_context",
            "native_replace",
            make_native!(auth_context::native_replace),
        ),
        ("hash", "blake2b256", make_native!(hash::blake2b256)),
        (
            "bls12381",
            "bls12381_min_sig_verify",
            make_native!(bls12381::bls12381_min_sig_verify),
        ),
        (
            "bls12381",
            "bls12381_min_pk_verify",
            make_native!(bls12381::bls12381_min_pk_verify),
        ),
        (
            "dynamic_field",
            "hash_type_and_key",
            make_native!(dynamic_field::hash_type_and_key),
        ),
        (
            "config",
            "read_setting_impl",
            make_native!(config::read_setting_impl),
        ),
        (
            "dynamic_field",
            "add_child_object",
            make_native!(dynamic_field::add_child_object),
        ),
        (
            "dynamic_field",
            "borrow_child_object",
            make_native!(dynamic_field::borrow_child_object),
        ),
        (
            "dynamic_field",
            "borrow_child_object_mut",
            make_native!(dynamic_field::borrow_child_object),
        ),
        (
            "dynamic_field",
            "remove_child_object",
            make_native!(dynamic_field::remove_child_object),
        ),
        (
            "dynamic_field",
            "has_child_object",
            make_native!(dynamic_field::has_child_object),
        ),
        (
            "dynamic_field",
            "has_child_object_with_ty",
            make_native!(dynamic_field::has_child_object_with_ty),
        ),
        (
            "ecdsa_k1",
            "secp256k1_ecrecover",
            make_native!(ecdsa_k1::ecrecover),
        ),
        (
            "ecdsa_k1",
            "decompress_pubkey",
            make_native!(ecdsa_k1::decompress_pubkey),
        ),
        (
            "ecdsa_k1",
            "secp256k1_verify",
            make_native!(ecdsa_k1::secp256k1_verify),
        ),
        ("ecvrf", "ecvrf_verify", make_native!(ecvrf::ecvrf_verify)),
        (
            "ecdsa_r1",
            "secp256r1_ecrecover",
            make_native!(ecdsa_r1::ecrecover),
        ),
        (
            "ecdsa_r1",
            "secp256r1_verify",
            make_native!(ecdsa_r1::secp256r1_verify),
        ),
        (
            "ed25519",
            "ed25519_verify",
            make_native!(ed25519::ed25519_verify),
        ),
        (
            "ed25519",
            "ed25519_validate_pubkey",
            make_native!(ed25519::ed25519_validate_pubkey),
        ),
        (
            "ecdsa_k1",
            "secp256k1_validate_pubkey",
            make_native!(ecdsa_k1::secp256k1_validate_pubkey),
        ),
        (
            "ecdsa_r1",
            "secp256r1_validate_pubkey",
            make_native!(ecdsa_r1::secp256r1_validate_pubkey),
        ),
        (
            "multisig",
            "multisig_validate_pubkey",
            make_native!(multisig::multisig_validate_pubkey),
        ),
        (
            "public_key",
            "to_iota_address_impl",
            make_native!(public_key::to_iota_address_impl),
        ),
        (
            "public_key",
            "verify_personal_message_signature_impl",
            make_native!(public_key::verify_personal_message_signature_impl),
        ),
        (
            "public_key",
            "verify_builtin_authenticator_signature_impl",
            make_native!(public_key::verify_builtin_authenticator_signature_impl),
        ),
        (
            "smart_account_builtin_authenticator",
            "key_proof_message",
            make_native!(smart_account_builtin_authenticator::key_proof_message),
        ),
        (
            "builtin_authenticator_functions",
            "borrow_account_uid",
            make_native!(object::borrow_uid),
        ),
        ("event", "emit", make_native!(event::emit)),
        (
            "event",
            "events_by_type",
            make_native!(event::get_events_by_type),
        ),
        ("event", "num_events", make_native!(event::num_events)),
        (
            "groth16",
            "verify_groth16_proof_internal",
            make_native!(groth16::verify_groth16_proof_internal),
        ),
        (
            "groth16",
            "prepare_verifying_key_internal",
            make_native!(groth16::prepare_verifying_key_internal),
        ),
        ("hmac", "hmac_sha3_256", make_native!(hmac::hmac_sha3_256)),
        ("hash", "keccak256", make_native!(hash::keccak256)),
        (
            "group_ops",
            "internal_validate",
            make_native!(group_ops::internal_validate),
        ),
        (
            "group_ops",
            "internal_add",
            make_native!(group_ops::internal_add),
        ),
        (
            "group_ops",
            "internal_sub",
            make_native!(group_ops::internal_sub),
        ),
        (
            "group_ops",
            "internal_mul",
            make_native!(group_ops::internal_mul),
        ),
        (
            "group_ops",
            "internal_div",
            make_native!(group_ops::internal_div),
        ),
        (
            "group_ops",
            "internal_hash_to",
            make_native!(group_ops::internal_hash_to),
        ),
        (
            "group_ops",
            "internal_multi_scalar_mul",
            make_native!(group_ops::internal_multi_scalar_mul),
        ),
        (
            "group_ops",
            "internal_pairing",
            make_native!(group_ops::internal_pairing),
        ),
        (
            "group_ops",
            "internal_convert",
            make_native!(group_ops::internal_convert),
        ),
        (
            "group_ops",
            "internal_sum",
            make_native!(group_ops::internal_sum),
        ),
        ("object", "delete_impl", make_native!(object::delete_impl)),
        ("object", "borrow_uid", make_native!(object::borrow_uid)),
        (
            "object",
            "record_new_uid",
            make_native!(object::record_new_uid),
        ),
        (
            "test_scenario",
            "take_from_address_by_id",
            make_native!(test_scenario::take_from_address_by_id),
        ),
        (
            "test_scenario",
            "most_recent_id_for_address",
            make_native!(test_scenario::most_recent_id_for_address),
        ),
        (
            "test_scenario",
            "was_taken_from_address",
            make_native!(test_scenario::was_taken_from_address),
        ),
        (
            "test_scenario",
            "take_immutable_by_id",
            make_native!(test_scenario::take_immutable_by_id),
        ),
        (
            "test_scenario",
            "most_recent_immutable_id",
            make_native!(test_scenario::most_recent_immutable_id),
        ),
        (
            "test_scenario",
            "was_taken_immutable",
            make_native!(test_scenario::was_taken_immutable),
        ),
        (
            "test_scenario",
            "take_shared_by_id",
            make_native!(test_scenario::take_shared_by_id),
        ),
        (
            "test_scenario",
            "most_recent_id_shared",
            make_native!(test_scenario::most_recent_id_shared),
        ),
        (
            "test_scenario",
            "was_taken_shared",
            make_native!(test_scenario::was_taken_shared),
        ),
        (
            "test_scenario",
            "end_transaction",
            make_native!(test_scenario::end_transaction),
        ),
        (
            "test_scenario",
            "ids_for_address",
            make_native!(test_scenario::ids_for_address),
        ),
        (
            "test_scenario",
            "allocate_receiving_ticket_for_object",
            make_native!(test_scenario::allocate_receiving_ticket_for_object),
        ),
        (
            "test_scenario",
            "deallocate_receiving_ticket_for_object",
            make_native!(test_scenario::deallocate_receiving_ticket_for_object),
        ),
        (
            "transfer",
            "transfer_impl",
            make_native!(transfer::transfer_internal),
        ),
        (
            "transfer",
            "freeze_object_impl",
            make_native!(transfer::freeze_object),
        ),
        (
            "transfer",
            "share_object_impl",
            make_native!(transfer::share_object),
        ),
        (
            "transfer",
            "receive_impl",
            make_native!(transfer::receive_object_internal),
        ),
        (
            "tx_context",
            "last_created_id",
            make_native!(tx_context::last_created_id),
        ),
        (
            "tx_context",
            "derive_id",
            make_native!(tx_context::derive_id),
        ),
        ("tx_context", "fresh_id", make_native!(tx_context::fresh_id)),
        (
            "tx_context",
            "native_sender",
            make_native!(tx_context::sender),
        ),
        (
            "tx_context",
            "native_digest",
            make_native!(tx_context::digest),
        ),
        (
            "tx_context",
            "native_epoch",
            make_native!(tx_context::epoch),
        ),
        (
            "tx_context",
            "native_epoch_timestamp_ms",
            make_native!(tx_context::epoch_timestamp_ms),
        ),
        (
            "tx_context",
            "native_sponsor",
            make_native!(tx_context::sponsor),
        ),
        ("tx_context", "native_rgp", make_native!(tx_context::rgp)),
        (
            "tx_context",
            "native_gas_price",
            make_native!(tx_context::gas_price),
        ),
        (
            "tx_context",
            "native_gas_budget",
            make_native!(tx_context::gas_budget),
        ),
        (
            "tx_context",
            "native_ids_created",
            make_native!(tx_context::ids_created),
        ),
        ("tx_context", "replace", make_native!(tx_context::replace)),
        (
            "tx_context",
            "native_chain_identifier",
            make_native!(tx_context::chain_identifier),
        ),
        (
            "tx_context",
            "replace_chain_identifier",
            make_native!(tx_context::replace_chain_identifier),
        ),
        (
            "tx_context",
            "native_tx_nonce",
            make_native!(tx_context::tx_nonce),
        ),
        (
            "tx_context",
            "replace_tx_nonce",
            make_native!(tx_context::replace_tx_nonce),
        ),
        (
            "types",
            "is_one_time_witness",
            make_native!(types::is_one_time_witness),
        ),
        ("test_utils", "destroy", make_native!(test_utils::destroy)),
        (
            "test_utils",
            "create_one_time_witness",
            make_native!(test_utils::create_one_time_witness),
        ),
        (
            "random",
            "generate_rand_seed_for_testing",
            make_native!(random::generate_rand_seed_for_testing),
        ),
        // Deprecated stubs for old bytecode snapshot compatibility.
        #[allow(deprecated)]
        (
            "zklogin_verified_id",
            "check_zklogin_id_internal",
            make_native!(zklogin::check_zklogin_id_internal),
        ),
        #[allow(deprecated)]
        (
            "zklogin_verified_issuer",
            "check_zklogin_issuer_internal",
            make_native!(zklogin::check_zklogin_issuer_internal),
        ),
        (
            "poseidon",
            "poseidon_bn254_internal",
            make_native!(poseidon::poseidon_bn254_internal),
        ),
        (
            "protocol_config",
            "is_feature_enabled",
            make_native!(protocol_config::is_feature_enabled),
        ),
        (
            "protocol_config",
            "get_attr",
            make_native!(protocol_config::get_attr),
        ),
        (
            "protocol_config",
            "set_feature_enabled_for_testing",
            make_native!(protocol_config::set_feature_enabled_for_testing),
        ),
        (
            "protocol_config",
            "set_attr_for_testing",
            make_native!(protocol_config::set_attr_for_testing),
        ),
        (
            "vdf",
            "vdf_verify_internal",
            make_native!(vdf::vdf_verify_internal),
        ),
        (
            "vdf",
            "hash_to_input_internal",
            make_native!(vdf::hash_to_input_internal),
        ),
        (
            "ecdsa_k1",
            "secp256k1_sign",
            make_native!(ecdsa_k1::secp256k1_sign),
        ),
        (
            "ecdsa_k1",
            "secp256k1_keypair_from_seed",
            make_native!(ecdsa_k1::secp256k1_keypair_from_seed),
        ),
    ];
    let iota_framework_natives_iter =
        iota_framework_natives
            .iter()
            .cloned()
            .map(|(module_name, func_name, func)| {
                (
                    IOTA_FRAMEWORK_ADDRESS,
                    Identifier::new(module_name).unwrap(),
                    Identifier::new(func_name).unwrap(),
                    func,
                )
            });
    let iota_system_natives: &[(&str, &str, NativeFunction)] = &[
        (
            "validator",
            "validate_metadata_bcs",
            make_native!(validator::validate_metadata_bcs),
        ),
        (
            "protocol_config",
            "is_feature_enabled",
            make_native!(protocol_config::is_feature_enabled),
        ),
        (
            "protocol_config",
            "get_attr",
            make_native!(protocol_config::get_attr),
        ),
        (
            "protocol_config",
            "set_feature_enabled_for_testing",
            make_native!(protocol_config::set_feature_enabled_for_testing),
        ),
        (
            "protocol_config",
            "set_attr_for_testing",
            make_native!(protocol_config::set_attr_for_testing),
        ),
    ];
    iota_system_natives
        .iter()
        .cloned()
        .map(|(module_name, func_name, func)| {
            (
                IOTA_SYSTEM_ADDRESS,
                Identifier::new(module_name).unwrap(),
                Identifier::new(func_name).unwrap(),
                func,
            )
        })
        .chain(iota_framework_natives_iter)
        .chain(move_stdlib_natives::all_natives(
            MOVE_STDLIB_ADDRESS,
            make_stdlib_gas_params_for_protocol_config(protocol_config),
            silent,
        ))
        .collect()
}

// ID { bytes: address }
// Extract the first field of the struct to get the address bytes.
pub fn get_receiver_object_id(object: Value) -> Result<Value, PartialVMError> {
    get_nested_struct_field(object, &[0])
}

// Object { id: UID { id: ID { bytes: address } } .. }
// Extract the first field of the struct 3 times to get the id bytes.
pub fn get_object_id(object: Value) -> Result<Value, PartialVMError> {
    get_nested_struct_field(object, &[0, 0, 0])
}

// Extract a field value that's nested inside value `v`. The offset of each
// nesting is determined by `offsets`.
pub fn get_nested_struct_field(mut v: Value, offsets: &[usize]) -> Result<Value, PartialVMError> {
    for offset in offsets {
        v = get_nth_struct_field(v, *offset)?;
    }
    Ok(v)
}

pub fn get_nth_struct_field(v: Value, n: usize) -> Result<Value, PartialVMError> {
    let mut itr = v.value_as::<Struct>()?.unpack()?;
    Ok(itr.nth(n).unwrap())
}

/// Returns the struct tag, non-annotated type layout, and fully annotated type
/// layout of `ty`.
pub(crate) fn get_tag_and_layouts(
    context: &NativeContext,
    ty: &Type,
) -> PartialVMResult<Option<(StructTag, R::MoveTypeLayout, A::MoveTypeLayout)>> {
    let tag = match context.type_to_type_tag(ty)? {
        TypeTag::Struct(s) => s,
        _ => {
            return Err(
                PartialVMError::new(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR)
                    .with_message("IOTA verifier guarantees this is a struct".to_string()),
            );
        }
    };
    let Some(layout) = context.type_to_type_layout(ty)? else {
        return Ok(None);
    };
    let Some(annotated_layout) = context.type_to_fully_annotated_layout(ty)? else {
        return Ok(None);
    };
    Ok(Some((*tag, layout, annotated_layout)))
}

#[macro_export]
macro_rules! make_native {
    ($native: expr) => {
        Arc::new(
            move |context, ty_args, args| -> PartialVMResult<NativeResult> {
                $native(context, ty_args, args)
            },
        )
    };
}

#[macro_export]
macro_rules! get_extension {
    ($context: expr, $ext: ty) => {
        $context.extensions().get::<$ext>()
    };
    ($context: expr) => {
        $context.extensions().get()
    };
}

#[macro_export]
macro_rules! get_extension_mut {
    ($context: expr, $ext: ty) => {
        $context.extensions_mut().get_mut::<$ext>()
    };
    ($context: expr) => {
        $context.extensions_mut().get_mut()
    };
}

pub(crate) fn legacy_test_cost() -> InternalGas {
    InternalGas::new(0)
}
