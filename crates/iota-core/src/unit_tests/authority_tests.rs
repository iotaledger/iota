// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashSet, convert::TryInto, num::NonZeroUsize, path::PathBuf, str::FromStr,
    sync::Arc,
};

use bcs;
use fastcrypto::traits::KeyPair;
use futures::{StreamExt, stream::FuturesUnordered};
use iota_config::{genesis::Genesis, node::AuthorityOverloadConfig};
use iota_framework::BuiltInFramework;
use iota_json_rpc_types::{
    IotaExecutionStatus, IotaTransactionBlockEffects, IotaTransactionBlockEffectsAPI,
    IotaTransactionBlockEvents,
};
use iota_macros::sim_test;
use iota_protocol_config::{
    Chain, PerObjectCongestionControlMode, ProtocolConfig, ProtocolVersion,
};
use iota_sdk_crypto::{IotaSigner as _, Signer as _, ed25519::Ed25519PrivateKey};
use iota_sdk_move_types::iota_system::iota_system::IotaSystemState as IotaSystemStateWrapper;
use iota_sdk_types::{
    Address, Argument, CanceledTransaction, CheckpointContents, CheckpointSequenceNumber, Command,
    ConsensusDeterminedVersionAssignments, Digest, EpochId, ExecutionError, ExecutionStatus,
    GasPayment, Identifier, MoveStruct, ObjectData, ObjectDigest, ObjectId, ObjectReference,
    OwnedObjectReference, Owner, ProgrammableTransaction, RandomnessRound, SharedObjectReference,
    SignatureScheme, StructTag, Transaction, TransactionDigest, TransactionEffects,
    TransactionEffectsDigest, TransactionExpiration, TransactionKind, TransactionV1, TypeTag,
    UserSignature, Version, VersionAssignment,
    crypto::{
        Intent, IntentScope, MultisigAggregatedSignature, MultisigCommittee, MultisigMember,
        MultisigMemberSignature, PersonalMessage,
    },
};
use iota_types::{
    attestation::AttestedTransaction,
    base_types::{
        AuthorityName, ExecutionDigests, TxContext, dbg_addr, dbg_object_id, random_object_ref,
    },
    committee::Committee,
    crypto::{
        AccountPrivateKey, AggregateAuthorityPublicKey, AuthorityKeyPair, AuthoritySignInfo,
        get_key_pair, random_committee_key_pairs_of_size,
    },
    digests::ChainIdentifier,
    dynamic_field::{DynamicFieldInfo, DynamicFieldType},
    effects::{TestEffectsBuilder, TransactionEffectsAPI, TransactionEffectsExt},
    epoch_data::EpochData,
    error::{IotaError, IotaResult, UserInputError},
    executable_transaction::VerifiedExecutableTransaction,
    execution::SharedInput,
    full_checkpoint_content::{CheckpointData, CheckpointTransaction},
    gas_coin::{GasCoin, SIMULATION_GAS_COIN_VALUE},
    gas_model::units_types::Gas,
    in_memory_storage::InMemoryStorage,
    inner_temporary_store::PackageStoreWithFallback,
    iota_system_state::IotaSystemStateTrait,
    messages_checkpoint::CheckpointContentsExt,
    messages_consensus::{AuthorityCapabilitiesV1, ConsensusTransaction, ConsensusTransactionKind},
    messages_grpc::{LayoutGenerationOption, ObjectInfoRequest, TransactionInfoRequest},
    object::{GAS_VALUE_FOR_TESTING, MoveStructExt, OBJECT_START_VERSION, Object, PastObjectRead},
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    randomness_state::get_randomness_state_obj_initial_shared_version,
    signature::VerifyParams,
    supported_protocol_versions::{SupportedProtocolVersions, SupportedProtocolVersionsWithHashes},
    transaction::{
        CallArg, CancelledObjects, MAX_PROGRAMMABLE_TX_INPUTS, SenderSignedTransactionAPI,
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS, TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER, TransactionAPI, TransactionEnvelope, TransactionKey,
        VerifiedCertificate, VerifiedTransaction,
    },
    transaction_executor::{SimulateTransactionResult, VmChecks},
    utils::{
        assert_size_limit_err, ptb_above_max_tx_size, ptb_with_pure_inputs,
        to_sender_signed_transaction, to_sender_signed_transaction_with_multi_signers,
    },
};
use move_binary_format::{
    CompiledModule,
    file_format::{self, AddressIdentifierIndex, IdentifierIndex, ModuleHandle},
    file_format_common::BinaryConstants,
};
use move_core_types::{account_address::AccountAddress, gas_algebra::InternalGas};
use rand::{
    RngExt, SeedableRng,
    distr::{Distribution, Uniform},
    prelude::StdRng,
    seq::SliceRandom,
};
use serde_json::json;

pub use crate::authority::authority_test_utils::*;
#[cfg(msim)]
use crate::authority::shared_object_version_manager::Schedulable;
use crate::{
    authority::{
        AuthorityState, AuthorityStore, ExecutionEnv,
        authority_per_epoch_store::{AuthorityPerEpochStore, TxLockGuard},
        authority_store_tables::AuthorityPerpetualTables,
        move_integration_tests::build_and_publish_test_package_with_upgrade_cap,
        test_authority_builder::TestAuthorityBuilder,
        transaction_deferral::DeferralKey,
    },
    authority_client::{NetworkAuthorityClient, validator::ValidatorAPI},
    authority_server::AuthorityServer,
    checkpoints::{CheckpointServiceNoop, CheckpointStore},
    consensus_adapter::{
        ConnectionMonitorStatusForTests, ConsensusAdapter, ConsensusAdapterMetrics,
        MockConsensusClient,
    },
    consensus_handler::SequencedConsensusTransaction,
    execution_cache::ExecutionCacheCommit,
    execution_scheduler::ExecutionSchedulerAPI,
    post_consensus_validation::PostConsensusDecision,
    storage::{GrpcReadStore, RocksDbStore},
    test_utils::{
        init_state_parameters_from_rng, make_transfer_object_transaction, set_scheduler_env,
    },
    transaction_input_loader::TransactionInputLoader,
};

pub enum TestCallArg {
    Pure(Vec<u8>),
    Object(ObjectId),
    ObjVec(Vec<ObjectId>),
}

impl TestCallArg {
    pub async fn to_call_arg(
        self,
        builder: &mut ProgrammableTransactionBuilder,
        state: &AuthorityState,
    ) -> Argument {
        match self {
            Self::Pure(value) => builder.pure_bytes(value, false),
            Self::Object(object_id) => builder
                .input(Self::call_arg_from_id(object_id, state).await)
                .unwrap(),
            Self::ObjVec(vec) => {
                let mut refs = vec![];
                for object_id in vec {
                    refs.push(Self::call_arg_from_id(object_id, state).await)
                }
                builder.make_obj_vec(refs).unwrap()
            }
        }
    }

    async fn call_arg_from_id(object_id: ObjectId, state: &AuthorityState) -> CallArg {
        let object = state.get_object(&object_id).unwrap();
        match &object.owner {
            Owner::Address(_) | Owner::Object(_) | Owner::Immutable => {
                CallArg::ImmutableOrOwned(object.object_ref())
            }
            Owner::Shared(initial_shared_version) => CallArg::Shared(SharedObjectReference::new(
                object_id,
                *initial_shared_version,
                true,
            )),
            _ => unimplemented!("a new Owner enum variant was added and needs to be handled"),
        }
    }
}

// TODO break this up into a cleaner set of components. It does a bit too much
// currently
async fn construct_shared_object_transaction_with_version(
    initial_shared_version_override: Option<Version>,
) -> (
    Arc<AuthorityState>,
    Arc<AuthorityState>,
    VerifiedTransaction,
    ObjectId,
    ObjectId,
) {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

    // Initialize an authority with a (owned) gas object and a shared object.
    let gas_object_id = ObjectId::random();
    let (shared_object_id, shared_object) = {
        let (authority, package) =
            init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;
        let effects = call_move_(
            &authority,
            None,
            &gas_object_id,
            &sender,
            &sender_key,
            &package.object_id,
            "object_basics",
            "share",
            vec![],
            vec![],
            true,
        )
        .await
        .unwrap();
        effects.status().unwrap();
        let shared_object_id = effects.created()[0].reference().object_id;
        let mut shared_object = authority.get_object(&shared_object_id).unwrap();
        if let Some(initial_shared_version) = initial_shared_version_override {
            shared_object
                .data
                .as_opt_mut_struct()
                .unwrap()
                .increment_version_to(initial_shared_version);
            shared_object.owner = Owner::Shared(initial_shared_version);
        }
        shared_object.previous_transaction = TransactionDigest::GENESIS_MARKER;
        (shared_object_id, shared_object)
    };
    let initial_shared_version = shared_object.version();

    // Make a sample transaction.
    let (validator, fullnode, package) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;
    validator.insert_genesis_object(shared_object.clone());
    fullnode.insert_genesis_object(shared_object.clone());
    let rgp = validator.reference_gas_price_for_testing().unwrap();
    let gas_object = validator.get_object(&gas_object_id);
    let gas_object_ref = gas_object.unwrap().object_ref();
    let tx = Transaction::new_move_call(
        sender,
        package.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("set_value"),
        // type_args
        vec![],
        gas_object_ref,
        // args
        vec![
            CallArg::Shared(SharedObjectReference::new(
                shared_object_id,
                initial_shared_version,
                true,
            )),
            CallArg::Pure(16u64.to_le_bytes().to_vec()),
        ],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();
    (
        validator,
        fullnode,
        VerifiedTransaction::new_unchecked(to_sender_signed_transaction(tx, &sender_key)),
        gas_object_id,
        shared_object_id,
    )
}

#[tokio::test]
async fn test_dry_run_transaction_block() {
    let (validator, fullnode, transaction, gas_object_id, shared_object_id) =
        construct_shared_object_transaction_with_version(None).await;
    let initial_shared_object_version = validator.get_object(&shared_object_id).unwrap().version();

    let result = fullnode
        .simulate_transaction(transaction.data().transaction().clone(), VmChecks::Enabled)
        .unwrap();
    assert_eq!(result.effects.status(), &ExecutionStatus::Success);
    let gas_usage = result.effects.gas_cost_summary().clone();

    // Make sure that objects are not mutated after dry run.
    let gas_object_version = fullnode.get_object(&gas_object_id).unwrap().version();
    assert_eq!(gas_object_version, OBJECT_START_VERSION);
    let shared_object_version = fullnode.get_object(&shared_object_id).unwrap().version();
    assert_eq!(shared_object_version, initial_shared_object_version);

    let tx = transaction.data().transaction();
    let txn = Transaction::new_with_gas_coins(
        tx.kind().clone(),
        tx.sender(),
        vec![],
        tx.gas_budget(),
        tx.gas_price(),
    );
    let result = fullnode
        .simulate_transaction(txn, VmChecks::Enabled)
        .unwrap();
    let gas_usage_no_gas = result.effects.gas_cost_summary();
    assert_eq!(result.effects.status(), &ExecutionStatus::Success);
    assert_eq!(&gas_usage, gas_usage_no_gas);
}

#[tokio::test]
async fn test_dry_run_no_gas_big_transfer() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let gas_object_id = ObjectId::random();
    let (_, fullnode, _) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;

    let amount = 1_000_000_000u64;
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.transfer_iota(recipient, Some(amount));
    let pt = builder.finish();
    let tx = Transaction::new_programmable(
        sender,
        vec![],
        pt,
        ProtocolConfig::get_for_max_version_UNSAFE().max_tx_gas(),
        fullnode.reference_gas_price_for_testing().unwrap(),
    );

    let signed = to_sender_signed_transaction(tx, &sender_key);

    let result = fullnode
        .simulate_transaction(signed.data().transaction().clone(), VmChecks::Enabled)
        .unwrap();
    assert_eq!(result.effects.status(), &ExecutionStatus::Success);
}

#[tokio::test]
async fn test_dev_inspect_object_by_bytes() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (validator, fullnode, object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;

    // test normal call
    let SimulateTransactionResult {
        effects,
        execution_result,
        ..
    } = call_dev_inspect(
        &fullnode,
        &sender,
        &object_basics.object_id,
        "object_basics",
        "create",
        vec![],
        vec![
            TestCallArg::Pure(bcs::to_bytes(&(16_u64)).unwrap()),
            TestCallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
    )
    .await
    .unwrap();
    assert_eq!(effects.created().len(), 1);
    // random gas is mutated
    assert_eq!(effects.mutated().len(), 1);
    assert!(effects.deleted().is_empty());
    assert!(effects.gas_cost_summary().computation_cost > 0);
    assert!(effects.gas_cost_summary().computation_cost_burned > 0);

    let mut results = execution_result.unwrap();
    assert_eq!(results.len(), 1);
    let exec_results = results.pop().unwrap();
    let (mutable_reference_outputs, return_values) = exec_results;
    assert!(mutable_reference_outputs.is_empty());
    assert!(return_values.is_empty());
    let dev_inspect_gas_summary = effects.gas_cost_summary().clone();

    // actually make the call to make an object
    let effects = call_move_(
        &validator,
        Some(&fullnode),
        &gas_object_id,
        &sender,
        &sender_key,
        &object_basics.object_id,
        "object_basics",
        "create",
        vec![],
        vec![
            TestCallArg::Pure(bcs::to_bytes(&(16_u64)).unwrap()),
            TestCallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        false,
    )
    .await
    .unwrap();
    let created_object_id = effects.created()[0].reference().object_id;
    let created_object = validator.get_object(&created_object_id).unwrap();
    let created_object_bytes = created_object
        .data
        .as_opt_struct()
        .unwrap()
        .contents()
        .to_vec();
    // gas used should be the same
    assert_eq!(effects.gas_cost_summary(), &dev_inspect_gas_summary);

    // use the created object directly, via its bytes
    let SimulateTransactionResult {
        effects,
        execution_result,
        ..
    } = call_dev_inspect(
        &fullnode,
        &sender,
        &object_basics.object_id,
        "object_basics",
        "set_value",
        vec![],
        vec![
            TestCallArg::Pure(created_object_bytes),
            TestCallArg::Pure(bcs::to_bytes(&100_u64).unwrap()),
        ],
    )
    .await
    .unwrap();
    assert!(effects.created().is_empty());
    // the object is not marked as mutated, since it was passed in via bytes
    // but random gas is mutated
    assert_eq!(effects.mutated().len(), 1);
    assert!(effects.deleted().is_empty());
    assert!(effects.gas_cost_summary().computation_cost > 0);
    assert!(effects.gas_cost_summary().computation_cost_burned > 0);

    let mut results = execution_result.unwrap();
    assert_eq!(results.len(), 1);
    let exec_results = results.pop().unwrap();
    let (mutable_reference_outputs, return_values) = exec_results;
    assert_eq!(mutable_reference_outputs.len(), 1);
    assert!(return_values.is_empty());
    let updated_reference_bytes = &mutable_reference_outputs[0].1;

    // make the same call with the object id
    let effects = call_move_(
        &validator,
        Some(&fullnode),
        &gas_object_id,
        &sender,
        &sender_key,
        &object_basics.object_id,
        "object_basics",
        "set_value",
        vec![],
        vec![
            TestCallArg::Object(created_object_id),
            TestCallArg::Pure(bcs::to_bytes(&100_u64).unwrap()),
        ],
        false,
    )
    .await
    .unwrap();
    assert!(effects.created().is_empty());
    assert_eq!(effects.mutated().len(), 2);
    assert!(effects.deleted().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());

    // compare the bytes
    let updated_object = validator.get_object(&created_object_id).unwrap();
    let updated_object_bytes = updated_object.data.as_opt_struct().unwrap().contents();
    assert_eq!(updated_object_bytes, updated_reference_bytes)
}

#[tokio::test]
async fn test_dev_inspect_unowned_object() {
    let (alice, alice_key): (_, AccountPrivateKey) = get_key_pair();
    let alice_gas_id = ObjectId::random();
    let (validator, fullnode, object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(alice, alice_gas_id)]).await;
    let bob = Address::random();

    // make an object, send it to bob
    let effects = call_move_(
        &validator,
        Some(&fullnode),
        &alice_gas_id,
        &alice,
        &alice_key,
        &object_basics.object_id,
        "object_basics",
        "create",
        vec![],
        vec![
            TestCallArg::Pure(bcs::to_bytes(&(16_u64)).unwrap()),
            TestCallArg::Pure(bcs::to_bytes(&bob).unwrap()),
        ],
        false,
    )
    .await
    .unwrap();
    let created_object_id = effects.created()[0].reference().object_id;
    let created_object = validator.get_object(&created_object_id).unwrap();
    assert!(alice != bob);
    assert_eq!(created_object.owner, Owner::Address(bob));

    // alice uses the object with dev inspect, despite not being the owner
    let SimulateTransactionResult {
        effects,
        execution_result,
        ..
    } = call_dev_inspect(
        &fullnode,
        &alice,
        &object_basics.object_id,
        "object_basics",
        "set_value",
        vec![],
        vec![
            TestCallArg::Object(created_object_id),
            TestCallArg::Pure(bcs::to_bytes(&100_u64).unwrap()),
        ],
    )
    .await
    .unwrap();
    assert!(effects.created().is_empty());
    // random gas and input object are mutated
    assert_eq!(effects.mutated().len(), 2);
    assert!(effects.deleted().is_empty());
    assert!(effects.gas_cost_summary().computation_cost > 0);
    assert!(effects.gas_cost_summary().computation_cost_burned > 0);

    let mut results = execution_result.unwrap();
    assert_eq!(results.len(), 1);
    let exec_results = results.pop().unwrap();
    let (mutable_reference_outputs, return_values) = exec_results;
    assert_eq!(mutable_reference_outputs.len(), 1);
    assert!(return_values.is_empty());
}

#[tokio::test]
async fn test_dev_inspect_dynamic_field() {
    let (test_object1_bytes, test_object2_bytes) = {
        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
        let gas_object_id = ObjectId::random();
        let (validator, fullnode, object_basics) =
            init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)])
                .await;
        macro_rules! mk_obj {
            () => {{
                let effects = call_move_(
                    &validator,
                    Some(&fullnode),
                    &gas_object_id,
                    &sender,
                    &sender_key,
                    &object_basics.object_id,
                    "object_basics",
                    "create",
                    vec![],
                    vec![
                        TestCallArg::Pure(bcs::to_bytes(&(16_u64)).unwrap()),
                        TestCallArg::Pure(bcs::to_bytes(&sender).unwrap()),
                    ],
                    false,
                )
                .await
                .unwrap();
                assert!(effects.status().is_success(), "{:#?}", effects.status());
                let created_object_id = effects.created()[0].reference().object_id;
                let created_object = validator.get_object(&created_object_id).unwrap();
                created_object
                    .data
                    .as_opt_struct()
                    .unwrap()
                    .contents()
                    .to_vec()
            }};
        }
        (mk_obj!(), mk_obj!())
    };

    let sender = Address::random();
    let gas_object_id = ObjectId::random();
    let (_validator, fullnode, object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;

    // add a dynamic field to itself
    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::Pure(test_object1_bytes.clone()),
            CallArg::Pure(test_object1_bytes.clone()),
        ],
        commands: vec![Command::new_move_call(
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("add_ofield"),
            vec![],
            vec![Argument::Input(0), Argument::Input(1)],
        )],
    };
    let kind = TransactionKind::new_programmable(pt);
    let result = dev_inspect(&fullnode, sender, kind, None).unwrap();
    // produces an error
    let err = result.execution_result.unwrap_err().to_string();
    assert!(
        err.contains("CircularObjectOwnership"),
        "unexpected error: {err}"
    );

    // add a dynamic field to an object
    let SimulateTransactionResult {
        effects,
        execution_result,
        ..
    } = call_dev_inspect(
        &fullnode,
        &sender,
        &object_basics.object_id,
        "object_basics",
        "add_ofield",
        vec![],
        vec![
            TestCallArg::Pure(test_object1_bytes.clone()),
            TestCallArg::Pure(test_object2_bytes.clone()),
        ],
    )
    .await
    .unwrap();
    let mut results = execution_result.unwrap();
    assert_eq!(effects.created().len(), 1);
    // random gas is mutated
    assert_eq!(effects.mutated().len(), 1);
    // nothing is deleted
    assert!(effects.deleted().is_empty());
    assert!(effects.gas_cost_summary().computation_cost > 0);
    assert!(effects.gas_cost_summary().computation_cost_burned > 0);

    assert_eq!(results.len(), 1);
    let exec_results = results.pop().unwrap();
    let (mutable_reference_outputs, return_values) = exec_results;
    assert_eq!(mutable_reference_outputs.len(), 1);
    assert!(return_values.is_empty());
}

#[tokio::test]
async fn test_dev_inspect_return_values() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (validator, fullnode, object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;

    // make an object
    let init_value = 16_u64;
    let effects = call_move_(
        &validator,
        Some(&fullnode),
        &gas_object_id,
        &sender,
        &sender_key,
        &object_basics.object_id,
        "object_basics",
        "create",
        vec![],
        vec![
            TestCallArg::Pure(bcs::to_bytes(&(init_value)).unwrap()),
            TestCallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        false,
    )
    .await
    .unwrap();
    let created_object_id = effects.created()[0].reference().object_id;
    let created_object = validator.get_object(&created_object_id).unwrap();
    let created_object_bytes = created_object
        .data
        .as_opt_struct()
        .unwrap()
        .contents()
        .to_vec();

    // mutably borrow a value from it's bytes
    let SimulateTransactionResult {
        execution_result, ..
    } = call_dev_inspect(
        &fullnode,
        &sender,
        &object_basics.object_id,
        "object_basics",
        "borrow_value_mut",
        vec![],
        vec![TestCallArg::Pure(created_object_bytes.clone())],
    )
    .await
    .unwrap();
    let mut results = execution_result.unwrap();
    assert_eq!(results.len(), 1);
    let exec_results = results.pop().unwrap();
    let (mutable_reference_outputs, mut return_values) = exec_results;
    assert_eq!(mutable_reference_outputs.len(), 1);
    assert_eq!(return_values.len(), 1);
    let (return_value_1, return_type) = return_values.pop().unwrap();
    let deserialized_rv1: u64 = bcs::from_bytes(&return_value_1).unwrap();
    assert_eq!(init_value, deserialized_rv1);
    assert!(matches!(return_type, TypeTag::U64));

    // borrow a value from it's bytes
    let SimulateTransactionResult {
        execution_result, ..
    } = call_dev_inspect(
        &fullnode,
        &sender,
        &object_basics.object_id,
        "object_basics",
        "borrow_value",
        vec![],
        vec![TestCallArg::Pure(created_object_bytes.clone())],
    )
    .await
    .unwrap();
    let mut results = execution_result.unwrap();
    assert_eq!(results.len(), 1);
    let exec_results = results.pop().unwrap();
    let (mutable_reference_outputs, mut return_values) = exec_results;
    assert!(mutable_reference_outputs.is_empty());
    assert_eq!(return_values.len(), 1);
    let (return_value_1, return_type) = return_values.pop().unwrap();
    let deserialized_rv1: u64 = bcs::from_bytes(&return_value_1).unwrap();
    assert_eq!(init_value, deserialized_rv1);
    assert!(matches!(return_type, TypeTag::U64));

    // read one value from it's bytes
    let SimulateTransactionResult {
        execution_result, ..
    } = call_dev_inspect(
        &fullnode,
        &sender,
        &object_basics.object_id,
        "object_basics",
        "get_value",
        vec![],
        vec![TestCallArg::Pure(created_object_bytes.clone())],
    )
    .await
    .unwrap();
    let mut results = execution_result.unwrap();
    assert_eq!(results.len(), 1);
    let exec_results = results.pop().unwrap();
    let (mutable_reference_outputs, mut return_values) = exec_results;
    assert!(mutable_reference_outputs.is_empty());
    assert_eq!(return_values.len(), 1);
    let (return_value_1, return_type) = return_values.pop().unwrap();
    let deserialized_rv1: u64 = bcs::from_bytes(&return_value_1).unwrap();
    assert_eq!(init_value, deserialized_rv1);
    assert!(matches!(return_type, TypeTag::U64));

    // An unused value without drop is an error normally
    let effects = call_move_(
        &validator,
        Some(&fullnode),
        &gas_object_id,
        &sender,
        &sender_key,
        &object_basics.object_id,
        "object_basics",
        "wrap_object",
        vec![],
        vec![TestCallArg::Object(created_object_id)],
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        effects.status(),
        &ExecutionStatus::Failure {
            error: ExecutionError::UnusedValueWithoutDrop {
                result: 0,
                subresult: 0,
            },
            command: None,
        }
    );

    // An unused value without drop is not an error in dev inspect
    let SimulateTransactionResult {
        execution_result, ..
    } = call_dev_inspect(
        &fullnode,
        &sender,
        &object_basics.object_id,
        "object_basics",
        "wrap_object",
        vec![],
        vec![TestCallArg::Pure(created_object_bytes)],
    )
    .await
    .unwrap();
    let mut results = execution_result.unwrap();
    assert_eq!(results.len(), 1);
    let exec_results = results.pop().unwrap();
    let (mutable_reference_outputs, mut return_values) = exec_results;
    assert!(mutable_reference_outputs.is_empty());
    assert_eq!(return_values.len(), 1);
    let (_return_value, return_type) = return_values.pop().unwrap();
    let expected_type = TypeTag::Struct(Box::new(StructTag::new(
        object_basics.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("Wrapper"),
        vec![],
    )));
    assert_eq!(return_type, expected_type);
}

#[tokio::test]
async fn test_dev_inspect_gas_coin_argument() {
    let (validator, fullnode, _object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;
    let epoch_store = validator.epoch_store_for_testing();
    let protocol_config = epoch_store.protocol_config();

    let sender = Address::random();
    let recipient = Address::random();
    let amount = 500;
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.pay_iota(vec![recipient], vec![amount]).unwrap();
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    let results = dev_inspect(&fullnode, sender, kind, None)
        .unwrap()
        .execution_result
        .unwrap();
    assert_eq!(results.len(), 2);
    // Split results
    let (mutable_reference_outputs, return_values) = &results[0];
    // check argument is the gas coin updated
    assert_eq!(mutable_reference_outputs.len(), 1);
    let (arg, arg_value, arg_type) = &mutable_reference_outputs[0];
    assert_eq!(arg, &Argument::Gas);
    check_coin_value(
        arg_value,
        arg_type,
        SIMULATION_GAS_COIN_VALUE - protocol_config.max_tx_gas() - amount,
    );

    assert_eq!(return_values.len(), 1);
    let (ret_value, ret_type) = &return_values[0];
    check_coin_value(ret_value, ret_type, amount);

    // Transfer results
    let (mutable_reference_outputs, return_values) = &results[1];
    assert!(mutable_reference_outputs.is_empty());
    assert!(return_values.is_empty());
}

/// A gas budget supplied by the caller is metered against, rather than being
/// replaced by `max_tx_gas`.
#[tokio::test]
async fn test_dev_inspect_uses_supplied_gas_budget() {
    let (validator, fullnode, _object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;
    let epoch_store = validator.epoch_store_for_testing();
    let max_tx_gas = epoch_store.protocol_config().max_tx_gas();
    let gas_budget = max_tx_gas / 2;
    assert_ne!(gas_budget, max_tx_gas);

    let sender = Address::random();
    let recipient = Address::random();
    let amount = 500;
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.pay_iota(vec![recipient], vec![amount]).unwrap();
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    let results = dev_inspect_with_budget(&fullnode, sender, kind, None, Some(gas_budget))
        .unwrap()
        .execution_result
        .unwrap();

    // The gas coin is debited by the supplied budget, not by `max_tx_gas`.
    assert_eq!(results.len(), 2);
    let (mutable_reference_outputs, _) = &results[0];
    assert_eq!(mutable_reference_outputs.len(), 1);
    let (arg, arg_value, arg_type) = &mutable_reference_outputs[0];
    assert_eq!(arg, &Argument::Gas);
    check_coin_value(
        arg_value,
        arg_type,
        SIMULATION_GAS_COIN_VALUE - gas_budget - amount,
    );
}

/// An unset gas budget becomes as much as the gas coins can back, up to
/// `max_tx_gas`, so a coin holding less than the maximum still gets an estimate
/// rather than being rejected over a budget the caller never asked for.
///
/// The budget is still held back for the whole programmable transaction, so
/// capping it to the balance leaves a transaction that also pays out of its own
/// gas coin nothing to pay with — that caller has to declare a budget, as it
/// would on chain.
#[tokio::test]
async fn test_simulate_unset_gas_budget_is_capped_by_the_gas_coin_balance() {
    let sender = Address::random();
    let recipient = Address::random();
    let (validator, fullnode, object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;

    let protocol_config = validator
        .epoch_store_for_testing()
        .protocol_config()
        .clone();
    let max_tx_gas = protocol_config.max_tx_gas();
    let min_gas_budget =
        protocol_config.base_tx_cost_fixed() * fullnode.reference_gas_price_for_testing().unwrap();

    // A transfer out of the gas coin, which competes with the budget execution
    // holds back, and a Move call that leaves the gas coin's balance alone.
    let paying_from_gas_coin = || {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.pay_iota(vec![recipient], vec![500]).unwrap();
        TransactionKind::new_programmable(builder.finish())
    };
    let leaving_gas_coin_alone = || {
        TransactionKind::new_programmable(ProgrammableTransaction {
            inputs: vec![CallArg::pure(&(32_u64)), CallArg::pure(&sender)],
            commands: vec![Command::new_move_call(
                object_basics.object_id,
                Identifier::from_static("object_basics"),
                Identifier::from_static("create"),
                vec![],
                vec![Argument::Input(0), Argument::Input(1)],
            )],
        })
    };

    let simulate = |gas_balance: u64, kind: TransactionKind, checks| {
        let gas_object = Object::new_gas_with_balance_and_owner_for_testing(gas_balance, sender);
        let gas_object_ref = gas_object.object_ref();
        validator.insert_genesis_object(gas_object.clone());
        fullnode.insert_genesis_object(gas_object);

        fullnode.simulate_transaction(
            Transaction::V1(TransactionV1 {
                kind,
                sender,
                gas_payment: GasPayment {
                    objects: vec![gas_object_ref],
                    owner: sender,
                    price: 0,
                    budget: 0,
                },
                expiration: TransactionExpiration::None,
            }),
            checks,
        )
    };

    for checks in [VmChecks::Enabled, VmChecks::Disabled] {
        // A coin backing `max_tx_gas` with room to spare: the budget stays at the
        // protocol maximum, leaving the rest of the balance for the transfer.
        let result = simulate(max_tx_gas * 4, paying_from_gas_coin(), checks)
            .unwrap_or_else(|e| panic!("{checks:?} should simulate a well-funded coin: {e}"));
        assert!(result.effects.status().is_success(), "{checks:?}");
        // The supplied coin was used rather than a mock one being minted.
        assert!(result.mock_gas_id.is_none(), "{checks:?}");

        // A coin below `max_tx_gas` still reports what the transaction costs, as
        // long as the transaction does not also spend the coin down. Being able to
        // estimate without holding `max_tx_gas` is the point of the cap.
        let result = simulate(max_tx_gas / 2, leaving_gas_coin_alone(), checks)
            .unwrap_or_else(|e| panic!("{checks:?} should simulate a coin under the maximum: {e}"));
        assert!(result.effects.status().is_success(), "{checks:?}");
        let gas_used = result.effects.gas_cost_summary().net_gas_usage();
        assert!(gas_used > 0, "{checks:?}: the run should report a cost");
        assert!(
            (gas_used as u64) < max_tx_gas / 2,
            "{checks:?}: the cost should sit inside the coin's balance"
        );

        // The same coin cannot also pay out of itself: the capped budget is held
        // back for the whole programmable transaction, so the transfer runs out of
        // balance. Such a caller has to name a budget it can cover, as it would
        // for a real transaction.
        let result = simulate(max_tx_gas / 2, paying_from_gas_coin(), checks)
            .unwrap_or_else(|e| panic!("{checks:?} should run rather than reject: {e}"));
        assert!(
            !result.effects.status().is_success(),
            "{checks:?}: paying out of a capped gas coin should fail during execution"
        );

        // A balance under the smallest budget a transaction may declare is
        // reported against the balance, not against a budget the caller never set.
        let Err(error) = simulate(min_gas_budget - 1, leaving_gas_coin_alone(), checks) else {
            panic!("{checks:?} should reject a balance below the minimum budget");
        };
        assert!(
            matches!(
                error,
                IotaError::UserInput {
                    error: UserInputError::GasBalanceTooLow { .. }
                }
            ),
            "unexpected error for {checks:?}: {error:?}"
        );
    }
}

#[tokio::test]
async fn test_dev_inspect_gas_price() {
    let (_, fullnode, _object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;

    let sender = Address::random();
    let recipient = Address::random();
    let amount = 500;
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.pay_iota(vec![recipient], vec![amount]).unwrap();
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);
    let Err(error) = dev_inspect(&fullnode, sender, kind.clone(), Some(1)) else {
        panic!("a gas price below the reference gas price should be rejected")
    };
    assert!(
        matches!(
            UserInputError::try_from(error.clone()).unwrap(),
            UserInputError::GasPriceUnderRGP { .. }
        ),
        "{}",
        error
    );
    let max_gas_price = fullnode
        .epoch_store_for_testing()
        .protocol_config()
        .max_gas_price();
    let Err(error) = dev_inspect(&fullnode, sender, kind, Some(max_gas_price + 1)) else {
        panic!("a gas price above the maximum should be rejected")
    };
    assert!(
        matches!(
            UserInputError::try_from(error.clone()).unwrap(),
            UserInputError::GasPriceTooHigh { .. }
        ),
        "{}",
        error
    );
}

fn check_coin_value(actual_value: &[u8], actual_type: &TypeTag, expected_value: u64) {
    assert_eq!(
        actual_type,
        &TypeTag::Struct(Box::new(StructTag::new_gas_coin()))
    );
    let actual_coin: GasCoin = bcs::from_bytes(actual_value).unwrap();
    assert_eq!(actual_coin.value(), expected_value);
}

#[tokio::test]
async fn test_dev_inspect_uses_unbound_object() {
    let sender = Address::random();
    let gas_object_id = ObjectId::random();
    let (_validator, fullnode, object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;

    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .move_call(
                object_basics.object_id,
                Identifier::from_static("object_basics"),
                Identifier::from_static("freeze"),
                vec![],
                vec![CallArg::ImmutableOrOwned(random_object_ref())],
            )
            .unwrap();
        builder.finish()
    };
    let kind = TransactionKind::new_programmable(pt);

    let result = dev_inspect(
        &fullnode,
        sender,
        kind,
        Some(fullnode.reference_gas_price_for_testing().unwrap()),
    );
    let Err(err) = result else { panic!() };
    assert!(matches!(
        err,
        IotaError::UserInput {
            error: UserInputError::ObjectNotFound { .. }
        }
    ));
}

#[tokio::test]
async fn test_dev_inspect_on_validator() {
    let sender = Address::random();
    let gas_object_id = ObjectId::random();
    let (validator, object_basics) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    // test normal call
    let result = call_dev_inspect(
        &validator,
        &sender,
        &object_basics.object_id,
        "object_basics",
        "create",
        vec![],
        vec![
            TestCallArg::Pure(bcs::to_bytes(&(16_u64)).unwrap()),
            TestCallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
    )
    .await;
    assert!(result.is_err())
}

/// A dev inspect may call private and `public(package)` Move functions, but not
/// such natives: they rely on their Move callers to check the arguments.
#[tokio::test]
async fn test_dev_inspect_rejects_non_public_natives() {
    let (_validator, fullnode, _object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;
    let sender = Address::random();

    let assert_rejected = |pt: ProgrammableTransaction, target: &str| {
        let result = dev_inspect(
            &fullnode,
            sender,
            TransactionKind::new_programmable(pt),
            None,
        )
        .unwrap_or_else(|e| panic!("{target}: {e}"));
        assert!(
            matches!(
                result.effects.status(),
                ExecutionStatus::Failure {
                    error: ExecutionError::NonEntryFunctionInvoked,
                    ..
                }
            ),
            "{target}: {:?}",
            result.effects.status()
        );
    };

    // An end index past the end of the string.
    assert_rejected(
        ProgrammableTransaction {
            inputs: vec![
                CallArg::pure(&b"A".to_vec()),
                CallArg::pure(&0_u64),
                CallArg::pure(&2_u64),
            ],
            commands: vec![Command::new_move_call(
                ObjectId::STD,
                Identifier::from_static("string"),
                Identifier::from_static("internal_sub_string"),
                vec![],
                vec![Argument::Input(0), Argument::Input(1), Argument::Input(2)],
            )],
        },
        "0x1::string::internal_sub_string",
    );

    // The visibility check comes before arguments are read, so no arguments are
    // needed to reach it.
    let mut natives = 0;
    for package in BuiltInFramework::iter_system_packages() {
        for module in package.modules() {
            for fdef in module.function_defs() {
                if !fdef.is_native()
                    || fdef.is_entry
                    || fdef.visibility == file_format::Visibility::Public
                {
                    continue;
                }
                let function = module.identifier_at(module.function_handle_at(fdef.function).name);
                assert_rejected(
                    ProgrammableTransaction {
                        inputs: vec![],
                        commands: vec![Command::new_move_call(
                            package.id,
                            Identifier::new(module.self_id().name().as_str()).unwrap(),
                            Identifier::new(function.as_str()).unwrap(),
                            vec![],
                            vec![],
                        )],
                    },
                    &format!("{}::{function}", module.self_id()),
                );
                natives += 1;
            }
        }
    }
    assert!(natives > 0, "the framework should have non-public natives");

    // The rule is limited to natives: a private Move function stays callable.
    let result = dev_inspect(
        &fullnode,
        sender,
        TransactionKind::new_programmable(ProgrammableTransaction {
            inputs: vec![CallArg::pure(&b'a')],
            commands: vec![Command::new_move_call(
                ObjectId::STD,
                Identifier::from_static("ascii"),
                Identifier::from_static("char_to_uppercase"),
                vec![],
                vec![Argument::Input(0)],
            )],
        }),
        None,
    )
    .unwrap();
    assert_eq!(result.effects.status(), &ExecutionStatus::Success);
}

#[tokio::test]
async fn test_dry_run_on_validator() {
    let (validator, _fullnode, transaction, _gas_object_id, _shared_object_id) =
        construct_shared_object_transaction_with_version(None).await;
    let response =
        validator.simulate_transaction(transaction.data().transaction().clone(), VmChecks::Enabled);
    assert!(response.is_err());
}

/// The computation limit of one transaction in the protocol of the test
/// authorities.
fn computation_limit() -> u64 {
    ProtocolConfig::get_for_max_version_UNSAFE().max_gas_computation_bucket()
}

/// An authority whose simulation gas limit has a balance of `burst_gas`.
async fn build_authority_with_simulation_burst_gas(burst_gas: u64) -> Arc<AuthorityState> {
    use iota_types::traffic_control::{PolicyConfig, SimulationGasLimitConfig};

    TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .with_policy_config(PolicyConfig {
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas,
            }),
            dry_run: false,
            ..Default::default()
        })
        .build()
        .await
}

/// How many reservations of simulation gas the client `last_octet` of
/// `10.0.0.0/24` holds at once, at most 8. Each reservation is the
/// computation limit of one transaction that the traffic controller has.
fn count_held_simulation_gas_reservations(state: &AuthorityState, last_octet: u8) -> usize {
    use std::net::{IpAddr, Ipv4Addr};

    let traffic_controller = state
        .traffic_controller
        .as_ref()
        .expect("the policy config is set");
    let client = traffic_controller
        .check(
            &Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, last_octet))),
            &None,
        )
        .expect("the traffic controller serves the client");
    let mut held = Vec::new();
    while held.len() < 8 {
        match client.reserve_simulation_gas() {
            Ok(reservation) => held.push(reservation.expect("the simulation gas limit is on")),
            Err(_) => break,
        }
    }
    held.len()
}

#[tokio::test]
async fn a_test_epoch_change_gives_the_simulation_gas_limit_the_new_computation_limit() {
    let state = build_authority_with_simulation_burst_gas(4 * computation_limit()).await;
    assert_eq!(count_held_simulation_gas_reservations(&state, 1), 4);

    let mut next_protocol_config = state.epoch_store_for_testing().protocol_config().clone();
    next_protocol_config.set_max_gas_computation_bucket_for_testing(
        2 * next_protocol_config.max_gas_computation_bucket(),
    );
    state
        .reconfigure_for_testing_with_protocol_config(next_protocol_config)
        .await;

    assert_eq!(count_held_simulation_gas_reservations(&state, 2), 2);
}

#[tokio::test]
async fn an_epoch_change_gives_the_simulation_gas_limit_the_new_computation_limit() {
    use iota_config::node::ExpensiveSafetyCheckConfig;

    use crate::global_state_hasher::GlobalStateHasher;

    let state = build_authority_with_simulation_burst_gas(4 * computation_limit()).await;
    assert_eq!(count_held_simulation_gas_reservations(&state, 1), 4);

    let epoch_store = state.epoch_store_for_testing().clone();
    // The epoch change checks that every transaction it executed is in a
    // checkpoint, so the genesis transactions are finalized first.
    let checkpoint_store = state.get_checkpoint_store();
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .expect("the builder inserted the genesis checkpoint");
    let genesis_transactions = checkpoint_store
        .get_checkpoint_contents(&genesis_checkpoint.contents_digest)
        .unwrap()
        .expect("the builder inserted the genesis checkpoint contents")
        .iter()
        .map(|digests| digests.transaction)
        .collect::<Vec<_>>();
    epoch_store
        .handle_finalized_checkpoint(genesis_checkpoint.data(), &genesis_transactions)
        .unwrap();
    let mut next_protocol_config = epoch_store.protocol_config().clone();
    next_protocol_config.set_max_gas_computation_bucket_for_testing(
        2 * next_protocol_config.max_gas_computation_bucket(),
    );
    let _next_protocol_config =
        ProtocolConfig::apply_overrides_for_testing(move |_, _| next_protocol_config.clone());
    let next_committee = Committee::new(
        epoch_store.epoch() + 1,
        epoch_store
            .committee()
            .voting_rights
            .iter()
            .cloned()
            .collect(),
    );
    let state_hasher = Arc::new(GlobalStateHasher::new_for_tests(
        state.get_global_state_hash_store().clone(),
    ));
    state
        .reconfigure(
            &epoch_store,
            SupportedProtocolVersions::SYSTEM_DEFAULT,
            next_committee,
            epoch_store
                .epoch_start_config()
                .new_at_next_epoch_for_testing(),
            state_hasher,
            // The state check needs the root state hash that the end of epoch
            // computes, and this epoch ends without checkpoints.
            &ExpensiveSafetyCheckConfig::new_disable_all(),
            0,
            0,
        )
        .await
        .expect("the epoch changes");

    assert_eq!(count_held_simulation_gas_reservations(&state, 2), 2);
}

/// The simulation `burst-gas` in force that the admin API reports.
fn simulation_burst_gas_in_force(state: &AuthorityState) -> Option<u64> {
    state
        .traffic_controller
        .as_ref()
        .expect("the policy config is set")
        .get_current_state()
        .simulation_burst_gas
}

/// A node whose `burst-gas` is below the computation limit of one
/// transaction starts, and uses the limit as `burst-gas`.
#[tokio::test]
async fn a_burst_below_the_computation_limit_is_raised_to_it_at_start() {
    let state = build_authority_with_simulation_burst_gas(computation_limit() - 1).await;
    assert_eq!(
        simulation_burst_gas_in_force(&state),
        Some(computation_limit())
    );
    assert_eq!(count_held_simulation_gas_reservations(&state, 1), 1);
}

#[tokio::test]
async fn a_burst_equal_to_the_computation_limit_is_kept_at_start() {
    let state = build_authority_with_simulation_burst_gas(computation_limit()).await;
    assert_eq!(
        simulation_burst_gas_in_force(&state),
        Some(computation_limit())
    );
    assert_eq!(count_held_simulation_gas_reservations(&state, 1), 1);
}

/// An epoch change that raises the computation limit above `burst-gas`
/// raises the `burst-gas` in force to it. A later epoch change that lowers
/// the limit again brings the configured `burst-gas` back.
#[tokio::test]
async fn an_epoch_change_above_burst_gas_raises_the_burst_gas_in_force() {
    let state = build_authority_with_simulation_burst_gas(2 * computation_limit()).await;
    let mut next_protocol_config = state.epoch_store_for_testing().protocol_config().clone();
    next_protocol_config.set_max_gas_computation_bucket_for_testing(3 * computation_limit());
    state
        .reconfigure_for_testing_with_protocol_config(next_protocol_config.clone())
        .await;
    assert_eq!(
        simulation_burst_gas_in_force(&state),
        Some(3 * computation_limit())
    );
    assert_eq!(count_held_simulation_gas_reservations(&state, 1), 1);

    next_protocol_config.set_max_gas_computation_bucket_for_testing(computation_limit());
    state
        .reconfigure_for_testing_with_protocol_config(next_protocol_config)
        .await;
    assert_eq!(
        simulation_burst_gas_in_force(&state),
        Some(2 * computation_limit())
    );
    assert_eq!(count_held_simulation_gas_reservations(&state, 2), 2);
}

/// A validator serves no simulations, so its admin API refuses the
/// simulation gas settings, and applies nothing of such a request. Its other
/// settings stay open to change.
#[tokio::test]
async fn the_admin_api_of_a_validator_refuses_the_simulation_gas_settings() {
    use iota_types::traffic_control::{PolicyConfig, TrafficControlReconfigParams};

    let state = TestAuthorityBuilder::new()
        .with_policy_config(PolicyConfig {
            dry_run: false,
            ..Default::default()
        })
        .build()
        .await;
    assert!(state.config.is_validator());
    // The first request is one that a fullnode accepts: it turns the limit on.
    for params in [
        TrafficControlReconfigParams {
            simulation_gas_per_sec: Some(1),
            simulation_burst_gas: Some(computation_limit()),
            dry_run: Some(true),
            ..Default::default()
        },
        TrafficControlReconfigParams {
            simulation_burst_gas: Some(computation_limit()),
            ..Default::default()
        },
        TrafficControlReconfigParams {
            simulation_gas_per_sec: Some(1),
            ..Default::default()
        },
    ] {
        let err = state
            .reconfigure_traffic_control(params)
            .await
            .expect_err("a validator serves no simulations");
        assert!(
            matches!(err, IotaError::InvalidAdminRequest(ref message) if message.contains("validators serve no simulations")),
            "{err:?}"
        );
    }
    let current = state
        .traffic_controller
        .as_ref()
        .expect("the policy config is set")
        .get_current_state();
    assert_eq!(current.simulation_gas_per_sec, None);
    assert_eq!(current.simulation_burst_gas, None);
    assert_eq!(current.dry_run, Some(false));

    let current = state
        .reconfigure_traffic_control(TrafficControlReconfigParams {
            dry_run: Some(true),
            ..Default::default()
        })
        .await
        .expect("a validator takes its other settings");
    assert_eq!(current.dry_run, Some(true));
}

// Tests using a dynamic field that is newer than the parent in dev inspect/dry
// run results in not being able to access the dynamic field object
#[tokio::test]
async fn test_dry_run_dev_inspect_dynamic_field_too_new() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (validator, fullnode) = init_state_validator_with_fullnode().await;
    let (validator, object_basics) = publish_object_basics(validator).await;
    let (fullnode, _object_basics) = publish_object_basics(fullnode).await;
    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
    let gas_object_ref = gas_object.object_ref();
    validator.insert_genesis_object(gas_object.clone());
    fullnode.insert_genesis_object(gas_object);
    // create the parent
    let effects = call_move_(
        &validator,
        Some(&fullnode),
        &gas_object_id,
        &sender,
        &sender_key,
        &object_basics.object_id,
        "object_basics",
        "create",
        vec![],
        vec![
            TestCallArg::Pure(bcs::to_bytes(&(16_u64)).unwrap()),
            TestCallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        false,
    )
    .await
    .unwrap();
    assert_eq!(effects.status(), &ExecutionStatus::Success);
    assert_eq!(effects.created().len(), 1);
    let parent = *effects.created()[0].reference();

    // create the child
    let effects = call_move_(
        &validator,
        Some(&fullnode),
        &gas_object_id,
        &sender,
        &sender_key,
        &object_basics.object_id,
        "object_basics",
        "create",
        vec![],
        vec![
            TestCallArg::Pure(bcs::to_bytes(&(32_u64)).unwrap()),
            TestCallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        false,
    )
    .await
    .unwrap();
    assert_eq!(effects.status(), &ExecutionStatus::Success);
    assert_eq!(effects.created().len(), 1);
    let child = *effects.created()[0].reference();

    // add/wrap the child
    let effects = call_move_(
        &validator,
        Some(&fullnode),
        &gas_object_id,
        &sender,
        &sender_key,
        &object_basics.object_id,
        "object_basics",
        "add_field",
        vec![],
        vec![
            TestCallArg::Object(parent.object_id),
            TestCallArg::Object(child.object_id),
        ],
        false,
    )
    .await
    .unwrap();
    assert_eq!(effects.status(), &ExecutionStatus::Success);
    assert_eq!(effects.created().len(), 1);

    // make sure the parent was updated
    let new_parent = fullnode.get_object(&parent.object_id).unwrap();
    assert!(parent.version < new_parent.version());

    // no child to delete since we are using the old version of the parent
    let pt = ProgrammableTransaction {
        inputs: vec![CallArg::ImmutableOrOwned(parent)],
        commands: vec![Command::new_move_call(
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("remove_field"),
            vec![],
            vec![Argument::Input(0)],
        )],
    };
    let kind = TransactionKind::new_programmable(pt.clone());
    let rgp = fullnode.reference_gas_price_for_testing().unwrap();
    // dev inspect
    let result = dev_inspect(&fullnode, sender, kind, Some(rgp)).unwrap();
    assert_eq!(result.effects.deleted().len(), 0);
    // dry run
    let rgp = fullnode.reference_gas_price_for_testing().unwrap();
    let tx = Transaction::new_programmable(
        sender,
        vec![gas_object_ref],
        pt,
        rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
        rgp,
    );
    let result = fullnode
        .simulate_transaction(tx, VmChecks::Enabled)
        .unwrap();
    assert_eq!(result.effects.deleted().len(), 0);
    assert_eq!(execution_error_source(&result), Some("VMError with status ABORTED with sub status 1 at location Module ModuleId { address: 0000000000000000000000000000000000000000000000000000000000000002, name: Identifier(\"dynamic_field\") } at code offset 0 in function definition 13".to_string()));

    // dry run against the current parent: the field object is loaded at
    // runtime and removed, so it must appear in the returned input objects at
    // its pre-state version even though it is not a declared input
    let field = *effects.created()[0].reference();
    let pt = ProgrammableTransaction {
        inputs: vec![CallArg::ImmutableOrOwned(new_parent.object_ref())],
        commands: vec![Command::new_move_call(
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("remove_field"),
            vec![],
            vec![Argument::Input(0)],
        )],
    };
    let tx = Transaction::new_programmable(
        sender,
        vec![gas_object_ref],
        pt,
        rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
        rgp,
    );
    let result = fullnode
        .simulate_transaction(tx, VmChecks::Enabled)
        .unwrap();
    assert_eq!(result.effects.status(), &ExecutionStatus::Success);
    let field_input = result
        .input_objects
        .get(&field.object_id)
        .expect("runtime-loaded field object should be in the input objects");
    assert_eq!(field_input.version(), field.version);
}

/// A gas payment that names an object which is not a gas coin is rejected, in
/// either check mode.
#[tokio::test]
async fn test_simulate_rejects_a_gas_payment_that_is_not_a_gas_coin() {
    let sender = Address::random();
    let recipient = Address::random();
    let (_validator, fullnode, _object_basics, gas, extra) =
        simulation_fixture(sender, |package| {
            vec![object_basics_object(package, Owner::Address(sender))]
        })
        .await;
    let not_a_coin = &extra[0];

    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.pay_iota(vec![recipient], vec![500]).unwrap();
        builder.finish()
    };

    for (checks, result) in
        simulate_under_both_checks(&fullnode, sender, vec![gas, not_a_coin.object_ref()], &pt)
    {
        let Err(error) = result else {
            panic!("{checks:?} should reject a gas payment that is not a gas coin");
        };
        assert!(
            matches!(
                error,
                IotaError::UserInput {
                    error: UserInputError::InvalidGasObject { object_id }
                } if object_id == not_a_coin.id()
            ),
            "unexpected error for {checks:?}: {error:?}"
        );
    }
}

/// Simulates `pt` under both [`VmChecks`], returning what each produced.
///
/// The input checks a simulation shares with a signing validator must reject
/// the same transaction either way, so a test asserting one of them asserts it
/// over this.
fn simulate_under_both_checks(
    fullnode: &Arc<AuthorityState>,
    sender: Address,
    gas: Vec<ObjectReference>,
    pt: &ProgrammableTransaction,
) -> Vec<(VmChecks, IotaResult<SimulateTransactionResult>)> {
    [VmChecks::Enabled, VmChecks::Disabled]
        .into_iter()
        .map(|checks| {
            let transaction = Transaction::V1(TransactionV1 {
                kind: TransactionKind::new_programmable(pt.clone()),
                sender,
                gas_payment: GasPayment {
                    objects: gas.clone(),
                    owner: sender,
                    price: 0,
                    budget: 0,
                },
                expiration: TransactionExpiration::None,
            });
            (checks, fullnode.simulate_transaction(transaction, checks))
        })
        .collect()
}

/// A labeled test case: `expected` describes what the test wants from running
/// `input` through the check under test.
struct Case<T, F> {
    label: &'static str,
    input: T,
    expected: F,
}

/// A command that touches none of the object inputs, so a test can assert on
/// what the input checks make of those inputs rather than on what running them
/// would do. The two pure arguments are the last two inputs.
fn create_object_command(package: ObjectId, first_pure_input: u16) -> Command {
    Command::new_move_call(
        package,
        Identifier::from_static("object_basics"),
        Identifier::from_static("create"),
        vec![],
        vec![
            Argument::Input(first_pure_input),
            Argument::Input(first_pure_input + 1),
        ],
    )
}

/// An `object_basics::Object` with `id` as its own id and the given owner,
/// ready to insert as a genesis object.
fn object_basics_object_with_id(package: ObjectId, id: ObjectId, owner: Owner) -> Object {
    Object::new_move(
        MoveStruct::new(
            StructTag::new(
                Address::from(package),
                Identifier::from_static("object_basics"),
                Identifier::from_static("Object"),
                vec![],
            )
            .into(),
            OBJECT_START_VERSION,
            // A Move object's contents lead with its own id.
            bcs::to_bytes(&(id, 7u64)).unwrap(),
        )
        .unwrap(),
        owner,
        TransactionDigest::GENESIS_MARKER,
    )
}

/// An `object_basics::Object` with the given owner, ready to insert as a
/// genesis object.
fn object_basics_object(package: ObjectId, owner: Owner) -> Object {
    object_basics_object_with_id(package, ObjectId::random(), owner)
}

/// Sets up a validator and a fullnode with `object_basics` published and a gas
/// coin that covers any budget, plus whatever extra objects the caller needs
/// on both nodes.
async fn simulation_fixture(
    sender: Address,
    extra_objects: impl Fn(ObjectId) -> Vec<Object>,
) -> (
    Arc<AuthorityState>,
    Arc<AuthorityState>,
    ObjectId,
    ObjectReference,
    Vec<Object>,
) {
    let (validator, fullnode, object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;
    let max_tx_gas = validator
        .epoch_store_for_testing()
        .protocol_config()
        .max_tx_gas();
    let gas_coin = Object::new_gas_with_balance_and_owner_for_testing(max_tx_gas * 4, sender);
    let extra = extra_objects(object_basics.object_id);

    for object in std::iter::once(gas_coin.clone()).chain(extra.iter().cloned()) {
        validator.insert_genesis_object(object.clone());
        fullnode.insert_genesis_object(object);
    }

    (
        validator,
        fullnode,
        object_basics.object_id,
        gas_coin.object_ref(),
        extra,
    )
}

/// A package named as an owned object is rejected by both check modes: the
/// engine has no way to treat a package as a Move value.
#[tokio::test]
async fn test_simulate_rejects_a_package_used_as_an_object() {
    let sender = Address::random();
    let (_validator, fullnode, object_basics, gas, _) =
        simulation_fixture(sender, |_| vec![]).await;
    let package = fullnode.get_object(&object_basics).unwrap();

    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::ImmutableOrOwned(package.object_ref()),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 1)],
    };

    for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas], &pt) {
        let Err(error) = result else {
            panic!("{checks:?} should reject a package used as an object");
        };
        assert!(
            matches!(
                error,
                IotaError::UserInput {
                    error: UserInputError::MovePackageAsObject { object_id }
                } if object_id == object_basics
            ),
            "unexpected error for {checks:?}: {error:?}"
        );
    }
}

/// A system transaction is rejected by both check modes.
#[tokio::test]
async fn test_simulate_rejects_a_system_transaction() {
    let sender = Address::random();
    let (_validator, fullnode, _object_basics, gas, _) =
        simulation_fixture(sender, |_| vec![]).await;

    let transaction = Transaction::V1(TransactionV1 {
        kind: TransactionKind::EndOfEpoch(vec![]),
        sender,
        gas_payment: GasPayment {
            objects: vec![gas],
            owner: sender,
            price: 0,
            budget: 0,
        },
        expiration: TransactionExpiration::None,
    });

    for checks in [VmChecks::Enabled, VmChecks::Disabled] {
        let Err(error) = fullnode.simulate_transaction(transaction.clone(), checks) else {
            panic!("{checks:?} should reject a system transaction");
        };
        assert!(
            matches!(error, IotaError::UnsupportedFeature { .. }),
            "unexpected error for {checks:?}: {error:?}"
        );
    }
}

/// A claim of a new Ed25519 key, and the address the key derives.
fn ed25519_claim() -> (iota_sdk_types::SmartAccountClaim, Address) {
    let (sender, private_key): (Address, AccountPrivateKey) = get_key_pair();
    let claim = iota_sdk_types::SmartAccountClaim::new(
        &iota_sdk_types::crypto::PublicKey::Ed25519(private_key.public_key()),
    );
    (claim, sender)
}

/// A `ClaimAccount` of `claim` sent from `sender`, with the gas it declares.
fn claim_account_transaction(
    claim: &iota_sdk_types::SmartAccountClaim,
    sender: Address,
    gas: ObjectReference,
    gas_price: u64,
    gas_budget: u64,
) -> Transaction {
    Transaction::V1(TransactionV1 {
        kind: TransactionKind::new_claim_account(
            iota_sdk_types::ClaimAccountTransaction::new_smart_account(claim.clone()),
        ),
        sender,
        gas_payment: GasPayment {
            objects: vec![gas],
            owner: sender,
            price: gas_price,
            budget: gas_budget,
        },
        expiration: TransactionExpiration::None,
    })
}

/// Simulates a `ClaimAccount` of `claim` on `fullnode`, paid with a new gas
/// coin that holds `gas_balance`. A zero gas price or gas budget is left for
/// the simulation to fill in.
fn simulate_claim_account(
    fullnode: &Arc<AuthorityState>,
    claim: &iota_sdk_types::SmartAccountClaim,
    sender: Address,
    gas_balance: u64,
    gas_price: u64,
    gas_budget: u64,
    checks: VmChecks,
) -> IotaResult<SimulateTransactionResult> {
    let gas_object = Object::new_gas_with_balance_and_owner_for_testing(gas_balance, sender);
    let gas_object_ref = gas_object.object_ref();
    fullnode.insert_genesis_object(gas_object);

    fullnode.simulate_transaction(
        claim_account_transaction(claim, sender, gas_object_ref, gas_price, gas_budget),
        checks,
    )
}

/// A dry run holds a `ClaimAccount` to the minimum gas budget that signing
/// requires of it, at the gas price the claim declares. A dev inspect accepts a
/// declared budget below that minimum. Both fill in an unset budget no lower
/// than it.
#[tokio::test]
async fn test_simulate_bounds_a_claim_account_gas_budget_as_signing_does() {
    use iota_types::transaction::claim_account_min_gas_budget;

    let (claim, sender) = ed25519_claim();
    let (_validator, fullnode, _object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;
    let epoch_store = fullnode.epoch_store_for_testing();
    let reference_gas_price = epoch_store.reference_gas_price();
    let min_budget_at = |gas_price: u64| {
        claim_account_min_gas_budget(
            epoch_store.protocol_config(),
            gas_price,
            claim.public_key_raw_bytes.len() as u64,
        )
    };
    let min_budget = min_budget_at(reference_gas_price);
    let simulate = |gas_balance: u64, gas_price: u64, gas_budget: u64, checks| {
        simulate_claim_account(
            &fullnode,
            &claim,
            sender,
            gas_balance,
            gas_price,
            gas_budget,
            checks,
        )
    };

    // A budget below the minimum is rejected, as signing rejects it, even
    // though the coin covers it.
    let Err(error) = simulate(min_budget, 0, min_budget - 1, VmChecks::Enabled) else {
        panic!("a dry run should reject a claim budget below the minimum");
    };
    assert!(
        matches!(
            error,
            IotaError::UserInput {
                error: UserInputError::GasBudgetTooLow { gas_budget, min_budget: reported }
            } if gas_budget == min_budget - 1 && reported == min_budget
        ),
        "unexpected error: {error:?}"
    );

    // The minimum is the one at the gas price the claim declares: a budget
    // that is enough at the reference gas price is not at twice that price.
    let declared_gas_price = 2 * reference_gas_price;
    let min_budget_at_declared_price = min_budget_at(declared_gas_price);
    assert!(min_budget_at_declared_price > min_budget);
    let Err(error) = simulate(
        min_budget_at_declared_price,
        declared_gas_price,
        min_budget,
        VmChecks::Enabled,
    ) else {
        panic!("a dry run should reject a claim budget below the minimum at its gas price");
    };
    assert!(
        matches!(
            error,
            IotaError::UserInput {
                error: UserInputError::GasBudgetTooLow { min_budget: reported, .. }
            } if reported == min_budget_at_declared_price
        ),
        "unexpected error: {error:?}"
    );

    // An unset budget is filled in no lower than the minimum under both check
    // modes, so a coin that holds less is reported against its balance, not
    // against a budget the caller never set.
    for checks in [VmChecks::Enabled, VmChecks::Disabled] {
        let Err(error) = simulate(min_budget - 1, 0, 0, checks) else {
            panic!("{checks:?} should reject a balance below the minimum claim budget");
        };
        assert!(
            matches!(
                error,
                IotaError::UserInput {
                    error: UserInputError::GasBalanceTooLow { gas_balance, needed_gas_amount }
                } if gas_balance == u128::from(min_budget - 1)
                    && needed_gas_amount == u128::from(min_budget)
            ),
            "unexpected error for {checks:?}: {error:?}"
        );
    }

    // A dev inspect lets the declared budget the dry run rejected through,
    // unchanged. The run stops at the next gas check instead, which a coin
    // holding less than that budget fails.
    let Err(error) = simulate(min_budget - 2, 0, min_budget - 1, VmChecks::Disabled) else {
        panic!("a dev inspect should reject a balance below the budget");
    };
    assert!(
        matches!(
            error,
            IotaError::UserInput {
                error: UserInputError::GasBalanceTooLow { gas_balance, needed_gas_amount }
            } if gas_balance == u128::from(min_budget - 2)
                && needed_gas_amount == u128::from(min_budget - 1)
        ),
        "unexpected error: {error:?}"
    );
}

/// Of the rules a simulation can relax, only the one that leaves the gas
/// budget unbounded takes the minimum gas budget of a `ClaimAccount` out of
/// the input checks.
#[test]
fn test_claim_account_gas_budget_is_checked_unless_the_budget_is_unbounded() {
    use iota_transaction_checks::{VerifierLimitsSource, check_transaction_input};
    use iota_types::{
        metrics::BytecodeVerifierMetrics,
        transaction::{
            InputObjects, ObjectReadResult, ReceivingObjects, claim_account_min_gas_budget,
        },
        transaction_executor::InputCheckRules,
    };

    let config = ProtocolConfig::get_for_version(ProtocolVersion::MAX, Chain::Unknown);
    let (claim, sender) = ed25519_claim();
    let gas_price = 1_000;
    let min_budget =
        claim_account_min_gas_budget(&config, gas_price, claim.public_key_raw_bytes.len() as u64);
    let metrics = Arc::new(BytecodeVerifierMetrics::new(
        &prometheus_filtered::Registry::default(),
    ));
    let check = |gas_budget: u64, input_checks: InputCheckRules| {
        let gas_object = Object::new_gas_with_balance_and_owner_for_testing(min_budget, sender);
        check_transaction_input(
            &config,
            gas_price,
            &claim_account_transaction(
                &claim,
                sender,
                gas_object.object_ref(),
                gas_price,
                gas_budget,
            ),
            InputObjects::new(vec![ObjectReadResult::new_from_gas_object(&gas_object)]),
            &ReceivingObjects::from(vec![]),
            &metrics,
            VerifierLimitsSource::ProtocolConfig,
            0,
            false,
            input_checks,
        )
        .map(|_| ())
    };
    let is_below_the_minimum = |result: &IotaResult<()>| {
        matches!(
            result,
            Err(IotaError::UserInput {
                error: UserInputError::GasBudgetTooLow { min_budget: reported, .. }
            }) if *reported == min_budget
        )
    };

    check(min_budget, InputCheckRules::STRICT).expect("exactly the minimum must pass");
    let result = check(min_budget - 1, InputCheckRules::STRICT);
    assert!(is_below_the_minimum(&result), "{result:?}");

    // Every relaxation but the unbounded budget still applies the minimum.
    let result = check(
        min_budget - 1,
        InputCheckRules {
            unbounded_gas_budget: false,
            ..InputCheckRules::RELAXED_UNSAFE
        },
    );
    assert!(is_below_the_minimum(&result), "{result:?}");

    // The unbounded budget alone drops it.
    check(
        min_budget - 1,
        InputCheckRules {
            unbounded_gas_budget: true,
            ..InputCheckRules::STRICT
        },
    )
    .expect("an unbounded budget may be below the minimum");
}

/// With the execution of a `ClaimAccount` in place, a dry run runs a claim
/// whose gas budget is exactly the minimum, and a dev inspect runs one whose
/// gas budget is below it.
#[tokio::test]
async fn test_simulate_runs_a_claim_account_at_and_below_its_minimum_gas_budget() {
    use iota_types::transaction::claim_account_min_gas_budget;

    let (claim, sender) = ed25519_claim();
    let (_validator, fullnode, _object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;
    let epoch_store = fullnode.epoch_store_for_testing();
    let min_budget = claim_account_min_gas_budget(
        epoch_store.protocol_config(),
        epoch_store.reference_gas_price(),
        claim.public_key_raw_bytes.len() as u64,
    );

    let result = simulate_claim_account(
        &fullnode,
        &claim,
        sender,
        min_budget,
        0,
        min_budget,
        VmChecks::Enabled,
    )
    .unwrap_or_else(|e| panic!("a dry run should accept a claim budget at the minimum: {e}"));
    assert!(
        result.effects.status().is_success(),
        "{:?}",
        result.effects.status()
    );

    let result = simulate_claim_account(
        &fullnode,
        &claim,
        sender,
        min_budget,
        0,
        min_budget - 1,
        VmChecks::Disabled,
    )
    .unwrap_or_else(|e| {
        panic!("a dev inspect should accept a claim budget below the minimum: {e}")
    });
    assert!(
        result.effects.status().is_success(),
        "{:?}",
        result.effects.status()
    );
}

/// A child object named as an owned input is rejected by both check modes: it
/// has to be reached through its parent, not passed directly.
#[tokio::test]
async fn test_simulate_rejects_a_child_object_used_as_owned() {
    let sender = Address::random();
    let parent_id = ObjectId::random();
    let (_validator, fullnode, object_basics, gas, extra) = simulation_fixture(sender, |package| {
        vec![object_basics_object(package, Owner::Object(parent_id))]
    })
    .await;
    let child = &extra[0];

    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::ImmutableOrOwned(child.object_ref()),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 1)],
    };

    for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas], &pt) {
        let Err(error) = result else {
            panic!("{checks:?} should reject a child object used as an owned input");
        };
        assert!(
            matches!(
                error,
                IotaError::UserInput {
                    error: UserInputError::InvalidChildObjectArgument { child_id, parent_id: p }
                } if child_id == child.id() && p == parent_id
            ),
            "unexpected error for {checks:?}: {error:?}"
        );
    }
}

/// A shared object input whose declared initial version does not match the
/// object's real initial version is rejected by a dry run, and runs in a dev
/// inspect.
#[tokio::test]
async fn test_dev_inspect_accepts_a_shared_object_with_a_wrong_initial_version() {
    let sender = Address::random();
    let (_validator, fullnode, object_basics, gas, _) =
        simulation_fixture(sender, |_| vec![]).await;

    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::Shared(SharedObjectReference::new(
                ObjectId::CLOCK,
                Version::from(2),
                false,
            )),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 1)],
    };

    for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas], &pt) {
        if checks.enabled() {
            assert!(
                matches!(
                    result,
                    Err(IotaError::UserInput {
                        error: UserInputError::SharedObjectStartingVersionMismatch
                    })
                ),
                "unexpected result for {checks:?}: {:?}",
                result.as_ref().err()
            );
        } else {
            let result = result.unwrap_or_else(|error| panic!("{checks:?}: {error:?}"));
            assert_eq!(result.effects.status(), &ExecutionStatus::Success);
        }
    }
}

/// A mutable `Clock` input is rejected in a dev inspect even when its declared
/// initial version is wrong, which a dev inspect does not check on its own.
#[tokio::test]
async fn test_simulate_rejects_a_mutable_clock_with_a_wrong_initial_version() {
    let sender = Address::random();
    let (_validator, fullnode, object_basics, gas, _) =
        simulation_fixture(sender, |_| vec![]).await;

    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::Shared(SharedObjectReference::new(
                ObjectId::CLOCK,
                Version::from(2),
                true,
            )),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 1)],
    };

    for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas], &pt) {
        let error = match result {
            Err(IotaError::UserInput { error }) => error,
            Err(error) => panic!("unexpected error for {checks:?}: {error:?}"),
            Ok(_) => panic!("{checks:?} should reject a mutable Clock"),
        };
        if checks.enabled() {
            assert!(
                matches!(error, UserInputError::SharedObjectStartingVersionMismatch),
                "unexpected error for {checks:?}: {error:?}"
            );
        } else {
            assert!(
                matches!(
                    error,
                    UserInputError::ImmutableParameterExpected { object_id } if object_id == ObjectId::CLOCK
                ),
                "unexpected error for {checks:?}: {error:?}"
            );
        }
    }
}

/// A shared object named as an owned input is rejected by a dry run. A dev
/// inspect runs it as the shared object it is: it can be mutated, and stays
/// shared.
#[tokio::test]
async fn test_dev_inspect_accepts_a_shared_object_used_as_owned() {
    let sender = Address::random();
    let (_validator, fullnode, object_basics, gas, extra) = simulation_fixture(sender, |package| {
        vec![object_basics_object(
            package,
            Owner::Shared(OBJECT_START_VERSION),
        )]
    })
    .await;
    let shared = &extra[0];

    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::ImmutableOrOwned(shared.object_ref()),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
        ],
        commands: vec![Command::new_move_call(
            object_basics,
            Identifier::from_static("object_basics"),
            Identifier::from_static("set_value"),
            vec![],
            vec![Argument::Input(0), Argument::Input(1)],
        )],
    };

    for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas], &pt) {
        if checks.enabled() {
            assert!(
                matches!(
                    result,
                    Err(IotaError::UserInput {
                        error: UserInputError::NotSharedObject
                    })
                ),
                "unexpected result for {checks:?}: {:?}",
                result.as_ref().err()
            );
        } else {
            let result = result.unwrap_or_else(|error| panic!("{checks:?}: {error:?}"));
            assert_eq!(result.effects.status(), &ExecutionStatus::Success);
            let mutated = result
                .effects
                .mutated()
                .into_iter()
                .find(|mutated| mutated.reference().object_id == shared.id())
                .expect("the shared object should be mutated");
            assert_eq!(mutated.owner(), &Owner::Shared(OBJECT_START_VERSION));
        }
    }
}

/// An address-owned object named as a shared input is rejected by both check
/// modes.
#[tokio::test]
async fn test_simulate_rejects_an_owned_object_used_as_shared() {
    let sender = Address::random();
    let (_validator, fullnode, object_basics, gas, extra) = simulation_fixture(sender, |package| {
        vec![object_basics_object(package, Owner::Address(sender))]
    })
    .await;
    let owned = &extra[0];

    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::Shared(SharedObjectReference::new(
                owned.id(),
                OBJECT_START_VERSION,
                true,
            )),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 1)],
    };

    for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas], &pt) {
        assert!(
            matches!(
                result,
                Err(IotaError::UserInput {
                    error: UserInputError::NotSharedObject
                })
            ),
            "unexpected result for {checks:?}: {:?}",
            result.as_ref().err()
        );
    }
}

/// A gas payment that lists the same coin twice is rejected by both check
/// modes.
#[tokio::test]
async fn test_simulate_rejects_a_gas_coin_listed_twice() {
    let sender = Address::random();
    let (_validator, fullnode, object_basics, gas, _) =
        simulation_fixture(sender, |_| vec![]).await;

    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 0)],
    };

    for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas, gas], &pt) {
        let Err(error) = result else {
            panic!("{checks:?} should reject a gas coin listed twice");
        };
        assert!(
            matches!(
                error,
                IotaError::UserInput {
                    error: UserInputError::MutableObjectUsedMoreThanOnce { object_id }
                } if object_id == gas.object_id
            ),
            "unexpected error for {checks:?}: {error:?}"
        );
    }
}

type SystemObjectCase = Case<CallArg, fn(&UserInputError) -> bool>;

/// Clock and the Randomness state taken mutably, and the AuthenticatorState
/// taken at all, are rejected by both check modes. Naming one as an owned
/// input is rejected too: `InputCheckRules::shared_object_as_owned_input` does
/// not cover these objects.
#[tokio::test]
async fn test_simulate_rejects_a_system_object_misuse() {
    let sender = Address::random();
    let (_validator, fullnode, object_basics, gas, extra) = simulation_fixture(sender, |package| {
        // No test genesis creates the authenticator state object; insert a shared
        // object under its id instead, since the check matches on the id first.
        vec![object_basics_object_with_id(
            package,
            ObjectId::AUTHENTICATOR_STATE,
            Owner::Shared(Version::INITIAL_SHARED_VERSION),
        )]
    })
    .await;
    let random_initial_version =
        get_randomness_state_obj_initial_shared_version(fullnode.get_object_store()).unwrap();
    let authenticator_state = extra[0].object_ref();
    let clock = fullnode.get_object(&ObjectId::CLOCK).unwrap().object_ref();
    let randomness_state = fullnode
        .get_object(&ObjectId::RANDOMNESS_STATE)
        .unwrap()
        .object_ref();

    let cases: [SystemObjectCase; 6] = [
        Case {
            label: "Clock taken mutably",
            input: CallArg::CLOCK_MUTABLE,
            expected: |error| {
                matches!(
                    error,
                    UserInputError::ImmutableParameterExpected { object_id } if *object_id == ObjectId::CLOCK
                )
            },
        },
        Case {
            label: "the Randomness state taken mutably",
            input: CallArg::Shared(SharedObjectReference::new(
                ObjectId::RANDOMNESS_STATE,
                random_initial_version,
                true,
            )),
            expected: |error| {
                matches!(
                    error,
                    UserInputError::ImmutableParameterExpected { object_id } if *object_id == ObjectId::RANDOMNESS_STATE
                )
            },
        },
        Case {
            label: "the AuthenticatorState taken as an input",
            input: CallArg::Shared(SharedObjectReference::new(
                ObjectId::AUTHENTICATOR_STATE,
                Version::INITIAL_SHARED_VERSION,
                false,
            )),
            expected: |error| {
                matches!(
                    error,
                    UserInputError::InaccessibleSystemObject { object_id } if *object_id == ObjectId::AUTHENTICATOR_STATE
                )
            },
        },
        Case {
            label: "the Clock named as an owned input",
            input: CallArg::ImmutableOrOwned(clock),
            expected: |error| matches!(error, UserInputError::NotSharedObject),
        },
        Case {
            label: "the Randomness state named as an owned input",
            input: CallArg::ImmutableOrOwned(randomness_state),
            expected: |error| matches!(error, UserInputError::NotSharedObject),
        },
        Case {
            label: "the AuthenticatorState named as an owned input",
            input: CallArg::ImmutableOrOwned(authenticator_state),
            expected: |error| matches!(error, UserInputError::NotSharedObject),
        },
    ];

    for case in cases {
        let pt = ProgrammableTransaction {
            inputs: vec![
                case.input,
                CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
                CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
            ],
            commands: vec![create_object_command(object_basics, 1)],
        };

        for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas], &pt) {
            let Err(error) = result else {
                panic!("{checks:?} should reject {}", case.label);
            };
            let error = UserInputError::try_from(error).unwrap();
            assert!(
                (case.expected)(&error),
                "unexpected error for {checks:?}, {}: {error:?}",
                case.label
            );
        }
    }
}

/// A mismatched input object digest is rejected by a dry run and accepted by a
/// dev inspect.
///
/// The digest is an optimistic-concurrency token for submission, which a dev
/// inspect does not do, and nothing in execution reads it — the object is
/// loaded by id and version either way.
#[tokio::test]
async fn test_simulate_input_object_digest_is_checked_only_with_checks_enabled() {
    let sender = Address::random();
    let (_validator, fullnode, object_basics, gas, extra) = simulation_fixture(sender, |package| {
        vec![object_basics_object(package, Owner::Address(sender))]
    })
    .await;
    let owned = &extra[0];
    let object_ref = owned.object_ref();
    let wrong_digest = ObjectReference::new(
        object_ref.object_id,
        object_ref.version,
        ObjectDigest::new([9; 32]),
    );

    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::ImmutableOrOwned(wrong_digest),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 1)],
    };

    for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas], &pt) {
        match checks {
            VmChecks::Enabled => {
                let Err(error) = result else {
                    panic!("a dry run should reject a mismatched input object digest");
                };
                assert!(
                    matches!(
                        error,
                        IotaError::UserInput {
                            error: UserInputError::InvalidObjectDigest { object_id, .. }
                        } if object_id == owned.id()
                    ),
                    "unexpected error for {checks:?}: {error:?}"
                );
            }
            VmChecks::Disabled => {
                let result =
                    result.expect("a dev inspect should accept a mismatched input object digest");
                assert_eq!(result.effects.status(), &ExecutionStatus::Success);
            }
        }
    }
}

/// An owned input object whose owner is not the sender is rejected by a dry
/// run and accepted by a dev inspect.
#[tokio::test]
async fn test_simulate_input_object_owner_is_checked_only_with_checks_enabled() {
    let sender = Address::random();
    let (_validator, fullnode, object_basics, gas, extra) = simulation_fixture(sender, |package| {
        vec![object_basics_object(
            package,
            Owner::Address(Address::random()),
        )]
    })
    .await;
    let owned = &extra[0];

    let pt = ProgrammableTransaction {
        inputs: vec![
            CallArg::ImmutableOrOwned(owned.object_ref()),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 1)],
    };

    for (checks, result) in simulate_under_both_checks(&fullnode, sender, vec![gas], &pt) {
        match checks {
            VmChecks::Enabled => {
                let Err(error) = result else {
                    panic!("a dry run should reject an owned input owned by a different address");
                };
                assert!(
                    matches!(
                        error,
                        IotaError::UserInput {
                            error: UserInputError::IncorrectUserSignature { .. }
                        }
                    ),
                    "unexpected error for {checks:?}: {error:?}"
                );
            }
            VmChecks::Disabled => {
                let result = result.expect(
                    "a dev inspect should accept an owned input owned by a different address",
                );
                assert_eq!(result.effects.status(), &ExecutionStatus::Success);
            }
        }
    }
}

// tests using a gas coin with version MAX - 1
#[tokio::test]
async fn test_dry_run_dev_inspect_max_gas_version() {
    let sender = Address::random();
    let gas_object_id = ObjectId::random();
    let (validator, fullnode) = init_state_validator_with_fullnode().await;
    let (validator, object_basics) = publish_object_basics(validator).await;
    let (fullnode, _object_basics) = publish_object_basics(fullnode).await;
    let gas_object = Object::with_id_owner_version_for_testing(
        gas_object_id,
        Version::MAX_VALID_EXCL - 1,
        Owner::Address(sender),
    );
    let gas_object_ref = gas_object.object_ref();
    validator.insert_genesis_object(gas_object.clone());
    fullnode.insert_genesis_object(gas_object);
    let rgp = fullnode.reference_gas_price_for_testing().unwrap();
    let pt = ProgrammableTransaction {
        inputs: vec![CallArg::pure(&(32_u64)), CallArg::pure(&sender)],
        commands: vec![Command::new_move_call(
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("create"),
            vec![],
            vec![Argument::Input(0), Argument::Input(1)],
        )],
    };
    let kind = TransactionKind::new_programmable(pt.clone());
    // dev inspect
    let result = dev_inspect(&fullnode, sender, kind, Some(rgp + 100)).unwrap();
    assert_eq!(result.effects.status(), &ExecutionStatus::Success);

    // dry run
    let tx = Transaction::new_programmable(
        sender,
        vec![gas_object_ref],
        pt,
        rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
        rgp,
    );
    let result = fullnode
        .simulate_transaction(tx, VmChecks::Enabled)
        .unwrap();
    assert_eq!(result.effects.status(), &ExecutionStatus::Success);
}

/// What one entry point produced for a transaction: the execution status on
/// success where one is available, or the input-check error.
type EntryPointResult = Result<Option<ExecutionStatus>, UserInputError>;
type EntryPointCase = Case<ProgrammableTransaction, fn(&'static str, &EntryPointResult) -> bool>;

/// Runs `pt` through every entry point that applies the input checks: a dry
/// run and a dev inspect on `fullnode`, and `validator` signing it.
async fn check_under_all_entry_points(
    validator: &Arc<AuthorityState>,
    fullnode: &Arc<AuthorityState>,
    sender: Address,
    sender_key: &AccountPrivateKey,
    gas: ObjectReference,
    pt: &ProgrammableTransaction,
) -> Vec<(&'static str, EntryPointResult)> {
    let mut results: Vec<(&'static str, EntryPointResult)> =
        simulate_under_both_checks(fullnode, sender, vec![gas], pt)
            .into_iter()
            .map(|(checks, result)| {
                let label = if checks.enabled() {
                    "dry run"
                } else {
                    "dev inspect"
                };
                let result = result
                    .map(|r| Some(r.effects.status().clone()))
                    .map_err(|error| {
                        UserInputError::try_from(error)
                            .unwrap_or_else(|error| panic!("{label}: {error}"))
                    });
                (label, result)
            })
            .collect();

    let rgp = validator.reference_gas_price_for_testing().unwrap();
    let tx = Transaction::new_programmable(
        sender,
        vec![gas],
        pt.clone(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
        rgp,
    );
    let signed = to_sender_signed_transaction(tx, sender_key);
    let verified = validator
        .epoch_store_for_testing()
        .verify_transaction(signed)
        .unwrap();
    let epoch_store = validator.load_epoch_store_one_call_per_task();
    let response = validator.handle_transaction(&epoch_store, verified).await;
    let label = "validator signing";
    results.push((
        label,
        response.map(|_| None).map_err(|error| {
            UserInputError::try_from(error).unwrap_or_else(|error| panic!("{label}: {error}"))
        }),
    ));

    results
}

/// The input checks reject the same transaction the same way at every entry
/// point a transaction can come through: a dry run, a dev inspect, and
/// validator signing. Where a dev inspect relaxes a check, the case says so.
#[tokio::test]
async fn test_input_checks_agree_across_entry_points() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let (validator, fullnode, object_basics, gas, extra) = simulation_fixture(sender, |package| {
        vec![
            object_basics_object(package, Owner::Object(ObjectId::random())),
            object_basics_object(package, Owner::Address(Address::random())),
            object_basics_object(package, Owner::Shared(OBJECT_START_VERSION)),
            object_basics_object(package, Owner::Address(sender)),
            // The two nodes have separate genesis, so a system object taken
            // from one of them has a digest the other rejects. Insert a shared
            // object under the authenticator state's id instead, since the
            // check matches on the id.
            object_basics_object_with_id(
                package,
                ObjectId::AUTHENTICATOR_STATE,
                Owner::Shared(OBJECT_START_VERSION),
            ),
        ]
    })
    .await;
    let [child, foreign, shared, sender_owned, authenticator_state] =
        <[Object; 5]>::try_from(extra).unwrap();
    let package = fullnode.get_object(&object_basics).unwrap();

    let owned_pt = |object_ref: ObjectReference| ProgrammableTransaction {
        inputs: vec![
            CallArg::ImmutableOrOwned(object_ref),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 1)],
    };
    let shared_pt = |shared_ref: SharedObjectReference| ProgrammableTransaction {
        inputs: vec![
            CallArg::Shared(shared_ref),
            CallArg::Pure(bcs::to_bytes(&16_u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&sender).unwrap()),
        ],
        commands: vec![create_object_command(object_basics, 1)],
    };

    let cases: [EntryPointCase; 7] = [
        Case {
            label: "a package used as an object",
            input: owned_pt(package.object_ref()),
            expected: |_entry_point, result| matches!(result, Err(error) if matches!(error, UserInputError::MovePackageAsObject { .. })),
        },
        Case {
            label: "a child object used as owned",
            input: owned_pt(child.object_ref()),
            expected: |_entry_point, result| matches!(result, Err(error) if matches!(error, UserInputError::InvalidChildObjectArgument { .. })),
        },
        Case {
            label: "an owned object used as shared",
            input: shared_pt(SharedObjectReference::new(
                sender_owned.id(),
                OBJECT_START_VERSION,
                true,
            )),
            expected: |_entry_point, result| matches!(result, Err(error) if matches!(error, UserInputError::NotSharedObject)),
        },
        Case {
            // The initial shared version is not checked in a dev inspect.
            label: "a shared object with a wrong initial version",
            input: shared_pt(SharedObjectReference::new(
                ObjectId::CLOCK,
                Version::from(2),
                false,
            )),
            expected: |entry_point, result| {
                if entry_point == "dev inspect" {
                    matches!(result, Ok(Some(ExecutionStatus::Success)))
                } else {
                    matches!(result, Err(error) if matches!(error, UserInputError::SharedObjectStartingVersionMismatch))
                }
            },
        },
        Case {
            // A dev inspect accepts a shared object named as an owned input,
            // but not one of the system objects with their own input rules.
            label: "the AuthenticatorState used as owned",
            input: owned_pt(authenticator_state.object_ref()),
            expected: |_entry_point, result| matches!(result, Err(error) if matches!(error, UserInputError::NotSharedObject)),
        },
        Case {
            // A dev inspect accepts a shared object named as an owned input.
            label: "a shared object used as owned",
            input: owned_pt(shared.object_ref()),
            expected: |entry_point, result| {
                if entry_point == "dev inspect" {
                    matches!(result, Ok(Some(ExecutionStatus::Success)))
                } else {
                    matches!(result, Err(error) if matches!(error, UserInputError::NotSharedObject))
                }
            },
        },
        Case {
            // The owner check is relaxed for a dev inspect, so this entry point
            // legitimately does not agree with the other two.
            label: "an owned input owned by a different address",
            input: owned_pt(foreign.object_ref()),
            expected: |entry_point, result| {
                if entry_point == "dev inspect" {
                    matches!(result, Ok(Some(ExecutionStatus::Success)))
                } else {
                    matches!(result, Err(error) if matches!(error, UserInputError::IncorrectUserSignature { .. }))
                }
            },
        },
    ];

    for case in cases {
        let results = check_under_all_entry_points(
            &validator,
            &fullnode,
            sender,
            &sender_key,
            gas,
            &case.input,
        )
        .await;

        for (entry_point, result) in &results {
            assert!(
                (case.expected)(entry_point, result),
                "{}: {entry_point} produced an unexpected result: {result:?}",
                case.label
            );
        }
    }
}

#[tokio::test]
async fn test_handle_transfer_transaction_bad_signature() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_pcool_flow_for_testing(false);
        config
    });
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();
    let transfer_transaction = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let server = AuthorityServer::new_for_test(authority_state.clone());
    let _metrics = server.metrics.clone();

    let server_handle = server.spawn_for_test().await.unwrap();

    let client = NetworkAuthorityClient::connect(
        server_handle.address(),
        authority_state.config.network_private_key().public_key(),
    )
    .await
    .unwrap();

    let unknown_key = AccountPrivateKey::random();
    let mut bad_signature_transfer_transaction = transfer_transaction.clone().into_inner();
    *bad_signature_transfer_transaction
        .data_mut_for_testing()
        .tx_signatures_mut_for_testing() = vec![
        unknown_key
            .sign_transaction(transfer_transaction.data().transaction())
            .unwrap(),
    ];

    assert!(
        client
            .handle_transaction(bad_signature_transfer_transaction, None)
            .await
            .is_err()
    );

    // This metric does not increment because of the early check for correct sender
    // address in verify_user_input (transaction.rs)
    // assert_eq!(metrics.signature_errors.get(), 1);

    let object = authority_state.get_object(&object_id).unwrap();
    assert!(
        authority_state
            .get_transaction_lock(
                &object.object_ref(),
                &authority_state.epoch_store_for_testing()
            )
            .unwrap()
            .is_none()
    );

    assert!(
        authority_state
            .get_transaction_lock(
                &object.object_ref(),
                &authority_state.epoch_store_for_testing()
            )
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn test_handle_transfer_transaction_with_max_sequence_number() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id: ObjectId = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let recipient = dbg_addr(2);
    let authority_state = init_state_with_ids_and_versions(vec![
        (sender, object_id, Version::MAX_VALID_EXCL),
        (sender, gas_object_id, Version::default()),
    ])
    .await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();
    let transfer_transaction = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let res = authority_state
        .handle_transaction(&epoch_store, transfer_transaction)
        .await;

    assert_eq!(
        UserInputError::try_from(res.unwrap_err()).unwrap(),
        UserInputError::InvalidSequenceNumber,
    );
}

#[tokio::test]
async fn test_handle_shared_object_with_max_sequence_number() {
    let (authority, _fullnode, transaction, _, _) =
        construct_shared_object_transaction_with_version(Some(Version::MAX_VALID_EXCL)).await;
    let epoch_store = authority.load_epoch_store_one_call_per_task();
    // Submit the transaction and assemble a certificate.
    let response = authority
        .handle_transaction(&epoch_store, transaction.clone())
        .await;
    assert_eq!(
        UserInputError::try_from(response.unwrap_err()).unwrap(),
        UserInputError::InvalidSequenceNumber,
    );
}

/// Sequences enough empty commits that every transaction executed so far is
/// at or below the horizon of the next commit. Validation at a commit does
/// not see what was executed above its horizon.
pub async fn sequence_past_executed_transactions(authority: &Arc<AuthorityState>) {
    let epoch_store = authority.epoch_store_for_testing();
    let horizon_distance = epoch_store
        .protocol_config()
        .pcool_deterministic_validation_horizon_distance();
    for _ in 0..horizon_distance {
        let (schedulables, _) = epoch_store
            .process_consensus_transactions_for_tests(
                vec![],
                &Arc::new(CheckpointServiceNoop {}),
                authority.get_object_cache_reader().as_ref(),
                &authority.metrics,
                true,
                authority,
            )
            .await
            .unwrap();
        assert!(schedulables.is_empty());
    }
}

/// Sequences `transaction` as a `UserTransactionV1` in a commit after
/// everything executed so far, and returns what that commit schedules, with
/// the error saved for a drop.
pub async fn sequence_user_transaction_and_get_drop_error(
    authority: &Arc<AuthorityState>,
    transaction: VerifiedTransaction,
) -> (usize, Option<IotaError>) {
    sequence_past_executed_transactions(authority).await;
    let epoch_store = authority.epoch_store_for_testing();
    let digest = *transaction.digest();
    let commit_index = epoch_store
        .handler_object_state_for_testing()
        .next_commit_index_for_testing();
    let (schedulables, _) = epoch_store
        .process_consensus_transactions_for_tests(
            vec![SequencedConsensusTransaction::new_test(
                ConsensusTransaction::new_user_transaction(transaction.into()),
            )],
            &Arc::new(CheckpointServiceNoop {}),
            authority.get_object_cache_reader().as_ref(),
            &authority.metrics,
            true,
            authority,
        )
        .await
        .unwrap();
    let saved_drop = epoch_store
        .post_consensus_decision(commit_index, digest)
        .unwrap()
        .filter(|saved| saved.decision != PostConsensusDecision::Kept)
        .map(|saved| saved.error());
    (schedulables.len(), saved_drop)
}

/// The error `transaction` is turned away with: at admission as a certificate
/// flow transaction, or dropped at the next commit as a `UserTransactionV1`.
pub async fn rejection_error(
    authority: &Arc<AuthorityState>,
    transaction: VerifiedTransaction,
    user_transaction: bool,
) -> IotaError {
    if user_transaction {
        let (scheduled, error) =
            sequence_user_transaction_and_get_drop_error(authority, transaction).await;
        assert_eq!(scheduled, 0);
        error.expect("the commit must drop the transaction")
    } else {
        let epoch_store = authority.load_epoch_store_one_call_per_task();
        authority
            .handle_transaction(&epoch_store, transaction)
            .await
            .unwrap_err()
    }
}

#[tokio::test]
async fn test_user_transaction_v1_with_max_sequence_number_dropped_at_commit() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id: ObjectId = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state = init_state_with_ids_and_versions(vec![
        (sender, object_id, Version::MAX_VALID_EXCL),
        (sender, gas_object_id, Version::default()),
    ])
    .await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();
    let transfer_transaction = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        dbg_addr(2),
        object.object_ref(),
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let (scheduled, error) =
        sequence_user_transaction_and_get_drop_error(&authority_state, transfer_transaction).await;

    assert_eq!(scheduled, 0);
    assert_eq!(
        error,
        Some(IotaError::UserInput {
            error: UserInputError::InvalidSequenceNumber
        })
    );
}

#[tokio::test]
async fn test_user_transaction_v1_shared_object_with_max_sequence_number_dropped_at_commit() {
    let (authority, _fullnode, transaction, _, _) =
        construct_shared_object_transaction_with_version(Some(Version::MAX_VALID_EXCL)).await;

    let (scheduled, error) =
        sequence_user_transaction_and_get_drop_error(&authority, transaction).await;

    assert_eq!(scheduled, 0);
    assert_eq!(
        error,
        Some(IotaError::UserInput {
            error: UserInputError::InvalidSequenceNumber
        })
    );
}

#[tokio::test]
async fn test_handle_transfer_transaction_unknown_sender() {
    let sender = dbg_addr(1);
    let (unknown_address, unknown_key) = get_key_pair();
    let object_id: ObjectId = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let recipient = dbg_addr(2);
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();

    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let unknown_sender_transfer_transaction = init_transfer_transaction(
        &authority_state,
        unknown_address,
        &unknown_key,
        recipient,
        object.object_ref(),
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    assert!(
        authority_state
            .handle_transaction(&epoch_store, unknown_sender_transfer_transaction)
            .await
            .is_err()
    );

    let object = authority_state.get_object(&object_id).unwrap();
    assert!(
        authority_state
            .get_transaction_lock(
                &object.object_ref(),
                &authority_state.epoch_store_for_testing()
            )
            .unwrap()
            .is_none()
    );

    assert!(
        authority_state
            .get_transaction_lock(
                &object.object_ref(),
                &authority_state.epoch_store_for_testing()
            )
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn test_handle_transfer_transaction_ok() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();

    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let before_object_version = object.version();
    let after_object_version =
        Version::lamport_increment([object.version(), gas_object.version()]).unwrap();

    assert!(before_object_version < after_object_version);

    let transfer_transaction = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    // Check the initial state of the locks
    assert!(
        authority_state
            .get_transaction_lock(
                &ObjectReference::new(object_id, before_object_version, object.digest()),
                &authority_state.epoch_store_for_testing()
            )
            .unwrap()
            .is_none()
    );
    assert!(
        authority_state
            .get_transaction_lock(
                &ObjectReference::new(object_id, after_object_version, object.digest()),
                &authority_state.epoch_store_for_testing()
            )
            .is_err()
    );

    let account_info = authority_state
        .handle_transaction(&epoch_store, transfer_transaction.clone())
        .await
        .unwrap();

    let pending_confirmation = authority_state
        .get_transaction_lock(
            &object.object_ref(),
            &authority_state.epoch_store_for_testing(),
        )
        .unwrap()
        .unwrap();

    assert_eq!(
        &account_info.status.into_signed_for_testing(),
        pending_confirmation.auth_sig()
    );

    // Check the final state of the locks
    let Some(envelope) = authority_state
        .get_transaction_lock(
            &ObjectReference::new(object_id, before_object_version, object.digest()),
            &authority_state.epoch_store_for_testing(),
        )
        .unwrap()
    else {
        panic!("No verified envelope for transaction");
    };

    assert_eq!(
        envelope.data().transaction(),
        transfer_transaction.data().transaction()
    );
}

#[tokio::test]
async fn test_handle_sponsored_transaction() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let (sponsor, sponsor_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sponsor, gas_object_id)]).await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();

    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .transfer_object(recipient, object.object_ref())
            .unwrap();
        builder.finish()
    };
    let tx_kind = TransactionKind::new_programmable(pt);

    let tx = Transaction::new_with_gas_data(
        tx_kind.clone(),
        sender,
        GasPayment {
            objects: vec![gas_object.object_ref()],
            owner: sponsor,
            price: rgp,
            budget: TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        },
    );
    let dual_signed_tx =
        to_sender_signed_transaction_with_multi_signers(tx, vec![&sender_key, &sponsor_key]);
    let dual_signed_tx = epoch_store.verify_transaction(dual_signed_tx).unwrap();

    authority_state
        .handle_transaction(&epoch_store, dual_signed_tx.clone())
        .await
        .unwrap();

    // Verify wrong gas owner gives error, using sender address
    let tx = Transaction::new_with_gas_data(
        tx_kind.clone(),
        sender,
        GasPayment {
            objects: vec![gas_object.object_ref()],
            owner: sender, // <-- wrong
            price: rgp,
            budget: TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        },
    );
    let dual_signed_tx = to_sender_signed_transaction_with_multi_signers(tx, vec![&sender_key]);
    let dual_signed_tx = VerifiedTransaction::new_unchecked(dual_signed_tx);

    let error = authority_state
        .handle_transaction(&epoch_store, dual_signed_tx.clone())
        .await
        .unwrap_err();

    assert!(
        matches!(
            UserInputError::try_from(error.clone()).unwrap(),
            UserInputError::IncorrectUserSignature { .. }
        ),
        "{}",
        error
    );

    // Verify wrong gas owner gives error, using another address
    let (wrong_owner, wrong_owner_key): (_, AccountPrivateKey) = get_key_pair();
    let tx = Transaction::new_with_gas_data(
        tx_kind.clone(),
        sender,
        GasPayment {
            objects: vec![gas_object.object_ref()],
            owner: wrong_owner, // <-- wrong
            price: rgp,
            budget: TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        },
    );
    let dual_signed_tx =
        to_sender_signed_transaction_with_multi_signers(tx, vec![&sender_key, &wrong_owner_key]);
    let dual_signed_tx = epoch_store.verify_transaction(dual_signed_tx).unwrap();
    let error = authority_state
        .handle_transaction(&epoch_store, dual_signed_tx.clone())
        .await
        .unwrap_err();

    assert!(
        matches!(
            UserInputError::try_from(error.clone()).unwrap(),
            UserInputError::IncorrectUserSignature { .. }
        ),
        "{}",
        error
    );

    // Sponsor sig is valid but it doesn't actually own the gas object
    let (third_party, third_party_key): (_, AccountPrivateKey) = get_key_pair();
    let tx = Transaction::new_with_gas_data(
        tx_kind,
        sender,
        GasPayment {
            objects: vec![gas_object.object_ref()],
            owner: third_party,
            price: rgp,
            budget: TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        },
    );
    let dual_signed_tx =
        to_sender_signed_transaction_with_multi_signers(tx, vec![&sender_key, &third_party_key]);
    let dual_signed_tx = epoch_store.verify_transaction(dual_signed_tx).unwrap();
    let error = authority_state
        .handle_transaction(&epoch_store, dual_signed_tx.clone())
        .await
        .unwrap_err();

    assert!(
        matches!(
            UserInputError::try_from(error.clone()).unwrap(),
            UserInputError::IncorrectUserSignature { .. }
        ),
        "{}",
        error
    );
}

#[tokio::test]
async fn test_transfer_package() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let authority_state = init_state_with_ids(vec![(sender, object_id)]).await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let gas_object = authority_state.get_object(&object_id).unwrap();
    let package_object_ref = authority_state
        .get_iota_system_package_object_ref()
        .unwrap();
    // We are trying to transfer the genesis package object, which is immutable.
    let transfer_transaction = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient,
        package_object_ref,
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    authority_state
        .handle_transaction(&epoch_store, transfer_transaction.clone())
        .await
        .unwrap_err();
}

// This test attempts to use an immutable gas object to pay for gas.
// We expect it to fail early during transaction handle phase.
#[tokio::test]
async fn test_immutable_gas() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let mut_object_id = ObjectId::random();
    let authority_state = init_state_with_ids(vec![(sender, mut_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let imm_object_id = ObjectId::random();
    let imm_object = Object::immutable_with_id_for_testing(imm_object_id);
    authority_state.insert_genesis_object(imm_object.clone());
    let mut_object = authority_state.get_object(&mut_object_id).unwrap();
    let transfer_transaction = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient,
        mut_object.object_ref(),
        imm_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let result = authority_state
        .handle_transaction(&epoch_store, transfer_transaction.clone())
        .await;
    assert!(matches!(
        UserInputError::try_from(result.unwrap_err()).unwrap(),
        UserInputError::GasObjectNotOwnedObject { .. }
    ));
}

// This test attempts to use an immutable gas object to pay for gas.
// We expect it to fail early during transaction handle phase.
#[tokio::test]
async fn test_objected_owned_gas() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let parent_object_id = ObjectId::random();
    let authority_state = init_state_with_ids(vec![(sender, parent_object_id)]).await;
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let child_object_id = ObjectId::random();
    let child_object = Object::with_object_owner_for_testing(child_object_id, parent_object_id);
    authority_state.insert_genesis_object(child_object.clone());
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let tx = Transaction::new_transfer_iota(
        recipient,
        sender,
        None,
        child_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();
    let result = authority_state
        .handle_transaction(&epoch_store, transaction)
        .await;
    assert!(matches!(
        UserInputError::try_from(result.unwrap_err()).unwrap(),
        UserInputError::GasObjectNotOwnedObject { .. }
    ));
}

/// Create a `CompiledModule` that depends on `m`
fn make_dependent_module(m: &CompiledModule) -> CompiledModule {
    let mut dependent_module = file_format::empty_module();
    dependent_module
        .identifiers
        .push(m.self_id().name().to_owned());
    dependent_module
        .address_identifiers
        .push(*m.self_id().address());
    dependent_module.module_handles.push(ModuleHandle {
        address: AddressIdentifierIndex((dependent_module.address_identifiers.len() - 1) as u16),
        name: IdentifierIndex((dependent_module.identifiers.len() - 1) as u16),
    });
    dependent_module
}

// Test that publishing a module that depends on an existing one works
#[tokio::test]
async fn test_publish_dependent_module_ok() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_payment_object_id = ObjectId::random();
    let gas_payment_object = Object::with_id_owner_for_testing(gas_payment_object_id, sender);
    let gas_payment_object_ref = gas_payment_object.object_ref();
    // create a genesis state that contains the gas object and genesis modules
    let genesis_module = match BuiltInFramework::genesis_objects()
        .next()
        .unwrap()
        .into_inner()
        .data
    {
        ObjectData::Package(m) => CompiledModule::deserialize_with_defaults(
            m.serialized_module_map().values().next().unwrap(),
        )
        .unwrap(),
        _ => unreachable!(),
    };
    // create a module that depends on a genesis module
    let dependent_module = make_dependent_module(&genesis_module);
    let dependent_module_bytes = {
        let mut bytes = Vec::new();
        dependent_module
            .serialize_with_version(dependent_module.version, &mut bytes)
            .unwrap();
        bytes
    };

    let authority = init_state_with_objects(vec![gas_payment_object]).await;
    let epoch_store = authority.epoch_store_for_testing();
    let protocol_config = epoch_store.protocol_config();
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let gas_price = rgp;
    let gas_budget = gas_price * TEST_ONLY_GAS_UNIT_FOR_PUBLISH;
    let tx = Transaction::new_module(
        sender,
        gas_payment_object_ref,
        vec![dependent_module_bytes],
        vec![ObjectId::new(genesis_module.address().into_bytes())],
        gas_budget,
        gas_price,
    );
    let transaction = to_sender_signed_transaction(tx, &sender_key);

    let dependent_module_id = TxContext::new(
        &sender,
        transaction.digest(),
        &EpochData::new_test(),
        rgp,
        gas_price,
        gas_budget,
        None,
        ChainIdentifier::default(),
        None,
        protocol_config,
    )
    .fresh_id();

    // Object does not exist
    assert!(authority.get_object(&dependent_module_id).is_none());
    let signed_effects = send_and_confirm_transaction(&authority, transaction)
        .await
        .unwrap()
        .1;
    signed_effects.into_data().status().unwrap();

    // check that the dependent module got published
    assert!(authority.get_object(&dependent_module_id).is_some());
}

// Test that publishing a module with no dependencies works
#[tokio::test]
async fn test_publish_module_no_dependencies_ok() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let authority = init_state_with_objects(vec![]).await;
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let gas_payment_object_id = ObjectId::random();
    let epoch_store = authority.epoch_store_for_testing();
    let protocol_config = epoch_store.protocol_config();
    // Use the max budget to avoid running out of gas.
    let gas_balance = protocol_config.max_tx_gas();
    let gas_payment_object =
        Object::with_id_owner_gas_for_testing(gas_payment_object_id, sender, gas_balance);
    let gas_payment_object_ref = gas_payment_object.object_ref();
    authority.insert_genesis_object(gas_payment_object);

    let module = file_format::empty_module();
    let mut module_bytes = Vec::new();
    module
        .serialize_with_version(module.version, &mut module_bytes)
        .unwrap();
    let module_bytes = vec![module_bytes];
    let dependencies = vec![]; // no dependencies
    let gas_price = rgp;
    let gas_budget = gas_price * TEST_ONLY_GAS_UNIT_FOR_PUBLISH;
    let tx = Transaction::new_module(
        sender,
        gas_payment_object_ref,
        module_bytes,
        dependencies,
        gas_budget,
        gas_price,
    );
    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let _module_object_id = TxContext::new(
        &sender,
        transaction.digest(),
        &EpochData::new_test(),
        rgp,
        gas_price,
        gas_budget,
        None,
        ChainIdentifier::default(),
        None,
        protocol_config,
    )
    .fresh_id();
    let signed_effects = send_and_confirm_transaction(&authority, transaction)
        .await
        .unwrap()
        .1;
    signed_effects.into_data().status().unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn test_publish_non_existing_dependent_module(#[values(false, true)] user_transaction: bool) {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_payment_object_id = ObjectId::random();
    let gas_payment_object = Object::with_id_owner_for_testing(gas_payment_object_id, sender);
    let gas_payment_object_ref = gas_payment_object.object_ref();
    // create a genesis state that contains the gas object and genesis modules
    let genesis_module = match BuiltInFramework::genesis_objects()
        .next()
        .unwrap()
        .into_inner()
        .data
    {
        ObjectData::Package(m) => CompiledModule::deserialize_with_defaults(
            m.serialized_module_map().values().next().unwrap(),
        )
        .unwrap(),
        _ => unreachable!(),
    };
    // create a module that depends on a genesis module
    let mut dependent_module = make_dependent_module(&genesis_module);
    // Add another dependent module that points to a random address, hence does not
    // exist on-chain.
    let not_on_chain = ObjectId::random();
    dependent_module
        .address_identifiers
        .push(AccountAddress::new(not_on_chain.into_bytes()));
    dependent_module.module_handles.push(ModuleHandle {
        address: AddressIdentifierIndex((dependent_module.address_identifiers.len() - 1) as u16),
        name: IdentifierIndex(0),
    });
    let dependent_module_bytes = {
        let mut bytes = Vec::new();
        dependent_module
            .serialize_with_version(dependent_module.version, &mut bytes)
            .unwrap();
        bytes
    };
    let authority = init_state_with_objects(vec![gas_payment_object]).await;
    let epoch_store = authority.load_epoch_store_one_call_per_task();

    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let tx = Transaction::new_module(
        sender,
        gas_payment_object_ref,
        vec![dependent_module_bytes],
        vec![
            ObjectId::new(genesis_module.address().into_bytes()),
            not_on_chain,
        ],
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );
    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();
    let error = rejection_error(&authority, transaction, user_transaction).await;
    assert!(matches!(
        error,
        IotaError::UserInput {
            error: UserInputError::DependentPackageNotFound { .. }
        }
    ));
    // Check that gas was not charged.
    assert_eq!(
        authority
            .get_object(&gas_payment_object_id)
            .unwrap()
            .version(),
        gas_payment_object_ref.version
    );
}

// make sure that publishing a package above the size limit fails
#[tokio::test]
async fn test_package_size_limit() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_payment_object_id = ObjectId::random();
    let gas_payment_object =
        Object::with_id_owner_gas_for_testing(gas_payment_object_id, sender, u64::MAX);
    let gas_payment_object_ref = gas_payment_object.object_ref();
    let mut package = Vec::new();
    let mut modules_size = 0;
    // create a package larger than the max size; serialized modules is the largest
    // contributor and while other metadata is also contributing to the size
    // it's easiest to construct object that's too large by adding more module
    // bytes
    let max_move_package_size = ProtocolConfig::get_for_min_version().max_move_package_size();
    while modules_size <= max_move_package_size {
        let mut module = file_format::empty_module();
        // generate unique name
        module.identifiers[0] = move_core_types::identifier::Identifier::new(format!(
            "TestModule{modules_size:0>21000?}"
        ))
        .unwrap();
        let module_bytes = {
            let mut bytes = Vec::new();
            module
                .serialize_with_version(module.version, &mut bytes)
                .unwrap();
            bytes
        };
        modules_size += module_bytes.len() as u64;
        package.push(module_bytes);
    }

    let authority = init_state_with_objects(vec![gas_payment_object]).await;
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let tx = Transaction::new_module(
        sender,
        gas_payment_object_ref,
        package,
        vec![],
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );
    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let signed_effects = send_and_confirm_transaction(&authority, transaction)
        .await
        .unwrap()
        .1;
    let ExecutionStatus::Failure { error, command: _ } = signed_effects.status() else {
        panic!("expected transaction to fail")
    };
    assert!(matches!(error, ExecutionError::PackageTooBig { .. }));
}

// Test that publishing a module with "unpublishable" magic fails
#[tokio::test]
async fn test_publish_module_with_unpublishable_magic() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_payment_object_id = ObjectId::random();
    let gas_payment_object =
        Object::with_id_owner_gas_for_testing(gas_payment_object_id, sender, u64::MAX);
    let gas_payment_object_ref = gas_payment_object.object_ref();

    let module = file_format::empty_unpublishable_module();
    let mut module_bytes = Vec::new();
    module
        .serialize_with_version(module.version, &mut module_bytes)
        .unwrap();
    let module_bytes = vec![module_bytes];

    let authority = init_state_with_objects(vec![gas_payment_object]).await;
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let data = Transaction::new_module(
        sender,
        gas_payment_object_ref,
        module_bytes,
        vec![], // no dependencies
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );
    let transaction = to_sender_signed_transaction(data, &sender_key);
    let signed_effects = send_and_confirm_transaction(&authority, transaction)
        .await
        .unwrap()
        .1;
    let ExecutionStatus::Failure { error, command: _ } = signed_effects.status() else {
        panic!("expected transaction to fail")
    };
    assert!(matches!(
        error,
        ExecutionError::VmVerificationOrDeserializationError
    ));
}

// Test that swapping the "unpublishable" magic back to the normal magic makes
// the module publishable again.
#[tokio::test]
async fn test_publish_module_with_unpublishable_magic_swapped() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_payment_object_id = ObjectId::random();
    let gas_payment_object =
        Object::with_id_owner_gas_for_testing(gas_payment_object_id, sender, u64::MAX);
    let gas_payment_object_ref = gas_payment_object.object_ref();

    let module = file_format::empty_unpublishable_module();
    let mut module_bytes = Vec::new();
    module
        .serialize_with_version(module.version, &mut module_bytes)
        .unwrap();
    module_bytes.splice(
        0..BinaryConstants::MOVE_MAGIC_SIZE,
        BinaryConstants::MOVE_MAGIC,
    );
    let module_bytes = vec![module_bytes];

    let authority = init_state_with_objects(vec![gas_payment_object]).await;
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let data = Transaction::new_module(
        sender,
        gas_payment_object_ref,
        module_bytes,
        vec![], // no dependencies
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );
    let transaction = to_sender_signed_transaction(data, &sender_key);
    let signed_effects = send_and_confirm_transaction(&authority, transaction)
        .await
        .unwrap()
        .1;
    assert_eq!(signed_effects.status(), &ExecutionStatus::Success);
}

#[tokio::test]
async fn test_handle_move_transaction() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_payment_object_id = ObjectId::random();
    let (authority_state, pkg_ref) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_payment_object_id)]).await;

    let effects = create_move_object(
        &pkg_ref.object_id,
        &authority_state,
        &gas_payment_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    assert!(effects.status().is_success());
    assert_eq!(effects.created().len(), 1);
    assert_eq!(effects.mutated().len(), 1);

    let created_object_id = effects.created()[0].reference().object_id;
    // check that transaction actually created an object with the expected ID, owner
    let created_obj = authority_state.get_object(&created_object_id).unwrap();
    assert_eq!(created_obj.owner, sender);
    assert_eq!(created_obj.id(), created_object_id);
}

#[sim_test]
async fn test_conflicting_transactions() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient1 = dbg_addr(2);
    let recipient2 = dbg_addr(3);
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let tx1 = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient1,
        object.object_ref(),
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let tx2 = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient2,
        object.object_ref(),
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    // repeatedly attempt to submit conflicting transactions at the same time, and
    // verify that exactly one succeeds in every case.
    //
    // Note: I verified that this test fails immediately if we remove the
    // acquire_locks() call in acquire_transaction_locks() and then add a sleep
    // after we read the locks.
    for _ in 0..100 {
        let mut futures = FuturesUnordered::new();
        futures.push(authority_state.handle_transaction(&epoch_store, tx1.clone()));
        futures.push(authority_state.handle_transaction(&epoch_store, tx2.clone()));

        let first = futures.next().await.unwrap();
        let second = futures.next().await.unwrap();
        assert!(futures.next().await.is_none());

        // exactly one should fail.
        assert!(first.is_ok() != second.is_ok());

        let (ok, err) = if first.is_ok() {
            (first.unwrap(), second.unwrap_err())
        } else {
            (second.unwrap(), first.unwrap_err())
        };

        assert!(matches!(err, IotaError::ObjectLockConflict { .. }));

        let object_info = authority_state
            .handle_object_info_request(ObjectInfoRequest::latest_object_info_request(
                object.id(),
                LayoutGenerationOption::None,
            ))
            .await
            .unwrap();
        let gas_info = authority_state
            .handle_object_info_request(ObjectInfoRequest::latest_object_info_request(
                gas_object.id(),
                LayoutGenerationOption::None,
            ))
            .await
            .unwrap();

        assert_eq!(
            &ok.clone().status.into_signed_for_testing(),
            object_info
                .lock_for_debugging
                .expect("object is not locked")
                .auth_sig()
        );

        assert_eq!(
            &ok.clone().status.into_signed_for_testing(),
            gas_info
                .lock_for_debugging
                .expect("gas is not locked")
                .auth_sig()
        );

        authority_state
            .database_for_testing()
            .reset_locks_and_live_markers_for_test(
                &[*tx1.digest(), *tx2.digest()],
                &[gas_object.object_ref(), object.object_ref()],
                &authority_state.epoch_store_for_testing(),
            );
    }
}

/// A 1-of-2 multisig sender, which can sign one transaction with one key or
/// with both: two valid copies with one digest and different signatures.
struct TwoKeyMultisig {
    first_key: Ed25519PrivateKey,
    second_key: Ed25519PrivateKey,
    committee: MultisigCommittee,
}

impl TwoKeyMultisig {
    fn new() -> Self {
        let first_key = Ed25519PrivateKey::random();
        let second_key = Ed25519PrivateKey::random();
        let committee = MultisigCommittee::new(
            vec![
                MultisigMember::new(first_key.public_key(), 1),
                MultisigMember::new(second_key.public_key(), 1),
            ],
            1,
        )
        .unwrap();
        Self {
            first_key,
            second_key,
            committee,
        }
    }

    fn address(&self) -> Address {
        Address::from(&self.committee)
    }

    /// Returns the copy signed with the first key and the copy signed with
    /// both keys.
    fn copies(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        data: Transaction,
    ) -> (VerifiedTransaction, VerifiedTransaction) {
        let signing_digest = data.signing_digest();
        let first_signature =
            MultisigMemberSignature::Ed25519(self.first_key.sign(&signing_digest));
        let second_signature =
            MultisigMemberSignature::Ed25519(self.second_key.sign(&signing_digest));
        let make_copy = |signatures, bitmap| {
            let multisig = MultisigAggregatedSignature::new_unchecked(
                signatures,
                bitmap,
                self.committee.clone(),
            );
            epoch_store
                .verify_transaction(TransactionEnvelope::from_user_sig_data(
                    data.clone(),
                    vec![UserSignature::Multisig(multisig)],
                ))
                .unwrap()
        };
        let short_copy = make_copy(vec![first_signature.clone()], 0b01);
        let long_copy = make_copy(vec![first_signature, second_signature], 0b11);
        assert_eq!(short_copy.digest(), long_copy.digest());
        (short_copy, long_copy)
    }
}

#[tokio::test]
async fn test_handle_transaction_impl_returns_the_stored_signature_for_another_copy() {
    let multisig = TwoKeyMultisig::new();
    let sender = multisig.address();
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let data = Transaction::new_transfer(
        dbg_addr(2),
        authority_state.get_object(&object_id).unwrap().object_ref(),
        sender,
        authority_state
            .get_object(&gas_object_id)
            .unwrap()
            .object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let (short_copy, long_copy) = multisig.copies(&epoch_store, data);

    let short_signed = authority_state
        .handle_transaction_impl(short_copy.clone(), &epoch_store)
        .await
        .unwrap();
    // A copy that passed the check at the top of `handle_transaction` before the
    // first copy was stored.
    let long_signed = authority_state
        .handle_transaction_impl(long_copy, &epoch_store)
        .await
        .unwrap();

    assert_eq!(
        bcs::to_bytes(long_signed.auth_sig()).unwrap(),
        bcs::to_bytes(short_signed.auth_sig()).unwrap()
    );
    let stored = epoch_store
        .get_signed_transaction(short_copy.digest())
        .unwrap()
        .unwrap();
    assert_eq!(stored.signatures(), short_copy.signatures());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_handle_transaction_signs_one_copy_of_a_transaction() {
    const TRIALS: usize = 20;
    const COPIES: usize = 8;

    let multisig = TwoKeyMultisig::new();
    let sender = multisig.address();
    let objects: Vec<_> = (0..TRIALS)
        .map(|_| (ObjectId::random(), ObjectId::random()))
        .collect();
    let authority_state =
        init_state_with_ids(objects.iter().flat_map(|(object_id, gas_object_id)| {
            [(sender, *object_id), (sender, *gas_object_id)]
        }))
        .await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();

    for (object_id, gas_object_id) in objects {
        let data = Transaction::new_transfer(
            dbg_addr(2),
            authority_state.get_object(&object_id).unwrap().object_ref(),
            sender,
            authority_state
                .get_object(&gas_object_id)
                .unwrap()
                .object_ref(),
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
            rgp,
        );
        let (short_copy, long_copy) = multisig.copies(&epoch_store, data);

        let tasks: Vec<_> = (0..COPIES)
            .flat_map(|_| [short_copy.clone(), long_copy.clone()])
            .map(|transaction| {
                let authority_state = authority_state.clone();
                let epoch_store = epoch_store.clone();
                tokio::spawn(async move {
                    authority_state
                        .handle_transaction(&epoch_store, transaction)
                        .await
                        .unwrap()
                        .status
                        .into_signed_for_testing()
                })
            })
            .collect();
        let signatures: HashSet<_> = futures::future::join_all(tasks)
            .await
            .into_iter()
            .map(|signature| bcs::to_bytes(&signature.unwrap()).unwrap())
            .collect();
        assert_eq!(
            signatures.len(),
            1,
            "the validator signed both copies of {}",
            short_copy.digest()
        );
    }
}

#[tokio::test]
async fn test_handle_transfer_transaction_double_spend() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();
    let transfer_transaction = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let signed_transaction = authority_state
        .handle_transaction(&epoch_store, transfer_transaction.clone())
        .await
        .unwrap();
    // calls to handlers are idempotent -- returns the same.
    let double_spend_signed_transaction = authority_state
        .handle_transaction(&epoch_store, transfer_transaction)
        .await
        .unwrap();
    // this is valid because our test authority should not change its certified
    // transaction
    assert_eq!(signed_transaction, double_spend_signed_transaction);
}

#[tokio::test]
async fn test_handle_transfer_iota_with_amount_insufficient_gas() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let authority_state = init_state_with_ids(vec![(sender, object_id)]).await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let tx = Transaction::new_transfer_iota(
        recipient,
        sender,
        Some(GAS_VALUE_FOR_TESTING),
        object.object_ref(),
        rgp * 2000,
        rgp,
    );
    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let result = send_and_confirm_transaction(&authority_state, transaction)
        .await
        .unwrap()
        .1
        .into_data();

    let ExecutionStatus::Failure { error, command } = result.status() else {
        panic!("expected transaction to fail")
    };
    assert_eq!(command, &Some(0));
    assert_eq!(error, &ExecutionError::InsufficientCoinBalance)
}

#[rstest::rstest]
#[tokio::test]
async fn test_missing_package(#[values(false, true)] user_transaction: bool) {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, _object_basics) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();
    let non_existent_package = ObjectId::MAX;
    let gas_object_ref = gas_object.object_ref();
    let tx = Transaction::new_move_call(
        sender,
        non_existent_package,
        Identifier::from_static("object_basics"),
        Identifier::from_static("wrap"),
        vec![],
        gas_object_ref,
        vec![],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();
    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();
    let error = rejection_error(&authority_state, transaction, user_transaction).await;
    assert!(matches!(
        UserInputError::try_from(error).unwrap(),
        UserInputError::DependentPackageNotFound { .. }
    ));
}

#[rstest::rstest]
#[tokio::test]
async fn test_type_argument_dependencies(#[values(false, true)] user_transaction: bool) {
    let (s1, s1_key): (_, AccountPrivateKey) = get_key_pair();
    let (s2, s2_key): (_, AccountPrivateKey) = get_key_pair();
    let (s3, s3_key): (_, AccountPrivateKey) = get_key_pair();
    let gas1 = ObjectId::random();
    let gas2 = ObjectId::random();
    let gas3 = ObjectId::random();
    let (authority_state, object_ref) =
        init_state_with_ids_and_object_basics(vec![(s1, gas1), (s2, gas2), (s3, gas3)]).await;
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let gas1 = {
        let o = authority_state.get_object(&gas1).unwrap();
        o.object_ref()
    };
    let gas2 = {
        let o = authority_state.get_object(&gas2).unwrap();
        o.object_ref()
    };
    let gas3 = {
        let o = authority_state.get_object(&gas3).unwrap();
        o.object_ref()
    };
    // primitive type tag succeeds
    let tx = Transaction::new_move_call(
        s1,
        object_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("generic_test"),
        vec![TypeTag::U64],
        gas1,
        vec![],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();
    let transaction = to_sender_signed_transaction(tx, &s1_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();
    authority_state
        .handle_transaction(&epoch_store, transaction)
        .await
        .unwrap()
        .status
        .into_signed_for_testing();
    // obj type tag succeeds
    let tx = Transaction::new_move_call(
        s2,
        object_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("generic_test"),
        vec![TypeTag::Struct(Box::new(StructTag::new(
            object_ref.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("Object"),
            vec![],
        )))],
        gas2,
        vec![],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();
    let transaction = to_sender_signed_transaction(tx, &s2_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();
    authority_state
        .handle_transaction(&epoch_store, transaction)
        .await
        .unwrap()
        .status
        .into_signed_for_testing();
    // missing package fails
    let tx = Transaction::new_move_call(
        s3,
        object_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("generic_test"),
        vec![TypeTag::Struct(Box::new(StructTag::new(
            ObjectId::MAX,
            Identifier::from_static("object_basics"),
            Identifier::from_static("Object"),
            vec![],
        )))],
        gas3,
        vec![],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();
    let transaction = to_sender_signed_transaction(tx, &s3_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();
    let error = rejection_error(&authority_state, transaction, user_transaction).await;

    assert!(matches!(
        UserInputError::try_from(error).unwrap(),
        UserInputError::DependentPackageNotFound { .. }
    ));
}

#[tokio::test]
async fn test_handle_confirmation_transaction_receiver_equal_sender() {
    let (address, key) = get_key_pair();
    let object_id: ObjectId = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(address, object_id), (address, gas_object_id)]).await;
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let certified_transfer_transaction = init_certified_transfer_transaction(
        address,
        &key,
        address,
        object.object_ref(),
        gas_object.object_ref(),
        &authority_state,
    );
    let effects = authority_state
        .wait_for_certificate_execution(
            &certified_transfer_transaction,
            &authority_state.epoch_store_for_testing(),
        )
        .await
        .unwrap();
    effects.status().unwrap();
}

/// When executing from a checkpoint the certified effects digest is passed to
/// `try_execute_immediately`; if the locally produced effects differ, that is a
/// fork and execution must panic rather than commit divergent effects. This
/// exercises the fork check directly (not via the execution driver, whose
/// spawned task would abort instead of unwinding and hang `#[should_panic]`).
#[tokio::test]
#[should_panic(expected = "is expected to have effects digest")]
async fn try_execute_immediately_panics_on_effects_digest_mismatch() {
    let (address, key) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(address, object_id), (address, gas_object_id)]).await;
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let certified_transfer_transaction = init_certified_transfer_transaction(
        address,
        &key,
        address,
        object.object_ref(),
        gas_object.object_ref(),
        &authority_state,
    );

    // A certified effects digest that cannot match what this transfer produces.
    let bogus_effects_digest = TransactionEffectsDigest::new([255; 32]);
    let executable =
        VerifiedExecutableTransaction::new_from_certificate(certified_transfer_transaction);
    let _ = authority_state.try_execute_immediately(
        &executable,
        ExecutionEnv::new().with_expected_effects_digest(bogus_effects_digest),
        &authority_state.epoch_store_for_testing(),
    );
}

/// The same fork guard also fires on the already-executed fast path: a second
/// `try_execute_immediately` with a wrong expected digest against a transaction
/// whose effects are already committed must panic instead of returning stale
/// effects as if they matched.
#[tokio::test]
#[should_panic(expected = "Unexpected effects digest")]
async fn try_execute_immediately_panics_on_already_executed_digest_mismatch() {
    let (address, key) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(address, object_id), (address, gas_object_id)]).await;
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let certified_transfer_transaction = init_certified_transfer_transaction(
        address,
        &key,
        address,
        object.object_ref(),
        gas_object.object_ref(),
        &authority_state,
    );
    let executable =
        VerifiedExecutableTransaction::new_from_certificate(certified_transfer_transaction);

    // Execute once for real, then re-run with a mismatching expected digest.
    authority_state
        .try_execute_immediately(
            &executable,
            ExecutionEnv::new(),
            &authority_state.epoch_store_for_testing(),
        )
        .unwrap();
    let bogus_effects_digest = TransactionEffectsDigest::new([255; 32]);
    let _ = authority_state.try_execute_immediately(
        &executable,
        ExecutionEnv::new().with_expected_effects_digest(bogus_effects_digest),
        &authority_state.epoch_store_for_testing(),
    );
}

#[tokio::test]
async fn test_handle_confirmation_transaction_ok() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let next_sequence_number =
        Version::lamport_increment([object.version(), gas_object.version()]).unwrap();

    let certified_transfer_transaction = init_certified_transfer_transaction(
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas_object.object_ref(),
        &authority_state,
    );

    let old_account = authority_state.get_object(&object_id).unwrap();

    let signed_effects = authority_state
        .wait_for_certificate_execution(
            &certified_transfer_transaction.clone(),
            &authority_state.epoch_store_for_testing(),
        )
        .await
        .unwrap();
    signed_effects.status().unwrap();
    // Key check: the ownership has changed

    let new_account = authority_state.get_object(&object_id).unwrap();
    assert_eq!(new_account.owner, recipient);
    assert_eq!(next_sequence_number, new_account.version());

    // Check locks are set and archived correctly
    assert!(
        authority_state
            .get_transaction_lock(
                &ObjectReference::new(object_id, 1.into(), old_account.digest()),
                &authority_state.epoch_store_for_testing()
            )
            .is_err()
    );
    assert!(
        authority_state
            .get_transaction_lock(
                &ObjectReference::new(object_id, 2.into(), new_account.digest()),
                &authority_state.epoch_store_for_testing()
            )
            .expect("failed to retrieve transaction lock")
            .is_none()
    );
}

#[tokio::test]
async fn test_handle_confirmation_transaction_idempotent() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let certified_transfer_transaction = init_certified_transfer_transaction(
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas_object.object_ref(),
        &authority_state,
    );

    let effects = authority_state
        .wait_for_certificate_execution(
            &certified_transfer_transaction,
            &authority_state.epoch_store_for_testing(),
        )
        .await
        .unwrap();
    assert_eq!(effects.status(), &ExecutionStatus::Success);

    let signed_effects2 = authority_state
        .wait_for_certificate_execution(
            &certified_transfer_transaction,
            &authority_state.epoch_store_for_testing(),
        )
        .await
        .unwrap();
    assert_eq!(signed_effects2.status(), &ExecutionStatus::Success);

    // this is valid because we're checking the authority state does not change the
    // certificate
    assert_eq!(effects, signed_effects2);

    // Now check the transaction info request is also the same
    let info = authority_state
        .handle_transaction_info_request(TransactionInfoRequest {
            transaction_digest: *certified_transfer_transaction.digest(),
        })
        .await
        .unwrap();

    assert_eq!(info.status.into_effects_for_testing().data(), &effects);
}

#[tokio::test]
async fn test_move_call_mutable_object_not_mutated() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, pkg_ref) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    let effects = create_move_object(
        &pkg_ref.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();
    assert!(effects.status().is_success());
    assert_eq!((effects.created().len(), effects.mutated().len()), (1, 1));
    let ObjectReference {
        object_id: new_object_id1,
        version: seq1,
        ..
    } = *effects.created()[0].reference();

    let effects = create_move_object(
        &pkg_ref.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();
    assert!(effects.status().is_success());
    assert_eq!((effects.created().len(), effects.mutated().len()), (1, 1));
    let ObjectReference {
        object_id: new_object_id2,
        version: seq2,
        ..
    } = *effects.created()[0].reference();

    let gas_version = authority_state
        .get_object(&gas_object_id)
        .unwrap()
        .version();

    let next_object_version = Version::lamport_increment([gas_version, seq1, seq2]).unwrap();

    let effects = call_move(
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
        &pkg_ref.object_id,
        "object_basics",
        "update",
        vec![],
        vec![
            TestCallArg::Object(new_object_id1),
            TestCallArg::Object(new_object_id2),
        ],
    )
    .await
    .unwrap();
    assert!(effects.status().is_success());
    assert_eq!((effects.created().len(), effects.mutated().len()), (0, 3));
    // Verify that both objects' version increased, even though only one object was
    // updated.
    assert_eq!(
        authority_state
            .get_object(&new_object_id1)
            .unwrap()
            .version(),
        next_object_version
    );
    assert_eq!(
        authority_state
            .get_object(&new_object_id2)
            .unwrap()
            .version(),
        next_object_version
    );
}

#[tokio::test]
async fn test_move_call_insufficient_gas() {
    // This test attempts to trigger a transaction execution that would fail due to
    // insufficient gas. We want to ensure that even though the transaction
    // failed to execute, all objects are mutated properly.
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let (recipient, recipient_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_object_id1 = ObjectId::random();
    let gas_object_id2 = ObjectId::random();
    let authority_state = init_state_with_ids(vec![
        (sender, object_id),
        (sender, gas_object_id1),
        (recipient, gas_object_id2),
    ])
    .await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();

    // First execute a transaction successfully to obtain the amount of gas needed
    // for this type of transaction.
    // After this transaction, object_id will be owned by recipient.
    let certified_transfer_transaction = init_certified_transfer_transaction(
        sender,
        &sender_key,
        recipient,
        authority_state.get_object(&object_id).unwrap().object_ref(),
        authority_state
            .get_object(&gas_object_id1)
            .unwrap()
            .object_ref(),
        &authority_state,
    );
    let effects = authority_state
        .wait_for_certificate_execution(
            &certified_transfer_transaction,
            &authority_state.epoch_store_for_testing(),
        )
        .await
        .unwrap();
    let gas_used = effects.gas_cost_summary().net_gas_usage() as u64;
    let kind_of_rebate_to_remove = effects.gas_cost_summary().storage_cost / 2;

    let obj_ref = authority_state.get_object(&object_id).unwrap().object_ref();

    let gas_ref = authority_state
        .get_object(&gas_object_id2)
        .unwrap()
        .object_ref();

    let next_object_version =
        Version::lamport_increment([obj_ref.version, gas_ref.version]).unwrap();

    let gas_used = if gas_used > kind_of_rebate_to_remove {
        if gas_used - kind_of_rebate_to_remove < 2000 {
            2000
        } else {
            gas_used - kind_of_rebate_to_remove
        }
    } else {
        2000
    };
    // Now we try to construct a transaction with a smaller gas budget than
    // required.
    let tx = Transaction::new_transfer(sender, obj_ref, recipient, gas_ref, gas_used - 5, rgp);

    let transaction = to_sender_signed_transaction(tx, &recipient_key);
    let tx_digest = *transaction.digest();
    let signed_effects = send_and_confirm_transaction(&authority_state, transaction)
        .await
        .unwrap()
        .1;
    let effects = signed_effects.into_data();
    assert!(effects.status().is_failure());
    let obj = authority_state.get_object(&object_id).unwrap();
    assert_eq!(obj.previous_transaction, tx_digest);
    assert_eq!(obj.version(), next_object_version);
    assert_eq!(obj.owner, recipient);
}

#[tokio::test]
async fn test_move_call_delete() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, pkg_ref) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    let effects = create_move_object(
        &pkg_ref.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();
    assert!(effects.status().is_success());
    assert_eq!((effects.created().len(), effects.mutated().len()), (1, 1));
    let new_object_id1 = effects.created()[0].reference().object_id;

    let effects = create_move_object(
        &pkg_ref.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();
    assert!(effects.status().is_success());
    assert_eq!((effects.created().len(), effects.mutated().len()), (1, 1));
    let new_object_id2 = effects.created()[0].reference().object_id;

    let effects = call_move(
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
        &pkg_ref.object_id,
        "object_basics",
        "update",
        vec![],
        vec![
            TestCallArg::Object(new_object_id1),
            TestCallArg::Object(new_object_id2),
        ],
    )
    .await
    .unwrap();
    assert!(effects.status().is_success());
    // All mutable objects will appear to be mutated, even if they are not.
    // obj1, obj2 and gas are all mutated here.
    assert_eq!((effects.created().len(), effects.mutated().len()), (0, 3));

    let effects = call_move(
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
        &pkg_ref.object_id,
        "object_basics",
        "delete",
        vec![],
        vec![TestCallArg::Object(new_object_id1)],
    )
    .await
    .unwrap();
    assert!(effects.status().is_success());
    assert_eq!((effects.deleted().len(), effects.mutated().len()), (1, 1));
}

#[tokio::test]
async fn test_get_latest_parent_entry_genesis() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    // There should not be any object with ID zero
    assert!(
        authority_state
            .get_object_or_tombstone(ObjectId::ZERO)
            .is_none()
    );
}

#[tokio::test]
async fn test_get_latest_parent_entry() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, pkg_ref) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    let effects = create_move_object(
        &pkg_ref.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();
    let ObjectReference {
        object_id: new_object_id1,
        version: seq1,
        ..
    } = *effects.created()[0].reference();

    let effects = create_move_object(
        &pkg_ref.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();
    let ObjectReference {
        object_id: new_object_id2,
        version: seq2,
        ..
    } = *effects.created()[0].reference();

    let update_version =
        Version::lamport_increment([seq1, seq2, effects.gas_object().reference().version]).unwrap();

    let effects = call_move(
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
        &pkg_ref.object_id,
        "object_basics",
        "update",
        vec![],
        vec![
            TestCallArg::Object(new_object_id1),
            TestCallArg::Object(new_object_id2),
        ],
    )
    .await
    .unwrap();

    // Check entry for object to be deleted is returned
    let obj_ref = authority_state
        .get_object_or_tombstone(new_object_id1)
        .unwrap();
    assert_eq!(obj_ref.object_id, new_object_id1);
    assert_eq!(obj_ref.version, update_version);

    let delete_version =
        Version::lamport_increment([obj_ref.version, effects.gas_object().reference().version])
            .unwrap();

    let _effects = call_move(
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
        &pkg_ref.object_id,
        "object_basics",
        "delete",
        vec![],
        vec![TestCallArg::Object(new_object_id1)],
    )
    .await
    .unwrap();

    // Test get_latest_parent_entry function

    // The objects just after the gas object also returns None
    let mut x = gas_object_id.as_bytes().to_vec();
    let last_index = x.len() - 1;
    // Prevent overflow
    x[last_index] = u8::MAX - x[last_index];
    let unknown_object_id = ObjectId::from_bytes(x).unwrap();
    assert!(
        authority_state
            .get_object_or_tombstone(unknown_object_id)
            .is_none()
    );

    // Check gas object is returned.
    let obj_ref = authority_state
        .get_object_or_tombstone(gas_object_id)
        .unwrap();
    assert_eq!(obj_ref.object_id, gas_object_id);
    assert_eq!(obj_ref.version, delete_version);

    // Check entry for deleted object is returned
    let obj_ref = authority_state
        .get_object_or_tombstone(new_object_id1)
        .unwrap();
    assert_eq!(obj_ref.object_id, new_object_id1);
    assert_eq!(obj_ref.version, delete_version);
    assert_eq!(obj_ref.digest, ObjectDigest::OBJECT_DELETED);
}

#[tokio::test]
async fn test_account_state_ok() {
    let sender = dbg_addr(1);
    let object_id = dbg_object_id(1);

    let authority_state = init_state_with_object_id(sender, object_id).await;
    authority_state.get_object(&object_id).unwrap();
}

#[tokio::test]
async fn test_account_state_unknown_account() {
    let sender = dbg_addr(1);
    let unknown_address = dbg_object_id(99);
    let authority_state = init_state_with_object_id(sender, ObjectId::random()).await;
    assert!(authority_state.get_object(&unknown_address).is_none());
}

#[tokio::test]
async fn test_authority_persist() {
    async fn init_state(
        genesis: &Genesis,
        authority_key: AuthorityKeyPair,
        store: Arc<AuthorityStore>,
    ) -> Arc<AuthorityState> {
        TestAuthorityBuilder::new()
            .with_genesis_and_keypair(genesis, &authority_key)
            .with_store(store)
            .build()
            .await
    }

    let seed = [1u8; 32];
    let (genesis, authority_key) = init_state_parameters_from_rng(&mut StdRng::from_seed(seed));
    let committee = genesis.committee().unwrap();

    // Create a random directory to store the DB
    let tmp_dir = iota_common::tempdir();
    let path = tmp_dir.path().to_path_buf();

    let (perpetual_tables, historic_objects, historic_ledger, epoch_markers) =
        AuthorityPerpetualTables::open_with_historic_objects(&path, None).unwrap();
    let historic_ledger = Arc::new(historic_ledger);
    // Create an authority
    let store = AuthorityStore::open_with_committee_for_testing(
        Arc::new(perpetual_tables),
        Arc::new(historic_objects),
        historic_ledger.clone(),
        Arc::new(epoch_markers),
        &committee,
        &genesis,
    )
    .await
    .unwrap();
    let authority = init_state(&genesis, authority_key, store).await;

    // Create an object
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let obj = Object::with_id_owner_for_testing(object_id, recipient);

    // Store an object
    authority.insert_genesis_object(obj);

    // Close the authority
    drop(authority);
    // The ledger buckets hold their own reference to the database.
    drop(historic_ledger);

    // TODO: The right fix is to invoke some function on DBMap and release the
    // rocksdb arc references being held in the background thread but this will
    // suffice for now
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // Reopen the same authority with the same path
    let seed = [1u8; 32];
    let (genesis, authority_key) = init_state_parameters_from_rng(&mut StdRng::from_seed(seed));
    let committee = genesis.committee().unwrap();
    let (perpetual_tables, historic_objects, historic_ledger, epoch_markers) =
        AuthorityPerpetualTables::open_with_historic_objects(&path, None).unwrap();
    let store = AuthorityStore::open_with_committee_for_testing(
        Arc::new(perpetual_tables),
        Arc::new(historic_objects),
        Arc::new(historic_ledger),
        Arc::new(epoch_markers),
        &committee,
        &genesis,
    )
    .await
    .unwrap();
    let authority2 = init_state(&genesis, authority_key, store).await;
    let obj2 = authority2.get_object(&object_id).unwrap();

    // Check the object is present
    assert_eq!(obj2.id(), object_id);
    assert_eq!(obj2.owner, recipient);
}

#[tokio::test]
async fn test_idempotent_reversed_confirmation() {
    // In this test we exercise the case where an authority first receive the
    // certificate, and then receive the raw transaction latter. We should still
    // ensure idempotent response and be able to get back the same result.
    let recipient = dbg_addr(2);
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

    let object = Object::with_owner_for_testing(sender);
    let object_ref = object.object_ref();
    let gas_object = Object::with_owner_for_testing(sender);
    let gas_object_ref = gas_object.object_ref();
    let authority_state = init_state_with_objects([object, gas_object]).await;
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();

    let certified_transfer_transaction = init_certified_transfer_transaction(
        sender,
        &sender_key,
        recipient,
        object_ref,
        gas_object_ref,
        &authority_state,
    );
    let result1 = authority_state
        .wait_for_certificate_execution(
            &certified_transfer_transaction,
            &authority_state.epoch_store_for_testing(),
        )
        .await;
    assert!(result1.is_ok());
    let result2 = authority_state
        .handle_transaction(&epoch_store, certified_transfer_transaction.into_unsigned())
        .await;
    assert!(result2.is_ok());
    assert_eq!(
        result1.unwrap(),
        result2
            .unwrap()
            .status
            .into_effects_for_testing()
            .into_data()
    );
}

#[tokio::test]
async fn test_invalid_mutable_clock_parameter() {
    // User transactions that take the singleton Clock object at `0x6` by mutable
    // reference will fail to sign, to prevent transactions bottlenecking on it.
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, package_object_ref) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
    let gas_ref = gas_object.object_ref();

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let tx = Transaction::new_move_call(
        sender,
        package_object_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("use_clock"),
        // type_args
        vec![],
        gas_ref,
        vec![CallArg::CLOCK_MUTABLE],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();

    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();

    let Err(e) = authority_state
        .handle_transaction(&epoch_store, transaction)
        .await
    else {
        panic!("Expected handling transaction to fail due to mutable Clock parameter.");
    };

    assert_eq!(
        UserInputError::try_from(e).unwrap(),
        UserInputError::ImmutableParameterExpected {
            object_id: ObjectId::CLOCK
        }
    );
}

#[tokio::test]
async fn test_invalid_randomness_parameter() {
    // User transactions that take the singleton Randomness object at `0x8` by
    // mutable reference will fail to sign, to prevent transactions
    // bottlenecking on it.
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, package_object_ref) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();

    let init_random_version =
        get_randomness_state_obj_initial_shared_version(authority_state.get_object_store())
            .unwrap();
    let random_mut = CallArg::Shared(SharedObjectReference::new(
        ObjectId::RANDOMNESS_STATE,
        init_random_version,
        true,
    ));

    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
    let gas_ref = gas_object.object_ref();
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();

    let tx = Transaction::new_move_call(
        sender,
        package_object_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("use_random"),
        // type_args
        vec![],
        gas_ref,
        vec![random_mut],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();
    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();

    let Err(e) = authority_state
        .handle_transaction(&epoch_store, transaction)
        .await
    else {
        panic!("Expected handling transaction to fail due to mutable random state object.");
    };
    assert_eq!(
        UserInputError::try_from(e).unwrap(),
        UserInputError::ImmutableParameterExpected {
            object_id: ObjectId::RANDOMNESS_STATE
        }
    );
}

#[tokio::test]
async fn test_invalid_object_ownership() {
    // User transaction that attempts to mutate an object it does not own will fail
    // to sign.
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let invalid_owner = Address::random();

    let recipient = dbg_addr(2);
    let gas_object_id = ObjectId::random();
    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);

    let invalid_ownership_object_id = ObjectId::random();
    let invalid_ownership_object =
        Object::with_id_owner_for_testing(invalid_ownership_object_id, invalid_owner);

    let authority_state =
        init_state_with_objects(vec![gas_object.clone(), invalid_ownership_object.clone()]).await;
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();

    let gas_ref = gas_object.object_ref();
    let invalid_ownership_object_ref = invalid_ownership_object.object_ref();

    let transfer_transaction = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient,
        invalid_ownership_object_ref,
        gas_ref,
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let Err(e) = authority_state
        .handle_transaction(&epoch_store, transfer_transaction.clone())
        .await
    else {
        panic!("Expected handling transaction to fail due to IncorrectUserSignature.");
    };
    assert_eq!(
        UserInputError::try_from(e).unwrap(),
        UserInputError::IncorrectUserSignature {
            error: format!(
                "Object {invalid_ownership_object_id} is owned by account address {invalid_owner}, but given owner/signer address is {sender}"
            )
        }
    );
}

#[tokio::test]
async fn test_valid_immutable_clock_parameter() {
    // User transactions can take an immutable reference of the singleton Clock.
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, package_object_ref) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
    let gas_ref = gas_object.object_ref();

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let tx = Transaction::new_move_call(
        sender,
        package_object_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("use_clock"),
        // type_args
        vec![],
        gas_ref,
        vec![CallArg::CLOCK_IMMUTABLE],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();

    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();
    authority_state
        .handle_transaction(&epoch_store, transaction)
        .await
        .unwrap();
}

#[tokio::test]
async fn test_genesis_iota_system_state_object() {
    // This test verifies that we can read the genesis IotaSystemState object.
    // And its Move layout matches the definition in Rust (so that we can
    // deserialize it).
    let authority_state = TestAuthorityBuilder::new().build().await;
    let wrapper = authority_state.get_object(&ObjectId::SYSTEM_STATE).unwrap();
    assert_eq!(wrapper.version(), Version::from(1));
    let move_object = wrapper.data.as_opt_struct().unwrap();
    let _iota_system_state =
        bcs::from_bytes::<IotaSystemStateWrapper>(move_object.contents()).unwrap();
    assert!(move_object.struct_tag().is_iota_system_state());
    let iota_system_state = authority_state
        .get_iota_system_state_object_for_testing()
        .unwrap();
    assert_eq!(
        &iota_system_state
            .get_current_epoch_committee()
            .committee()
            .clone(),
        authority_state
            .epoch_store_for_testing()
            .committee()
            .as_ref()
    );
}

#[tokio::test]
async fn test_transfer_iota_no_amount() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let gas_object_id = ObjectId::random();
    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
    let init_balance = iota_types::gas::get_gas_balance(&gas_object).unwrap();
    let authority_state = init_state_with_objects(vec![gas_object.clone()]).await;

    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let rgp = epoch_store.reference_gas_price();

    let gas_ref = gas_object.object_ref();
    let tx = Transaction::new_transfer_iota(
        recipient,
        sender,
        None,
        gas_ref,
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    // Make sure transaction handling works as usual.
    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let transaction = epoch_store.verify_transaction(transaction).unwrap();
    authority_state
        .handle_transaction(&epoch_store, transaction.clone())
        .await
        .unwrap();

    let certificate = init_certified_transaction(transaction.into(), &authority_state);
    let effects = authority_state
        .wait_for_certificate_execution(&certificate, &authority_state.epoch_store_for_testing())
        .await
        .unwrap();
    // Check that the transaction was successful, and the gas object is the only
    // mutated object, and got transferred. Also check on its version and new
    // balance.
    assert!(effects.status().is_success());
    assert!(effects.mutated_excluding_gas().is_empty());
    assert!(gas_ref.version < effects.gas_object().reference().version);
    assert_eq!(*effects.gas_object().owner(), Owner::Address(recipient));
    let new_balance =
        iota_types::gas::get_gas_balance(&authority_state.get_object(&gas_object_id).unwrap())
            .unwrap();
    assert_eq!(
        new_balance as i64 + effects.gas_cost_summary().net_gas_usage(),
        init_balance as i64
    );
}

#[tokio::test]
async fn test_transfer_iota_with_amount() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let gas_object_id = ObjectId::random();
    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
    let init_balance = iota_types::gas::get_gas_balance(&gas_object).unwrap();
    let authority_state = init_state_with_objects(vec![gas_object.clone()]).await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();

    let gas_ref = gas_object.object_ref();
    let tx = Transaction::new_transfer_iota(
        recipient,
        sender,
        Some(500),
        gas_ref,
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let certificate = init_certified_transaction(transaction, &authority_state);
    let effects = authority_state
        .wait_for_certificate_execution(&certificate, &authority_state.epoch_store_for_testing())
        .await
        .unwrap();
    // Check that the transaction was successful, the gas object remains in the
    // original owner, and an amount is split out and send to the recipient.
    assert!(effects.status().is_success());
    assert!(effects.mutated_excluding_gas().is_empty());
    assert_eq!(effects.created().len(), 1);
    assert_eq!(*effects.created()[0].owner(), Owner::Address(recipient));
    let new_gas = authority_state
        .get_object(&effects.created()[0].reference().object_id)
        .unwrap();
    assert_eq!(iota_types::gas::get_gas_balance(&new_gas).unwrap(), 500);
    assert!(gas_ref.version < effects.gas_object().reference().version);
    assert_eq!(*effects.gas_object().owner(), Owner::Address(sender));
    let new_balance =
        iota_types::gas::get_gas_balance(&authority_state.get_object(&gas_object_id).unwrap())
            .unwrap();
    assert_eq!(
        new_balance as i64 + effects.gas_cost_summary().net_gas_usage() + 500,
        init_balance as i64
    );
}

#[tokio::test]
async fn test_store_revert_transfer_iota() {
    // This test checks the correctness of revert_state_update in IotaDataStore.
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = Address::random();
    let gas_object_id = ObjectId::random();
    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
    let gas_object_ref = gas_object.object_ref();
    let authority_state = init_state_with_objects(vec![gas_object.clone()]).await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();

    let tx = Transaction::new_transfer_iota(
        recipient,
        sender,
        None,
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let transaction = to_sender_signed_transaction(tx, &sender_key);
    let certificate = init_certified_transaction(transaction, &authority_state);
    let tx_digest = *certificate.digest();
    authority_state
        .wait_for_certificate_execution(&certificate, &authority_state.epoch_store_for_testing())
        .await
        .unwrap();

    let cache = authority_state.get_object_cache_reader();
    let tx_cache = authority_state.get_transaction_cache_reader();
    let reconfig_api = authority_state.get_reconfig_api();
    reconfig_api.revert_state_update(&tx_digest);
    reconfig_api
        .clear_state_end_of_epoch(&authority_state.execution_lock_for_reconfiguration().await);

    assert_eq!(
        cache.get_object(&gas_object_id).unwrap().owner,
        Owner::Address(sender),
    );
    assert_eq!(
        cache
            .get_latest_object_ref_or_tombstone(gas_object_id)
            .unwrap(),
        gas_object_ref
    );
    assert!(!tx_cache.is_tx_already_executed(&tx_digest));
}

fn build_and_commit(
    cache_commit: &Arc<dyn ExecutionCacheCommit>,
    epoch: EpochId,
    txs: &[TransactionDigest],
    checkpoint: CheckpointSequenceNumber,
) {
    let batch = cache_commit.build_db_batch(epoch, checkpoint, txs);
    cache_commit.commit_transaction_outputs(epoch, batch, txs);
}

/// Response-assembling reads find the versions a checkpoint commit moved into
/// the historic buckets. The pre-images are genesis objects, so no cached copy
/// can answer instead.
#[tokio::test]
async fn test_response_reads_resolve_relocated_versions() {
    use iota_types::storage::{ObjectKey, ObjectStore};
    use typed_store::Map;

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;

    let transferred_pre_image = authority_state.get_object(&object_id).unwrap();
    let gas_pre_image = authority_state.get_object(&gas_object_id).unwrap();

    let certificate = init_certified_transfer_transaction(
        sender,
        &sender_key,
        recipient,
        transferred_pre_image.object_ref(),
        gas_pre_image.object_ref(),
        &authority_state,
    );
    let effects = authority_state
        .wait_for_certificate_execution(&certificate, &authority_state.epoch_store_for_testing())
        .await
        .unwrap();
    effects.status().unwrap();

    build_and_commit(
        authority_state.get_cache_commit(),
        authority_state.epoch_store_for_testing().epoch(),
        &[*effects.transaction_digest()],
        0,
    );

    let perpetual = &authority_state.database_for_testing().perpetual_tables;
    for pre_image in [&transferred_pre_image, &gas_pre_image] {
        let key = ObjectKey(pre_image.id(), pre_image.version());
        assert_eq!(
            perpetual.objects.get(&key).unwrap(),
            None,
            "the commit must have moved {key:?} out of the live table"
        );
    }

    // Serves `iota_tryGetPastObject` and the JSON-RPC balance- and
    // object-change assembly.
    let past_object = authority_state
        .get_past_object_read(&object_id, transferred_pre_image.version())
        .unwrap();
    match past_object {
        PastObjectRead::VersionFound(_, object, _) => {
            assert_eq!(object, transferred_pre_image)
        }
        other => panic!("expected the relocated version, got {other:?}"),
    }

    // Serves fullnode execute-transaction responses and validator gRPC
    // responses.
    let input_objects = authority_state
        .get_transaction_input_objects(&effects)
        .unwrap();
    for pre_image in [&transferred_pre_image, &gas_pre_image] {
        assert!(
            input_objects.contains(pre_image),
            "the input objects must carry the relocated {:?}",
            pre_image.id()
        );
    }

    // Serves the gRPC read API, which reads the same pre-images through its
    // own store rather than through `AuthorityState`.
    let grpc_read_store = GrpcReadStore::new(
        authority_state.clone(),
        RocksDbStore::new(
            authority_state.execution_cache_trait_pointers.clone(),
            authority_state.committee_store().clone(),
            authority_state.checkpoint_store.clone(),
        ),
    );
    for pre_image in [&transferred_pre_image, &gas_pre_image] {
        assert_eq!(
            grpc_read_store
                .try_get_object_by_key(&pre_image.id(), pre_image.version())
                .unwrap()
                .as_ref(),
            Some(pre_image),
            "the gRPC read store must serve the relocated version"
        );
    }

    // Serves the JSON-RPC owner, coin and stake reads, which resolve an index
    // row by the version it names, and a commit moves that version before
    // the index update for its checkpoint is written.
    let object_store = authority_state.object_store_with_historic_fallback();
    for pre_image in [&transferred_pre_image, &gas_pre_image] {
        assert_eq!(
            object_store
                .try_get_object_by_key(&pre_image.id(), pre_image.version())
                .unwrap()
                .as_ref(),
            Some(pre_image),
            "the owner reads must serve the relocated version"
        );
    }
    let keys = [&transferred_pre_image, &gas_pre_image]
        .map(|pre_image| ObjectKey(pre_image.id(), pre_image.version()));
    assert_eq!(
        object_store.try_multi_get_objects_by_key(&keys).unwrap(),
        vec![Some(transferred_pre_image), Some(gas_pre_image)],
        "a batched read must serve the relocated versions too"
    );
}

#[tokio::test]
async fn test_store_revert_wrap_move_call() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, object_basics) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let create_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    build_and_commit(
        authority_state.get_cache_commit(),
        authority_state.epoch_store_for_testing().epoch(),
        &[*create_effects.transaction_digest()],
        0,
    );

    assert!(create_effects.status().is_success());
    assert_eq!(create_effects.created().len(), 1);

    let object_v0 = *create_effects.created()[0].reference();

    let wrap_txn = to_sender_signed_transaction(
        Transaction::new_move_call(
            sender,
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("wrap"),
            vec![],
            *create_effects.gas_object().reference(),
            vec![CallArg::ImmutableOrOwned(object_v0)],
            TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
            rgp,
        )
        .unwrap(),
        &sender_key,
    );

    let wrap_cert = init_certified_transaction(wrap_txn, &authority_state);
    let wrap_digest = *wrap_cert.digest();

    let wrap_effects = authority_state
        .wait_for_certificate_execution(&wrap_cert, &authority_state.epoch_store_for_testing())
        .await
        .unwrap();

    assert!(wrap_effects.status().is_success());
    assert_eq!(wrap_effects.created().len(), 1);
    assert_eq!(wrap_effects.wrapped().len(), 1);
    assert_eq!(wrap_effects.wrapped()[0].object_id, object_v0.object_id);

    let wrapper_v0 = *wrap_effects.created()[0].reference();

    let cache = &authority_state.get_object_cache_reader();
    let reconfig_api = authority_state.get_reconfig_api();
    reconfig_api.revert_state_update(&wrap_digest);
    reconfig_api
        .clear_state_end_of_epoch(&authority_state.execution_lock_for_reconfiguration().await);

    // The wrapped object is unwrapped once again (accessible from storage).
    let object = cache.get_object(&object_v0.object_id).unwrap();
    assert_eq!(object.version(), object_v0.version);

    // The wrapper doesn't exist
    assert!(cache.get_object(&wrapper_v0.object_id).is_none());

    // The gas is uncharged
    let gas = cache.get_object(&gas_object_id).unwrap();
    assert_eq!(
        gas.version(),
        create_effects.gas_object().reference().version
    );
}

#[tokio::test]
async fn test_store_revert_unwrap_move_call() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, object_basics) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let create_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    assert!(create_effects.status().is_success());
    assert_eq!(create_effects.created().len(), 1);

    let object_v0 = *create_effects.created()[0].reference();

    let wrap_effects = wrap_object(
        &object_basics.object_id,
        &authority_state,
        &object_v0.object_id,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    build_and_commit(
        authority_state.get_cache_commit(),
        authority_state.epoch_store_for_testing().epoch(),
        &[
            *create_effects.transaction_digest(),
            *wrap_effects.transaction_digest(),
        ],
        0,
    );

    assert!(wrap_effects.status().is_success());
    assert_eq!(wrap_effects.created().len(), 1);
    assert_eq!(wrap_effects.wrapped().len(), 1);
    assert_eq!(wrap_effects.wrapped()[0].object_id, object_v0.object_id);

    let wrapper_v0 = *wrap_effects.created()[0].reference();

    let unwrap_txn = to_sender_signed_transaction(
        Transaction::new_move_call(
            sender,
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("unwrap"),
            vec![],
            *wrap_effects.gas_object().reference(),
            vec![CallArg::ImmutableOrOwned(wrapper_v0)],
            TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
            rgp,
        )
        .unwrap(),
        &sender_key,
    );

    let unwrap_cert = init_certified_transaction(unwrap_txn, &authority_state);
    let unwrap_digest = *unwrap_cert.digest();

    let unwrap_effects = authority_state
        .wait_for_certificate_execution(&unwrap_cert, &authority_state.epoch_store_for_testing())
        .await
        .unwrap();

    assert!(unwrap_effects.status().is_success());
    assert_eq!(unwrap_effects.deleted().len(), 1);
    assert_eq!(unwrap_effects.deleted()[0].object_id, wrapper_v0.object_id);
    assert_eq!(unwrap_effects.unwrapped().len(), 1);
    assert_eq!(
        unwrap_effects.unwrapped()[0].reference().object_id,
        object_v0.object_id
    );

    let cache = &authority_state.get_object_cache_reader();
    let reconfig_api = authority_state.get_reconfig_api();

    reconfig_api.revert_state_update(&unwrap_digest);
    reconfig_api
        .clear_state_end_of_epoch(&authority_state.execution_lock_for_reconfiguration().await);

    // The unwrapped object is wrapped once again
    assert!(cache.get_object(&object_v0.object_id).is_none());

    // The wrapper exists
    let wrapper = cache.get_object(&wrapper_v0.object_id).unwrap();
    assert_eq!(wrapper.version(), wrapper_v0.version);

    // The gas is uncharged
    let gas = cache.get_object(&gas_object_id).unwrap();
    assert_eq!(gas.version(), wrap_effects.gas_object().reference().version);
}

#[tokio::test]
async fn test_store_get_dynamic_object() {
    let (_, fields) = create_and_retrieve_df_info(&Identifier::from_static("add_ofield")).await;
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].type_, DynamicFieldType::DynamicObject);
}

#[tokio::test]
async fn test_store_get_dynamic_field() {
    let (_, fields) = create_and_retrieve_df_info(&Identifier::from_static("add_field")).await;

    assert_eq!(fields.len(), 1);
    assert!(matches!(fields[0].type_, DynamicFieldType::DynamicField));
    assert_eq!(json!(true), fields[0].name.value);
    assert_eq!(TypeTag::Bool, fields[0].name.type_tag)
}

/// `AuthorityState::get_owner_objects` returns exactly the sender's
/// address-owned objects, not the object-owned field.
#[tokio::test]
async fn test_owner_objects_queryable_through_authority_state() {
    let (authority_state, outer_id, gas_object_id, sender, fields) =
        create_and_retrieve_df(&Identifier::from_static("add_field")).await;

    let mut owned: Vec<_> = authority_state
        .get_owner_objects(sender, None, 50, None, usize::MAX)
        .unwrap()
        .0
        .iter()
        .map(|(object, _)| object.id())
        .collect();
    owned.sort();
    let mut expected = vec![gas_object_id, outer_id];
    expected.sort();
    assert_eq!(
        owned, expected,
        "the sender's objects must be served through the owner index"
    );
    assert!(
        !owned.contains(&fields[0].object_id),
        "the object-owned field must not appear under the sender"
    );
}

/// `AuthorityState::get_dynamic_fields` returns one entry per index row, with
/// `None` for a field that no longer resolves, so page sizes and cursors hold.
#[tokio::test]
async fn test_get_dynamic_fields_returns_one_entry_per_index_row() {
    use typed_store::Map;

    let authority_state = TestAuthorityBuilder::new().build().await;
    let indexes = authority_state.rpc_indexes_store.clone().unwrap();

    let parent = ObjectId::random();
    // Index rows whose objects do not exist: unresolvable fields.
    let mut ids: Vec<ObjectId> = (0..3).map(|_| ObjectId::random()).collect();
    ids.sort();
    for field_id in &ids {
        indexes
            .tables()
            .dynamic_field
            .insert(
                &iota_types::storage::DynamicFieldKey::new(parent, *field_id),
                &(),
            )
            .unwrap();
    }

    let rows = authority_state.get_dynamic_fields(parent, None, 2).unwrap();
    assert_eq!(
        rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        ids[..2],
        "each index row must occupy one slot, resolvable or not"
    );
    assert!(rows.iter().all(|(_, info)| info.is_none()));

    // The cursor continues from the last returned row.
    let rows = authority_state
        .get_dynamic_fields(parent, Some(ids[1]), 2)
        .unwrap();
    assert_eq!(rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(), ids[2..]);
}

/// A node with executed checkpoints but no index database, as after a
/// formal-snapshot restore, rebuilds the RPC indexes on open.
#[tokio::test]
async fn test_rpc_index_rebuild_on_open() {
    let authority_state = TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;

    let owner = dbg_addr(1);
    let gas_object = Object::with_id_owner_for_testing(ObjectId::random(), owner);
    authority_state.insert_genesis_objects(std::slice::from_ref(&gas_object));

    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();

    let index_dir = iota_common::tempdir();
    let index_store = crate::rpc_indexes::RpcIndexesStore::new(
        index_dir.path().to_path_buf(),
        None,
        &prometheus_filtered::Registry::default(),
        std::collections::BTreeSet::from([crate::rpc_indexes::IndexGroup::JsonRpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
    )
    .await
    .unwrap();

    // The live-object scan finished before the open returned: the object
    // that is in no local checkpoint is already indexed.
    let owned: Vec<_> = index_store
        .get_owner_objects(
            owner,
            None,
            10,
            None,
            usize::MAX,
            authority_state.get_object_store().as_ref(),
        )
        .unwrap()
        .0;
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].0.id(), gas_object.id());
    let balance = index_store
        .get_balance(owner, TypeTag::from(StructTag::new_gas()))
        .unwrap();
    assert_eq!(balance.num_coins, 1);

    // The background history replay indexes the genesis transaction.
    index_store.wait_for_history_backfill_for_testing().await;
    let genesis_contents = checkpoint_store
        .get_checkpoint_contents(&genesis_checkpoint.contents_digest)
        .unwrap()
        .unwrap();
    let genesis_tx_digest = genesis_contents.iter().next().unwrap().transaction;
    assert_eq!(
        index_store.lookup_digest(&genesis_tx_digest).unwrap(),
        Some(0)
    );
}

/// History replay needs no objects, so it covers checkpoints whose object
/// versions have expired.
#[tokio::test]
async fn test_rpc_index_rebuild_replays_object_pruned_checkpoints() {
    use typed_store::Map;

    let authority_state = TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;

    let owner = dbg_addr(1);
    let gas_object = Object::with_id_owner_for_testing(ObjectId::random(), owner);
    authority_state.insert_genesis_objects(std::slice::from_ref(&gas_object));

    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();

    // Delete a genesis output object, as an expired bucket would.
    let genesis_contents = checkpoint_store
        .get_checkpoint_contents(&genesis_checkpoint.contents_digest)
        .unwrap()
        .unwrap();
    let genesis_digests = genesis_contents.iter().next().unwrap();
    let genesis_effects = authority_state
        .database_for_testing()
        .get_effects(&genesis_digests.effects)
        .unwrap()
        .unwrap();
    let pruned_ref = *genesis_effects.created()[0].reference();
    authority_state
        .database_for_testing()
        .perpetual_tables
        .objects
        .remove(&iota_types::storage::ObjectKey(
            pruned_ref.object_id,
            pruned_ref.version,
        ))
        .unwrap();

    let index_dir = iota_common::tempdir();
    let index_store = crate::rpc_indexes::RpcIndexesStore::new(
        index_dir.path().to_path_buf(),
        None,
        &prometheus_filtered::Registry::default(),
        std::collections::BTreeSet::from([crate::rpc_indexes::IndexGroup::JsonRpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
    )
    .await
    .unwrap();

    index_store.wait_for_history_backfill_for_testing().await;
    let genesis_tx_digest = genesis_digests.transaction;
    assert_eq!(
        index_store.lookup_digest(&genesis_tx_digest).unwrap(),
        Some(0)
    );

    let owned: Vec<_> = index_store
        .get_owner_objects(
            owner,
            None,
            10,
            None,
            usize::MAX,
            authority_state.get_object_store().as_ref(),
        )
        .unwrap()
        .0;
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].0.id(), gas_object.id());
}

/// History replay skips checkpoints below the pruned watermark, while the
/// live-object scan still covers the live state.
#[tokio::test]
async fn test_rpc_index_rebuild_skips_contents_pruned_checkpoints() {
    let authority_state = TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;

    let owner = dbg_addr(1);
    let gas_object = Object::with_id_owner_for_testing(ObjectId::random(), owner);
    authority_state.insert_genesis_objects(std::slice::from_ref(&gas_object));

    let checkpoint_store = &authority_state.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();
    checkpoint_store
        .update_highest_pruned_checkpoint(&genesis_checkpoint)
        .unwrap();

    let index_dir = iota_common::tempdir();
    let index_store = crate::rpc_indexes::RpcIndexesStore::new(
        index_dir.path().to_path_buf(),
        None,
        &prometheus_filtered::Registry::default(),
        std::collections::BTreeSet::from([crate::rpc_indexes::IndexGroup::JsonRpc]),
        Some(128),
        None,
        &authority_state.database_for_testing(),
        checkpoint_store,
        Default::default(),
    )
    .await
    .unwrap();

    index_store.wait_for_history_backfill_for_testing().await;
    let genesis_contents = checkpoint_store
        .get_checkpoint_contents(&genesis_checkpoint.contents_digest)
        .unwrap()
        .unwrap();
    let genesis_tx_digest = genesis_contents.iter().next().unwrap().transaction;
    assert_eq!(index_store.lookup_digest(&genesis_tx_digest).unwrap(), None);

    let owned: Vec<_> = index_store
        .get_owner_objects(
            owner,
            None,
            10,
            None,
            usize::MAX,
            authority_state.get_object_store().as_ref(),
        )
        .unwrap()
        .0;
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].0.id(), gas_object.id());
}

/// Runs an executed transaction through the per-checkpoint RPC indexing
/// path, as the checkpoint executor does after executing a checkpoint.
fn rpc_index_transaction(
    authority_state: &AuthorityState,
    checkpoint_seq: CheckpointSequenceNumber,
    transaction: TransactionEnvelope,
    effects: TransactionEffects,
) {
    let events = effects.events_digest().map(|_| {
        authority_state
            .get_transaction_events(effects.transaction_digest())
            .unwrap()
    });
    let input_objects = authority_state
        .get_transaction_input_objects(&effects)
        .unwrap();
    let output_objects = authority_state
        .get_transaction_output_objects(&effects)
        .unwrap();

    let epoch_store = authority_state.epoch_store_for_testing();
    let checkpoint_data = CheckpointData {
        checkpoint_summary: crate::test_utils::executed_checkpoint(
            epoch_store.epoch(),
            checkpoint_seq,
        )
        .into_inner(),
        checkpoint_contents: CheckpointContents::new_with_digests_only_for_tests([
            ExecutionDigests::new(*effects.transaction_digest(), effects.digest()),
        ]),
        transactions: vec![CheckpointTransaction {
            transaction,
            effects,
            events,
            input_objects,
            output_objects,
        }],
    };

    let rpc_indexes_store = authority_state.rpc_indexes_store.as_ref().unwrap();
    rpc_indexes_store
        .index_checkpoint(&checkpoint_data)
        .unwrap();
    rpc_indexes_store
        .commit_update_for_checkpoint(checkpoint_seq)
        .unwrap();
}

async fn create_and_retrieve_df_info(function: &Identifier) -> (Address, Vec<DynamicFieldInfo>) {
    let (_, _, _, sender, fields) = create_and_retrieve_df(function).await;
    (sender, fields)
}

async fn create_and_retrieve_df(
    function: &Identifier,
) -> (
    Arc<AuthorityState>,
    ObjectId,
    ObjectId,
    Address,
    Vec<DynamicFieldInfo>,
) {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, object_basics) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let create_outer_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    assert!(
        create_outer_effects.status().is_success(),
        "{create_outer_effects:?}"
    );
    assert_eq!(create_outer_effects.created().len(), 1);

    let create_inner_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    assert!(create_inner_effects.status().is_success());
    assert_eq!(create_inner_effects.created().len(), 1);

    let outer_v0 = *create_outer_effects.created()[0].reference();
    let inner_v0 = *create_inner_effects.created()[0].reference();

    let add_txn = to_sender_signed_transaction(
        Transaction::new_move_call(
            sender,
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            function.to_owned(),
            vec![],
            *create_inner_effects.gas_object().reference(),
            vec![
                CallArg::ImmutableOrOwned(outer_v0),
                CallArg::ImmutableOrOwned(inner_v0),
            ],
            TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
            rgp,
        )
        .unwrap(),
        &sender_key,
    );

    let add_cert = init_certified_transaction(add_txn.clone(), &authority_state);

    let add_effects = authority_state
        .execute_for_test(&add_cert, ExecutionEnv::new())
        .0
        .into_message();

    assert!(
        add_effects.status().is_success(),
        "{:?}",
        add_effects.status()
    );
    assert_eq!(add_effects.created().len(), 1);

    rpc_index_transaction(&authority_state, 0, add_txn, add_effects);

    let fields = authority_state
        .get_dynamic_fields(outer_v0.object_id, None, usize::MAX)
        .unwrap()
        .into_iter()
        .filter_map(|x| x.1)
        .collect();
    (
        authority_state,
        outer_v0.object_id,
        gas_object_id,
        sender,
        fields,
    )
}

/// `get_dynamic_field_object_id` resolves a dynamic object field to the value
/// object's id, also when given the wrapped name type, and a plain dynamic
/// field to the `Field` object's id.
#[tokio::test]
async fn test_dynamic_object_field_lookup_with_wrapped_name_type() {
    let (authority_state, parent, _, _, fields) =
        create_and_retrieve_df(&Identifier::from_static("add_ofield_with_address_name")).await;
    assert_eq!(fields.len(), 1);
    let value_object_id = fields[0].object_id;
    let name_type = fields[0].name.type_tag.clone();

    let id = authority_state
        .get_dynamic_field_object_id(parent, name_type.clone(), &fields[0].bcs_name)
        .unwrap();
    assert_eq!(id, Some(value_object_id));

    let wrapped_name_type = TypeTag::Struct(Box::new(
        DynamicFieldInfo::dynamic_object_field_wrapper(name_type),
    ));
    let id = authority_state
        .get_dynamic_field_object_id(parent, wrapped_name_type, &fields[0].bcs_name)
        .unwrap();
    assert_eq!(id, Some(value_object_id));

    // A plain dynamic field's id is the `Field` object's own.
    let (authority_state, parent, _, _, fields) =
        create_and_retrieve_df(&Identifier::from_static("add_field_with_address_name")).await;
    assert_eq!(fields.len(), 1);
    let id = authority_state
        .get_dynamic_field_object_id(parent, fields[0].name.type_tag.clone(), &fields[0].bcs_name)
        .unwrap();
    assert_eq!(id, Some(fields[0].object_id));
}

#[tokio::test]
async fn test_dynamic_field_struct_name_parsing() {
    let (_, fields) =
        create_and_retrieve_df_info(&Identifier::from_static("add_field_with_struct_name")).await;

    assert_eq!(fields.len(), 1);
    assert!(matches!(fields[0].type_, DynamicFieldType::DynamicField));
    assert_eq!(json!({"name_str": "Test Name"}), fields[0].name.value);
    assert_eq!(
        TypeTag::from_str("0x0::object_basics::Name").unwrap(),
        fields[0].name.type_tag
    )
}

#[tokio::test]
async fn test_dynamic_field_bytearray_name_parsing() {
    let (_, fields) =
        create_and_retrieve_df_info(&Identifier::from_static("add_field_with_bytearray_name"))
            .await;

    assert_eq!(fields.len(), 1);
    assert!(matches!(fields[0].type_, DynamicFieldType::DynamicField));
    assert_eq!(
        TypeTag::from_str("vector<u8>").unwrap(),
        fields[0].name.type_tag
    );
    assert_eq!(json!("Test Name".as_bytes()), fields[0].name.value);
}

#[tokio::test]
async fn test_dynamic_field_address_name_parsing() {
    let (sender, fields) =
        create_and_retrieve_df_info(&Identifier::from_static("add_field_with_address_name")).await;

    assert_eq!(fields.len(), 1);
    assert!(matches!(fields[0].type_, DynamicFieldType::DynamicField));
    assert_eq!(
        TypeTag::from_str("address").unwrap(),
        fields[0].name.type_tag
    );
    assert_eq!(json!(sender), fields[0].name.value);
}

#[tokio::test]
async fn test_dynamic_object_field_struct_name_parsing() {
    let (_, fields) =
        create_and_retrieve_df_info(&Identifier::from_static("add_ofield_with_struct_name")).await;

    assert_eq!(fields.len(), 1);
    assert!(matches!(fields[0].type_, DynamicFieldType::DynamicObject));
    assert_eq!(json!({"name_str": "Test Name"}), fields[0].name.value);
    assert_eq!(
        TypeTag::from_str("0x0::object_basics::Name").unwrap(),
        fields[0].name.type_tag
    )
}

#[tokio::test]
async fn test_dynamic_object_field_bytearray_name_parsing() {
    let (_, fields) =
        create_and_retrieve_df_info(&Identifier::from_static("add_ofield_with_bytearray_name"))
            .await;

    assert_eq!(fields.len(), 1);
    assert!(matches!(fields[0].type_, DynamicFieldType::DynamicObject));
    assert_eq!(
        TypeTag::from_str("vector<u8>").unwrap(),
        fields[0].name.type_tag
    );
    assert_eq!(json!("Test Name".as_bytes()), fields[0].name.value);
}

#[tokio::test]
async fn test_dynamic_object_field_address_name_parsing() {
    let (sender, fields) =
        create_and_retrieve_df_info(&Identifier::from_static("add_ofield_with_address_name")).await;

    assert_eq!(fields.len(), 1);
    assert!(matches!(fields[0].type_, DynamicFieldType::DynamicObject));
    assert_eq!(
        TypeTag::from_str("address").unwrap(),
        fields[0].name.type_tag
    );
    assert_eq!(json!(sender), fields[0].name.value);
}

/// Serves several versions of the same object, the highest as the live one.
struct VersionedObjects(Vec<Object>);

impl iota_types::storage::ObjectStore for VersionedObjects {
    fn try_get_object(
        &self,
        object_id: &ObjectId,
    ) -> iota_types::storage::error::Result<Option<Object>> {
        Ok(self
            .0
            .iter()
            .filter(|o| o.id() == *object_id)
            .max_by_key(|o| o.version())
            .cloned())
    }

    fn try_get_object_by_key(
        &self,
        object_id: &ObjectId,
        version: iota_types::base_types::VersionNumber,
    ) -> iota_types::storage::error::Result<Option<Object>> {
        Ok(self
            .0
            .iter()
            .find(|o| o.id() == *object_id && o.version() == version)
            .cloned())
    }
}

/// A dynamic object field resolves to its child's latest version, and to
/// nothing when the child is gone.
#[tokio::test]
async fn test_dynamic_object_field_child_is_read_at_its_latest_version() {
    use iota_sdk_types::ObjectData;
    use iota_types::object::MoveStructExt;

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, object_basics) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let create_outer_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();
    let create_inner_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();
    let outer_v0 = *create_outer_effects.created()[0].reference();
    let inner_v0 = *create_inner_effects.created()[0].reference();

    let add_txn = to_sender_signed_transaction(
        Transaction::new_move_call(
            sender,
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("add_ofield"),
            vec![],
            *create_inner_effects.gas_object().reference(),
            vec![
                CallArg::ImmutableOrOwned(outer_v0),
                CallArg::ImmutableOrOwned(inner_v0),
            ],
            TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
            rgp,
        )
        .unwrap(),
        &sender_key,
    );
    let add_cert = init_certified_transaction(add_txn, &authority_state);
    let add_effects = authority_state
        .execute_for_test(&add_cert, ExecutionEnv::new())
        .0
        .into_message();
    assert!(add_effects.status().is_success());

    let wrapper = authority_state
        .get_object(&add_effects.created()[0].reference().object_id)
        .unwrap();
    let child = authority_state.get_object(&inner_v0.object_id).unwrap();

    let epoch_store = authority_state.epoch_store_for_testing();
    let mut layout_resolver = epoch_store.executor().type_layout_resolver(Box::new(
        authority_state.get_backing_package_store().clone(),
    ));
    let resolve =
        |object_store: &dyn iota_types::storage::ObjectStore,
         layout_resolver: &mut dyn iota_types::layout_resolver::LayoutResolver| {
            crate::rpc_indexes::jsonrpc_api::try_create_dynamic_field_info(
                &wrapper,
                object_store,
                layout_resolver,
            )
            .unwrap()
        };

    let info = resolve(
        authority_state.get_object_store().as_ref(),
        layout_resolver.as_mut(),
    )
    .unwrap();
    assert!(matches!(info.type_, DynamicFieldType::DynamicObject));
    assert_eq!(info.object_id, inner_v0.object_id);
    assert_eq!(info.version, child.version());

    // `borrow_mut` leaves the wrapper at its old version.
    let mut mutated_child = child.clone();
    let bumped = child.version().next().unwrap();
    match &mut mutated_child.data {
        ObjectData::Struct(move_object) => move_object.increment_version_to(bumped),
        _ => panic!("the child must be a move object"),
    }
    let both_versions = VersionedObjects(vec![child, mutated_child]);
    let info = resolve(&both_versions, layout_resolver.as_mut()).unwrap();
    assert_eq!(
        info.version, bumped,
        "the child must be read at its latest version, not the wrapper's"
    );

    assert!(resolve(&VersionedObjects(vec![]), layout_resolver.as_mut()).is_none());
}

#[tokio::test]
async fn test_store_revert_add_ofield() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, object_basics) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let create_outer_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    assert!(create_outer_effects.status().is_success());
    assert_eq!(create_outer_effects.created().len(), 1);

    let create_inner_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    assert!(create_inner_effects.status().is_success());
    assert_eq!(create_inner_effects.created().len(), 1);

    let outer_v0 = *create_outer_effects.created()[0].reference();
    let inner_v0 = *create_inner_effects.created()[0].reference();

    build_and_commit(
        authority_state.get_cache_commit(),
        authority_state.epoch_store_for_testing().epoch(),
        &[
            *create_outer_effects.transaction_digest(),
            *create_inner_effects.transaction_digest(),
        ],
        0,
    );

    let add_txn = to_sender_signed_transaction(
        Transaction::new_move_call(
            sender,
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("add_ofield"),
            vec![],
            *create_inner_effects.gas_object().reference(),
            vec![
                CallArg::ImmutableOrOwned(outer_v0),
                CallArg::ImmutableOrOwned(inner_v0),
            ],
            TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
            rgp,
        )
        .unwrap(),
        &sender_key,
    );

    let add_cert = init_certified_transaction(add_txn, &authority_state);
    let add_digest = *add_cert.digest();

    let add_effects = authority_state
        .wait_for_certificate_execution(&add_cert, &authority_state.epoch_store_for_testing())
        .await
        .unwrap();

    assert!(add_effects.status().is_success());
    assert_eq!(add_effects.created().len(), 1);

    let field_v0 = *add_effects.created()[0].reference();
    let outer_v1 = find_by_id(&add_effects.mutated(), outer_v0.object_id).unwrap();
    let inner_v1 = find_by_id(&add_effects.mutated(), inner_v0.object_id).unwrap();

    let cache = authority_state.get_object_cache_reader();
    let reconfig_api = &authority_state.get_reconfig_api();

    let outer = cache.get_object(&outer_v0.object_id).unwrap();
    assert_eq!(outer.version(), outer_v1.version);

    let field = cache.get_object(&field_v0.object_id).unwrap();
    assert_eq!(field.owner, Owner::Object(outer_v0.object_id));

    let inner = cache.get_object(&inner_v0.object_id).unwrap();
    assert_eq!(inner.version(), inner_v1.version);
    assert_eq!(inner.owner, Owner::Object(field_v0.object_id));

    reconfig_api.revert_state_update(&add_digest);

    reconfig_api
        .clear_state_end_of_epoch(&authority_state.execution_lock_for_reconfiguration().await);

    let outer = cache.get_object(&outer_v0.object_id).unwrap();
    assert_eq!(outer.version(), outer_v0.version);

    // Field no longer exists
    assert!(cache.get_object(&field_v0.object_id).is_none());

    let inner = cache.get_object(&inner_v0.object_id).unwrap();
    assert_eq!(inner.version(), inner_v0.version);
    assert_eq!(inner.owner, Owner::Address(sender));
}

#[tokio::test]
async fn test_store_revert_remove_ofield() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (authority_state, object_basics) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_object_id)]).await;

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let create_outer_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    assert!(create_outer_effects.status().is_success());
    assert_eq!(create_outer_effects.created().len(), 1);

    let create_inner_effects = create_move_object(
        &object_basics.object_id,
        &authority_state,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    assert!(create_inner_effects.status().is_success());
    assert_eq!(create_inner_effects.created().len(), 1);

    let outer_v0 = *create_outer_effects.created()[0].reference();
    let inner_v0 = *create_inner_effects.created()[0].reference();

    let add_effects = add_ofield(
        &object_basics.object_id,
        &authority_state,
        &outer_v0.object_id,
        &inner_v0.object_id,
        &gas_object_id,
        &sender,
        &sender_key,
    )
    .await
    .unwrap();

    assert!(add_effects.status().is_success());
    assert_eq!(add_effects.created().len(), 1);

    build_and_commit(
        authority_state.get_cache_commit(),
        authority_state.epoch_store_for_testing().epoch(),
        &[
            *create_outer_effects.transaction_digest(),
            *create_inner_effects.transaction_digest(),
            *add_effects.transaction_digest(),
        ],
        0,
    );

    let field_v0 = *add_effects.created()[0].reference();
    let outer_v1 = find_by_id(&add_effects.mutated(), outer_v0.object_id).unwrap();
    let inner_v1 = find_by_id(&add_effects.mutated(), inner_v0.object_id).unwrap();

    let remove_ofield_txn = to_sender_signed_transaction(
        Transaction::new_move_call(
            sender,
            object_basics.object_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("remove_ofield"),
            vec![],
            *add_effects.gas_object().reference(),
            vec![CallArg::ImmutableOrOwned(outer_v1)],
            TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
            rgp,
        )
        .unwrap(),
        &sender_key,
    );

    let remove_ofield_cert = init_certified_transaction(remove_ofield_txn, &authority_state);
    let remove_ofield_digest = *remove_ofield_cert.digest();

    let remove_effects = authority_state
        .wait_for_certificate_execution(
            &remove_ofield_cert,
            &authority_state.epoch_store_for_testing(),
        )
        .await
        .unwrap();

    assert!(remove_effects.status().is_success());
    let outer_v2 = find_by_id(&remove_effects.mutated(), outer_v0.object_id).unwrap();
    let inner_v2 = find_by_id(&remove_effects.mutated(), inner_v0.object_id).unwrap();

    let cache = &authority_state.get_object_cache_reader();
    let reconfig_api = &authority_state.get_reconfig_api();

    let outer = cache.get_object(&outer_v0.object_id).unwrap();
    assert_eq!(outer.version(), outer_v2.version);

    let inner = cache.get_object(&inner_v0.object_id).unwrap();
    assert_eq!(inner.owner, Owner::Address(sender));
    assert_eq!(inner.version(), inner_v2.version);

    reconfig_api.revert_state_update(&remove_ofield_digest);
    reconfig_api
        .clear_state_end_of_epoch(&authority_state.execution_lock_for_reconfiguration().await);

    let outer = cache.get_object(&outer_v0.object_id).unwrap();
    assert_eq!(outer.version(), outer_v1.version);

    let field = cache.get_object(&field_v0.object_id).unwrap();
    assert_eq!(field.owner, Owner::Object(outer_v0.object_id));

    let inner = cache.get_object(&inner_v0.object_id).unwrap();
    assert_eq!(inner.owner, Owner::Object(field_v0.object_id));
    assert_eq!(inner.version(), inner_v1.version);
}

#[tokio::test]
async fn test_iter_live_object_set() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let receiver = Address::random();
    let gas = ObjectId::random();
    let obj_id = ObjectId::random();
    let authority = init_state_with_ids(vec![(sender, gas), (sender, obj_id)]).await;
    let starting_live_set: HashSet<_> = authority
        .iter_live_object_set_for_testing()
        .filter_map(|object| {
            let id = object.object_id();
            if id != gas && id != obj_id {
                Some(id)
            } else {
                None
            }
        })
        .collect();

    let gas_obj = authority.get_object(&gas).unwrap();
    let obj = authority.get_object(&obj_id).unwrap();

    let certified_transfer_transaction = init_certified_transfer_transaction(
        sender,
        &sender_key,
        receiver,
        obj.object_ref(),
        gas_obj.object_ref(),
        &authority,
    );
    authority
        .wait_for_certificate_execution(
            &certified_transfer_transaction,
            &authority.epoch_store_for_testing(),
        )
        .await
        .unwrap();

    let (package, upgrade_cap) = build_and_publish_test_package_with_upgrade_cap(
        &authority,
        &sender,
        &sender_key,
        &gas,
        "object_wrapping",
        // with_unpublished_deps
        false,
    )
    .await;

    // Create a Child object.
    let effects = call_move(
        &authority,
        &gas,
        &sender,
        &sender_key,
        &package.object_id,
        "object_wrapping",
        "create_child",
        vec![],
        vec![],
    )
    .await
    .unwrap();
    assert!(
        matches!(effects.status(), ExecutionStatus::Success),
        "{:?}",
        effects.status()
    );
    let child_object_ref = *effects.created()[0].reference();

    // Create a Parent object, by wrapping the child object.
    let effects = call_move(
        &authority,
        &gas,
        &sender,
        &sender_key,
        &package.object_id,
        "object_wrapping",
        "create_parent",
        vec![],
        vec![TestCallArg::Object(child_object_ref.object_id)],
    )
    .await
    .unwrap();
    assert!(
        matches!(effects.status(), ExecutionStatus::Success),
        "{:?}",
        effects.status()
    );
    // Child object is wrapped, Parent object is created().
    assert_eq!(
        (
            effects.created().len(),
            effects.deleted().len(),
            effects.wrapped().len()
        ),
        (1, 0, 1)
    );

    let parent_object_ref = *effects.created()[0].reference();

    // Extract the child out of the parent.
    let effects = call_move(
        &authority,
        &gas,
        &sender,
        &sender_key,
        &package.object_id,
        "object_wrapping",
        "extract_child",
        vec![],
        vec![TestCallArg::Object(parent_object_ref.object_id)],
    )
    .await
    .unwrap();
    assert!(
        matches!(effects.status(), ExecutionStatus::Success),
        "{:?}",
        effects.status()
    );

    // Make sure that version increments again when unwrapped.
    let child_object_ref = *effects.unwrapped()[0].reference();

    // Wrap the child to the parent again.
    let effects = call_move(
        &authority,
        &gas,
        &sender,
        &sender_key,
        &package.object_id,
        "object_wrapping",
        "set_child",
        vec![],
        vec![
            TestCallArg::Object(parent_object_ref.object_id),
            TestCallArg::Object(child_object_ref.object_id),
        ],
    )
    .await
    .unwrap();
    assert!(
        matches!(effects.status(), ExecutionStatus::Success),
        "{:?}",
        effects.status()
    );
    let parent_object_ref = *effects.mutated_excluding_gas().first().unwrap().reference();

    // Now delete the parent object, which will in turn delete the child object.
    let effects = call_move(
        &authority,
        &gas,
        &sender,
        &sender_key,
        &package.object_id,
        "object_wrapping",
        "delete_parent",
        vec![],
        vec![TestCallArg::Object(parent_object_ref.object_id)],
    )
    .await
    .unwrap();
    assert!(
        matches!(effects.status(), ExecutionStatus::Success),
        "{:?}",
        effects.status()
    );

    check_live_set(
        &authority,
        &starting_live_set,
        &[
            (package.object_id, package.version),
            (gas, Version::from_u64(8)),
            (obj_id, Version::from_u64(2)),
            (upgrade_cap.object_id, upgrade_cap.version),
        ],
    );
}

// helpers

#[cfg(test)]
fn check_live_set(
    authority: &AuthorityState,
    ignore: &HashSet<ObjectId>,
    expected_live_set: &[(ObjectId, Version)],
) {
    let mut expected: Vec<_> = expected_live_set.into();
    expected.sort();

    let actual: Vec<_> = authority
        .iter_live_object_set_for_testing()
        .filter_map(|object| {
            let id = object.object_id();
            if ignore.contains(&id) {
                None
            } else {
                Some((id, object.version()))
            }
        })
        .collect();

    assert_eq!(actual, expected);
}

#[cfg(test)]
pub fn find_by_id(fx: &[OwnedObjectReference], id: ObjectId) -> Option<ObjectReference> {
    fx.iter()
        .find_map(|owned| (owned.reference().object_id == id).then_some(*owned.reference()))
}

#[cfg(test)]
pub async fn init_state_with_objects_and_object_basics<I: IntoIterator<Item = Object>>(
    objects: I,
) -> (Arc<AuthorityState>, ObjectReference) {
    let state = TestAuthorityBuilder::new().build().await;
    for obj in objects {
        state.insert_genesis_object(obj);
    }
    publish_object_basics(state).await
}

#[cfg(test)]
pub async fn init_state_with_ids_and_object_basics<I: IntoIterator<Item = (Address, ObjectId)>>(
    objects: I,
) -> (Arc<AuthorityState>, ObjectReference) {
    let state = TestAuthorityBuilder::new().build().await;
    for (address, object_id) in objects {
        let obj = Object::with_id_owner_for_testing(object_id, address);
        state.insert_genesis_object(obj);
    }
    publish_object_basics(state).await
}

pub async fn publish_object_basics(
    state: Arc<AuthorityState>,
) -> (Arc<AuthorityState>, ObjectReference) {
    use iota_move_build::BuildConfig;

    // add object_basics package object to genesis, since lots of test use it
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("src/unit_tests/data/object_basics");
    let modules: Vec<_> = BuildConfig::new_for_testing()
        .build(&path)
        .unwrap()
        .get_modules()
        .cloned()
        .collect();
    let digest = TransactionDigest::GENESIS_MARKER;
    let pkg = Object::new_package_for_testing(
        &modules,
        digest,
        BuiltInFramework::genesis_move_packages(),
    )
    .unwrap();
    let pkg_ref = pkg.object_ref();
    state.insert_genesis_object(pkg);
    (state, pkg_ref)
}

#[cfg(test)]
pub async fn init_state_with_ids_and_object_basics_with_fullnode<
    I: IntoIterator<Item = (Address, ObjectId)>,
>(
    objects: I,
) -> (Arc<AuthorityState>, Arc<AuthorityState>, ObjectReference) {
    use std::path::PathBuf;

    use iota_move_build::BuildConfig;

    let (validator, fullnode) = init_state_validator_with_fullnode().await;
    for (address, object_id) in objects {
        let obj = Object::with_id_owner_for_testing(object_id, address);
        validator.insert_genesis_object(obj.clone());
        fullnode.insert_genesis_object(obj);
    }

    // add object_basics package object to genesis, since lots of test use it
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("src/unit_tests/data/object_basics");
    let modules: Vec<_> = BuildConfig::new_for_testing()
        .build(&path)
        .unwrap()
        .get_modules()
        .cloned()
        .collect();
    let digest = TransactionDigest::GENESIS_MARKER;
    let pkg = Object::new_package_for_testing(
        &modules,
        digest,
        BuiltInFramework::genesis_move_packages(),
    )
    .unwrap();
    let pkg_ref = pkg.object_ref();
    validator.insert_genesis_object(pkg.clone());
    fullnode.insert_genesis_object(pkg);
    (validator, fullnode, pkg_ref)
}

pub async fn call_move(
    authority: &AuthorityState,
    gas_object_id: &ObjectId,
    sender: &Address,
    sender_key: &AccountPrivateKey,
    package: &ObjectId,
    module: &'_ str,
    function: &'_ str,
    type_args: Vec<TypeTag>,
    test_args: Vec<TestCallArg>,
) -> IotaResult<TransactionEffects> {
    call_move_(
        authority,
        None,
        gas_object_id,
        sender,
        sender_key,
        package,
        module,
        function,
        type_args,
        test_args,
        false, // no shared objects
    )
    .await
}

pub async fn call_move_(
    authority: &AuthorityState,
    fullnode: Option<&AuthorityState>,
    gas_object_id: &ObjectId,
    sender: &Address,
    sender_key: &AccountPrivateKey,
    package: &ObjectId,
    module: &'_ str,
    function: &'_ str,
    type_args: Vec<TypeTag>,
    test_args: Vec<TestCallArg>,
    with_shared: bool, // Move call includes shared objects
) -> IotaResult<TransactionEffects> {
    let gas_object = authority.get_object(gas_object_id);
    let gas_object_ref = gas_object.unwrap().object_ref();
    let mut builder = ProgrammableTransactionBuilder::new();
    let mut args = vec![];
    for arg in test_args.into_iter() {
        args.push(arg.to_call_arg(&mut builder, authority).await);
    }
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    builder.command(Command::new_move_call(
        *package,
        Identifier::new(module).unwrap(),
        Identifier::new(function).unwrap(),
        type_args,
        args,
    ));
    let tx = Transaction::new_programmable(
        *sender,
        vec![gas_object_ref],
        builder.finish(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * 5,
        rgp,
    );

    let transaction = to_sender_signed_transaction(tx, sender_key);
    let signed_effects =
        send_and_confirm_transaction_(authority, fullnode, transaction, with_shared)
            .await?
            .1;
    Ok(signed_effects.into_data())
}

pub async fn execute_programmable_transaction(
    authority: &AuthorityState,
    gas_object_id: &ObjectId,
    sender: &Address,
    sender_key: &AccountPrivateKey,
    pt: ProgrammableTransaction,
    gas_unit: u64,
) -> IotaResult<TransactionEffects> {
    execute_programmable_transaction_(
        authority,
        None,
        gas_object_id,
        sender,
        sender_key,
        pt,
        // with_shared
        false,
        gas_unit,
    )
    .await
}

pub async fn execute_programmable_transaction_with_shared(
    authority: &AuthorityState,
    gas_object_id: &ObjectId,
    sender: &Address,
    sender_key: &AccountPrivateKey,
    pt: ProgrammableTransaction,
    gas_unit: u64,
) -> IotaResult<TransactionEffects> {
    execute_programmable_transaction_(
        authority,
        None,
        gas_object_id,
        sender,
        sender_key,
        pt,
        // with_shared
        true,
        gas_unit,
    )
    .await
}

pub async fn build_programmable_transaction(
    authority: &AuthorityState,
    gas_object_id: &ObjectId,
    sender: &Address,
    sender_key: &AccountPrivateKey,
    pt: ProgrammableTransaction,
    gas_unit: u64,
) -> IotaResult<TransactionEnvelope> {
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let gas_object = authority.get_object(gas_object_id);
    let gas_object_ref = gas_object.unwrap().object_ref();
    let data =
        Transaction::new_programmable(*sender, vec![gas_object_ref], pt, rgp * gas_unit, rgp);

    Ok(to_sender_signed_transaction(data, sender_key))
}

async fn execute_programmable_transaction_(
    authority: &AuthorityState,
    fullnode: Option<&AuthorityState>,
    gas_object_id: &ObjectId,
    sender: &Address,
    sender_key: &AccountPrivateKey,
    pt: ProgrammableTransaction,
    with_shared: bool, // Move call includes shared objects
    gas_unit: u64,
) -> IotaResult<TransactionEffects> {
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let gas_object = authority.get_object(gas_object_id);
    let gas_object_ref = gas_object.unwrap().object_ref();
    let data =
        Transaction::new_programmable(*sender, vec![gas_object_ref], pt, rgp * gas_unit, rgp);

    let transaction = to_sender_signed_transaction(data, sender_key);
    let signed_effects =
        send_and_confirm_transaction_(authority, fullnode, transaction, with_shared)
            .await?
            .1;
    Ok(signed_effects.into_data())
}

async fn call_move_with_gas_coins(
    authority: &AuthorityState,
    fullnode: Option<&AuthorityState>,
    gas_object_ids: &[ObjectId],
    gas_budget: u64,
    sender: &Address,
    sender_key: &AccountPrivateKey,
    package: &ObjectId,
    module: &'_ str,
    function: &'_ str,
    type_args: Vec<TypeTag>,
    test_args: Vec<TestCallArg>,
    with_shared: bool, // Move call includes shared objects
) -> IotaResult<TransactionEffects> {
    let mut gas_object_refs = vec![];
    for obj_id in gas_object_ids {
        let gas_object = authority.get_object(obj_id);
        let gas_ref = gas_object.unwrap().object_ref();
        gas_object_refs.push(gas_ref);
    }
    let mut builder = ProgrammableTransactionBuilder::new();
    let mut args = vec![];
    for arg in test_args.into_iter() {
        args.push(arg.to_call_arg(&mut builder, authority).await);
    }
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    builder.command(Command::new_move_call(
        *package,
        Identifier::new(module).unwrap(),
        Identifier::new(function).unwrap(),
        type_args,
        args,
    ));
    let tx =
        Transaction::new_programmable(*sender, gas_object_refs, builder.finish(), gas_budget, rgp);

    let transaction = to_sender_signed_transaction(tx, sender_key);
    let signed_effects =
        send_and_confirm_transaction_(authority, fullnode, transaction, with_shared)
            .await?
            .1;
    Ok(signed_effects.into_data())
}

pub async fn create_move_object(
    package_id: &ObjectId,
    authority: &AuthorityState,
    gas_object_id: &ObjectId,
    sender: &Address,
    sender_key: &AccountPrivateKey,
) -> IotaResult<TransactionEffects> {
    call_move(
        authority,
        gas_object_id,
        sender,
        sender_key,
        package_id,
        "object_basics",
        "create",
        vec![],
        vec![
            TestCallArg::Pure(bcs::to_bytes(&(16_u64)).unwrap()),
            TestCallArg::Pure(bcs::to_bytes(sender).unwrap()),
        ],
    )
    .await
}

async fn create_move_object_with_gas_coins(
    package_id: &ObjectId,
    authority: &AuthorityState,
    gas_object_ids: &[ObjectId],
    gas_budget: u64,
    sender: &Address,
    sender_key: &AccountPrivateKey,
) -> IotaResult<TransactionEffects> {
    call_move_with_gas_coins(
        authority,
        None,
        gas_object_ids,
        gas_budget,
        sender,
        sender_key,
        package_id,
        "object_basics",
        "create",
        vec![],
        vec![
            TestCallArg::Pure(bcs::to_bytes(&(16_u64)).unwrap()),
            TestCallArg::Pure(bcs::to_bytes(sender).unwrap()),
        ],
        false,
    )
    .await
}

pub async fn wrap_object(
    package_id: &ObjectId,
    authority: &AuthorityState,
    object_id: &ObjectId,
    gas_object_id: &ObjectId,
    sender: &Address,
    sender_key: &AccountPrivateKey,
) -> IotaResult<TransactionEffects> {
    call_move(
        authority,
        gas_object_id,
        sender,
        sender_key,
        package_id,
        "object_basics",
        "wrap",
        vec![],
        vec![TestCallArg::Object(*object_id)],
    )
    .await
}

pub async fn add_ofield(
    package_id: &ObjectId,
    authority: &AuthorityState,
    outer_object_id: &ObjectId,
    inner_object_id: &ObjectId,
    gas_object_id: &ObjectId,
    sender: &Address,
    sender_key: &AccountPrivateKey,
) -> IotaResult<TransactionEffects> {
    call_move(
        authority,
        gas_object_id,
        sender,
        sender_key,
        package_id,
        "object_basics",
        "add_ofield",
        vec![],
        vec![
            TestCallArg::Object(*outer_object_id),
            TestCallArg::Object(*inner_object_id),
        ],
    )
    .await
}

pub async fn call_dev_inspect(
    authority: &AuthorityState,
    sender: &Address,
    package: &ObjectId,
    module: &str,
    function: &str,
    type_arguments: Vec<TypeTag>,
    test_args: Vec<TestCallArg>,
) -> IotaResult<SimulateTransactionResult> {
    let mut builder = ProgrammableTransactionBuilder::new();
    let mut arguments = Vec::with_capacity(test_args.len());
    for a in test_args {
        arguments.push(a.to_call_arg(&mut builder, authority).await)
    }

    builder.command(Command::new_move_call(
        *package,
        Identifier::new(module).unwrap(),
        Identifier::new(function).unwrap(),
        type_arguments,
        arguments,
    ));
    let kind = TransactionKind::new_programmable(builder.finish());
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    dev_inspect(authority, *sender, kind, Some(rgp))
}

/// Assemble the transaction a dev inspect runs, filling in the gas payment the
/// way the RPC layer does, and simulate it with the Move VM checks relaxed.
pub fn dev_inspect(
    authority: &AuthorityState,
    sender: Address,
    kind: TransactionKind,
    gas_price: Option<u64>,
) -> IotaResult<SimulateTransactionResult> {
    dev_inspect_with_budget(authority, sender, kind, gas_price, None)
}

/// Same as [`dev_inspect`], but with control over the gas budget, which is
/// otherwise left at zero for the simulation to fill in.
pub fn dev_inspect_with_budget(
    authority: &AuthorityState,
    sender: Address,
    kind: TransactionKind,
    gas_price: Option<u64>,
    gas_budget: Option<u64>,
) -> IotaResult<SimulateTransactionResult> {
    let epoch_store = authority.epoch_store_for_testing();
    let transaction = Transaction::V1(TransactionV1 {
        kind,
        sender,
        gas_payment: GasPayment {
            // Left unset the same way the RPC layer leaves them, so that the
            // simulation fills them in.
            objects: vec![],
            owner: sender,
            price: gas_price.unwrap_or_default(),
            budget: gas_budget.unwrap_or_default(),
        },
        expiration: TransactionExpiration::None,
    });
    authority.simulate_transaction_in_epoch(&epoch_store, transaction, VmChecks::Disabled)
}

/// Simulates on `fullnode`, with the Move VM checks relaxed so that a PTB can
/// call the package function `public_key::verify_personal_message_signature`, a
/// transaction that checks `signature` of `message`, as a personal message, by
/// the public key of `signer`. Returns the result of the check and the
/// computation cost of the transaction.
fn verify_personal_message_signature_in_ptb(
    fullnode: &AuthorityState,
    signer: &AccountPrivateKey,
    signature: Vec<u8>,
    message: &[u8],
) -> (bool, u64) {
    let mut prefixed_public_key = vec![SignatureScheme::Ed25519.to_u8()];
    prefixed_public_key.extend_from_slice(signer.public_key().as_ref());

    let mut builder = ProgrammableTransactionBuilder::new();
    let prefixed_public_key = builder.pure(prefixed_public_key).unwrap();
    let public_key = builder.command(Command::new_move_call(
        ObjectId::FRAMEWORK,
        Identifier::from_static("public_key"),
        Identifier::from_static("from_prefixed_bytes"),
        vec![],
        vec![prefixed_public_key],
    ));
    let signature = builder.pure(signature).unwrap();
    let message = builder.pure(message.to_vec()).unwrap();
    builder.command(Command::new_move_call(
        ObjectId::FRAMEWORK,
        Identifier::from_static("public_key"),
        Identifier::from_static("verify_personal_message_signature"),
        vec![],
        vec![public_key, signature, message],
    ));
    let kind = TransactionKind::new_programmable(builder.finish());
    let rgp = fullnode.reference_gas_price_for_testing().unwrap();
    let result = dev_inspect(fullnode, Address::random(), kind, Some(rgp)).unwrap();
    assert!(
        result.effects.status().is_success(),
        "{:?}",
        result.effects.status()
    );

    let (_, return_values) = result.execution_result.unwrap().pop().unwrap();
    let (is_valid, _) = &return_values[0];
    (
        bcs::from_bytes(is_valid).unwrap(),
        result.effects.gas_cost_summary().computation_cost,
    )
}

/// Returns the signature, by `signer`, of `message` as a personal message, in
/// wire format.
fn personal_message_signature(signer: &AccountPrivateKey, message: &[u8]) -> Vec<u8> {
    signer
        .sign_personal_message(&PersonalMessage(message.into()))
        .unwrap()
        .to_bytes()
}

/// How many bytes longer the long argument is in the gas tests of
/// `public_key::verify_personal_message_signature`. A multiple of 1000 bytes, so that
/// their cost is a whole number of gas units for any cost per byte, and the
/// rounding of the total cost does not change the difference between the two
/// transactions.
const PERSONAL_MESSAGE_EXTRA_BYTES: usize = 16_000;

/// Returns the computation cost, at the reference gas price of `fullnode`, of
/// `PERSONAL_MESSAGE_EXTRA_BYTES` bytes charged at `cost_per_byte`.
fn personal_message_extra_bytes_cost(fullnode: &AuthorityState, cost_per_byte: u64) -> u64 {
    let gas: Gas =
        InternalGas::new(cost_per_byte * PERSONAL_MESSAGE_EXTRA_BYTES as u64).to_unit_round_down();
    u64::from(gas) * fullnode.reference_gas_price_for_testing().unwrap()
}

#[tokio::test]
async fn verify_personal_message_signature_charges_per_message_byte() {
    // With the default rounding step both transactions would be charged the
    // same computation cost.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_gas_rounding_step_for_testing(1);
        config
    });
    let (_, fullnode) = init_state_validator_with_fullnode().await;
    let (_, signer): (_, AccountPrivateKey) = get_key_pair();
    let short_message = vec![7; 16];
    let long_message = vec![7; 16 + PERSONAL_MESSAGE_EXTRA_BYTES];

    let (short_is_valid, short_cost) = verify_personal_message_signature_in_ptb(
        &fullnode,
        &signer,
        personal_message_signature(&signer, &short_message),
        &short_message,
    );
    let (long_is_valid, long_cost) = verify_personal_message_signature_in_ptb(
        &fullnode,
        &signer,
        personal_message_signature(&signer, &long_message),
        &long_message,
    );

    assert!(short_is_valid);
    assert!(long_is_valid);
    let msg_cost_per_byte = fullnode
        .epoch_store_for_testing()
        .protocol_config()
        .public_key_verify_personal_message_signature_impl_msg_cost_per_byte();
    assert_eq!(
        long_cost - short_cost,
        personal_message_extra_bytes_cost(&fullnode, msg_cost_per_byte)
    );
}

#[tokio::test]
async fn verify_personal_message_signature_charges_per_signature_byte() {
    // With the default rounding step both transactions would be charged the
    // same computation cost.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_gas_rounding_step_for_testing(1);
        config
    });
    let (_, fullnode) = init_state_validator_with_fullnode().await;
    let (_, signer): (_, AccountPrivateKey) = get_key_pair();
    let message = [7; 16];
    let signature = personal_message_signature(&signer, &message);
    // The trailing bytes make the signature fail to decode, after they are
    // charged.
    let mut long_signature = signature.clone();
    long_signature.extend([0; PERSONAL_MESSAGE_EXTRA_BYTES]);

    let (is_valid, cost) =
        verify_personal_message_signature_in_ptb(&fullnode, &signer, signature, &message);
    let (long_is_valid, long_cost) =
        verify_personal_message_signature_in_ptb(&fullnode, &signer, long_signature, &message);

    assert!(is_valid);
    assert!(!long_is_valid);
    let sig_cost_per_byte = fullnode
        .epoch_store_for_testing()
        .protocol_config()
        .public_key_verify_personal_message_signature_impl_sig_cost_per_byte();
    assert_eq!(
        long_cost - cost,
        personal_message_extra_bytes_cost(&fullnode, sig_cost_per_byte)
    );
}

/// Simulates on `fullnode` a transaction whose two commands each read the nonce
/// of the transaction with `tx_context::tx_nonce`, and returns what they read.
fn read_tx_nonce_twice(
    fullnode: &AuthorityState,
    sender: Address,
    gas_payment: GasPayment,
) -> Vec<Vec<u8>> {
    let tx_nonce = Command::new_move_call(
        ObjectId::FRAMEWORK,
        Identifier::from_static("tx_context"),
        Identifier::from_static("tx_nonce"),
        vec![],
        vec![],
    );
    let transaction = Transaction::V1(TransactionV1 {
        kind: TransactionKind::new_programmable(ProgrammableTransaction {
            inputs: vec![],
            commands: vec![tx_nonce; 2],
        }),
        sender,
        gas_payment,
        expiration: TransactionExpiration::None,
    });
    let result = fullnode
        .simulate_transaction(transaction, VmChecks::Disabled)
        .unwrap();
    assert!(
        result.effects.status().is_success(),
        "{:?}",
        result.effects.status()
    );

    result
        .execution_result
        .unwrap()
        .into_iter()
        .map(|(_, return_values)| {
            let [(nonce, _)] = <[_; 1]>::try_from(return_values).unwrap();
            bcs::from_bytes(&nonce).unwrap()
        })
        .collect()
}

#[tokio::test]
async fn tx_nonce_is_the_sdk_nonce_of_the_gas_payment_in_every_command() {
    let sender = Address::random();
    let gas_object = Object::with_id_owner_version_for_testing(
        ObjectId::random(),
        Version::from_u64(5),
        Owner::Address(sender),
    );
    let (_, fullnode) = init_state_validator_with_fullnode().await;
    let gas_payment = GasPayment {
        objects: vec![gas_object.object_ref()],
        owner: sender,
        price: 0,
        budget: 0,
    };
    fullnode.insert_genesis_object(gas_object);

    let nonces = read_tx_nonce_twice(&fullnode, sender, gas_payment.clone());

    // The nonce is computed from the gas coin version the transaction lists,
    // not from the one the coin gets from the execution.
    let expected = gas_payment.nonce().unwrap().to_vec();
    assert_eq!(nonces, vec![expected.clone(), expected]);
}

#[tokio::test]
async fn tx_nonce_of_a_sponsored_transaction_is_the_nonce_of_the_sponsor_gas_coin() {
    let sender = Address::random();
    let sponsor = Address::random();
    let sponsor_gas_object = Object::with_id_owner_for_testing(ObjectId::random(), sponsor);
    let (_, fullnode) = init_state_validator_with_fullnode().await;
    let gas_payment = GasPayment {
        objects: vec![sponsor_gas_object.object_ref()],
        owner: sponsor,
        price: 0,
        budget: 0,
    };
    fullnode.insert_genesis_object(sponsor_gas_object);

    let nonces = read_tx_nonce_twice(&fullnode, sender, gas_payment.clone());

    assert_eq!(nonces[0], gas_payment.nonce().unwrap().to_vec());
}

/// Resolve a simulation's events for display the way the RPC layer does: over
/// the objects the simulation wrote, falling back to the authority's store, so
/// that events of a package published by the transaction itself resolve too.
fn simulated_events(
    authority: &AuthorityState,
    result: &SimulateTransactionResult,
) -> IotaTransactionBlockEvents {
    let epoch_store = authority.epoch_store_for_testing();
    let written = InMemoryStorage::new(result.output_objects.values().cloned().collect());
    let mut layout_resolver =
        epoch_store
            .executor()
            .type_layout_resolver(Box::new(PackageStoreWithFallback::new(
                &written,
                authority.get_backing_package_store(),
            )));
    IotaTransactionBlockEvents::try_from(
        result.events.clone().unwrap_or_default(),
        *result.effects.transaction_digest(),
        None,
        layout_resolver.as_mut(),
    )
    .unwrap()
}

/// The source of a simulation's execution error, as the RPC layer reports it.
fn execution_error_source(result: &SimulateTransactionResult) -> Option<String> {
    result
        .execution_result
        .as_ref()
        .err()
        .and_then(|e| e.source().as_ref().map(|e| e.to_string()))
}

/// This function creates a transaction that calls a
/// 0x02::object_basics::set_value function. Usually we need to publish this
/// package first, but in these test files we often don't do that. Then the tx
/// would fail with `VMVerificationOrDeserializationError` (Linker error, module
/// not found), but gas is still charged. Depending on what we want to test,
/// this may be fine.
#[cfg(test)]
async fn make_test_transaction(
    sender: &Address,
    sender_key: &AccountPrivateKey,
    owned_objects: &[Object],
    shared_objects: &[(ObjectId, Version, bool)],
    gas_object_ref: &ObjectReference,
    authorities: &[&AuthorityState],
    arg_value: u64,
    gas_price: Option<u64>,
    gas_budget: Option<u64>,
) -> VerifiedCertificate {
    let transaction = make_signed_test_transaction(
        sender,
        sender_key,
        owned_objects,
        shared_objects,
        gas_object_ref,
        authorities,
        arg_value,
        gas_price,
        gas_budget,
    );

    let committee = authorities[0].clone_committee_for_testing();
    let mut sigs = vec![];

    for authority in authorities {
        use iota_types::transaction::CertifiedTransaction;

        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let transaction = transaction.clone();
        let transaction = epoch_store.verify_transaction(transaction).unwrap();
        let response = authority
            .handle_transaction(&epoch_store, transaction.clone())
            .await
            .unwrap();
        let vote = response.status.into_signed_for_testing();
        sigs.push(vote);
        if let Ok(cert) =
            CertifiedTransaction::new(transaction.clone().into_message(), sigs.clone(), &committee)
        {
            return cert
                .try_into_verified_for_testing(
                    &committee,
                    &VerifyParams::from_protocol_config(epoch_store.protocol_config()),
                )
                .unwrap();
        }
    }

    unreachable!("couldn't form cert")
}

/// Signs the `object_basics::set_value` call that `make_test_transaction`
/// certifies.
fn make_signed_test_transaction(
    sender: &Address,
    sender_key: &AccountPrivateKey,
    owned_objects: &[Object],
    shared_objects: &[(ObjectId, Version, bool)],
    gas_object_ref: &ObjectReference,
    authorities: &[&AuthorityState],
    arg_value: u64,
    gas_price: Option<u64>,
    gas_budget: Option<u64>,
) -> TransactionEnvelope {
    let module = "object_basics";
    let function = "set_value";

    let rgp = authorities
        .first()
        .unwrap()
        .reference_gas_price_for_testing()
        .unwrap();
    let tx = Transaction::new_move_call(
        *sender,
        ObjectId::FRAMEWORK,
        Identifier::from_static(module),
        Identifier::from_static(function),
        // type_args
        vec![],
        *gas_object_ref,
        // args
        shared_objects
            .iter()
            .map(|(shared_object_id, initial_shared_version, mutable)| {
                CallArg::Shared(SharedObjectReference::new(
                    *shared_object_id,
                    *initial_shared_version,
                    *mutable,
                ))
            })
            .chain(
                owned_objects
                    .iter()
                    .map(|object| CallArg::ImmutableOrOwned(object.object_ref())),
            )
            .chain(vec![CallArg::Pure(arg_value.to_le_bytes().to_vec())])
            .collect(),
        gas_budget.unwrap_or(TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp),
        gas_price.unwrap_or(rgp),
    )
    .unwrap();

    to_sender_signed_transaction(tx, sender_key)
}

/// `make_test_transaction` for the certificate flow, or the same transaction
/// left as a `UserTransactionV1` when `pcool` is set.
async fn make_test_transaction_for_flow(
    pcool: bool,
    sender: &Address,
    sender_key: &AccountPrivateKey,
    owned_objects: &[Object],
    shared_objects: &[(ObjectId, Version, bool)],
    gas_object_ref: &ObjectReference,
    authorities: &[&AuthorityState],
    arg_value: u64,
    gas_price: Option<u64>,
    gas_budget: Option<u64>,
) -> TestTransaction {
    if pcool {
        TestTransaction::UserTransaction(make_signed_test_transaction(
            sender,
            sender_key,
            owned_objects,
            shared_objects,
            gas_object_ref,
            authorities,
            arg_value,
            gas_price,
            gas_budget,
        ))
    } else {
        TestTransaction::Certificate(
            make_test_transaction(
                sender,
                sender_key,
                owned_objects,
                shared_objects,
                gas_object_ref,
                authorities,
                arg_value,
                gas_price,
                gas_budget,
            )
            .await,
        )
    }
}

async fn prepare_authority_and_shared_object_cert()
-> (Arc<AuthorityState>, VerifiedCertificate, ObjectId) {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

    // Initialize an authority with a (owned) gas object and a shared object.
    let gas_object_id = ObjectId::random();
    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
    let gas_object_ref = gas_object.object_ref();

    let shared_object_id = ObjectId::random();
    let shared_object = {
        let move_struct = MoveStruct::new_gas_coin(OBJECT_START_VERSION, shared_object_id, 10);
        let owner = Owner::Shared(move_struct.version());
        Object::new_move(move_struct, owner, TransactionDigest::GENESIS_MARKER)
    };
    let initial_shared_version = shared_object.version();

    let authority = init_state_with_objects(vec![gas_object, shared_object]).await;

    let certificate = make_test_transaction(
        &sender,
        &sender_key,
        &[],
        &[(shared_object_id, initial_shared_version, true)],
        &gas_object_ref,
        &[&authority],
        16,
        None,
        None,
    )
    .await;
    (authority, certificate, shared_object_id)
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
#[should_panic(expected = "Shared object version should have been assigned")]
async fn test_shared_object_transaction_no_shared_version_assignments() {
    let (authority, certificate, _) = prepare_authority_and_shared_object_cert().await;

    // Executing the certificate now panics since it has never been assigned shared
    // versions.
    let _ = authority.execute_for_test(&certificate, ExecutionEnv::new());
}

/// Executing a randomness state update must record the mapping from its
/// `TransactionKey::RandomnessRound` to its digest. The round's transaction can
/// reach execution without this node having generated the round locally — the
/// checkpoint executor executes it from a synced checkpoint and reports the
/// round complete, after which the randomness manager never regenerates it, so
/// the local generation path that also records the mapping never runs. Without
/// the mapping, a checkpoint root naming that round waits for a digest nothing
/// would ever write, and checkpoint building stalls for the rest of the epoch.
#[tokio::test]
async fn test_execute_randomness_state_update_records_key_to_digest() {
    let authority = TestAuthorityBuilder::new().build().await;
    let epoch_store = authority.epoch_store_for_testing();
    let randomness_obj_version =
        get_randomness_state_obj_initial_shared_version(authority.get_object_store().as_ref())
            .unwrap();

    // Round 0 is the only round the on-chain state accepts as the first update.
    let round = RandomnessRound::new(0);
    let transaction = VerifiedExecutableTransaction::new_system(
        VerifiedTransaction::new_randomness_state_update(
            epoch_store.epoch(),
            round,
            vec![0; 32],
            randomness_obj_version,
        ),
        epoch_store.epoch(),
    );
    let key = TransactionKey::RandomnessRound(epoch_store.epoch(), round);
    assert_eq!(epoch_store.tx_key_to_digest(&key).unwrap(), None);

    epoch_store.assign_to_a_new_commit_for_testing(&[key]);
    authority
        .try_execute_immediately(
            &transaction,
            ExecutionEnv::new().with_assigned_versions(vec![VersionAssignment::new(
                ObjectId::RANDOMNESS_STATE,
                randomness_obj_version,
            )]),
            &epoch_store,
        )
        .unwrap();

    assert_eq!(
        epoch_store.tx_key_to_digest(&key).unwrap(),
        Some(*transaction.digest()),
        "executing a randomness state update must make its round key resolvable"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_shared_object_transaction_ok() {
    let (authority, certificate, shared_object_id) =
        prepare_authority_and_shared_object_cert().await;

    // Sequence the certificate to assign a sequence number to the shared object.
    let assigned_versions = send_consensus(&authority, &certificate).await;

    // Verify shared locks are now set for the transaction.
    let shared_object_version = assigned_versions
        .iter()
        .find_map(|VersionAssignment { object_id, version }| {
            if *object_id == shared_object_id {
                Some(*version)
            } else {
                None
            }
        })
        .expect("shared object must be assigned a version");
    assert_eq!(shared_object_version, OBJECT_START_VERSION);

    // Finally (Re-)execute the contract should succeed.
    authority.execute_for_test(
        &certificate,
        ExecutionEnv::new().with_assigned_versions(assigned_versions),
    );

    // Ensure transaction effects are available.
    authority
        .notify_read_effects("", &certificate)
        .await
        .unwrap();

    // Ensure shared object sequence number increased.
    let shared_object_version = authority.get_object(&shared_object_id).unwrap().version();
    assert_eq!(shared_object_version, Version::from(2));
}

// Tests that process_consensus_transactions_and_commit_boundary() will add the
// consensus commit prologue transaction to the transactions in the current
// consensus commit. It will be the first transaction in the batch and the first
// one that updates the system clock object.
//
// When `pcool` is true, transactions are submitted as UserTransactionV1
// (the certificate-free path) with white-flag conflict resolution enabled.
// This verifies that the P-COOL merge/split logic produces the same
// prologue generation and shared-object version assignment behaviour.
#[rstest::rstest]
#[tokio::test]
async fn test_consensus_commit_prologue_generation(#[values(false, true)] pcool: bool) {
    use iota_types::transaction::TransactionKey;

    telemetry_subscribers::init_for_testing();

    // Pin the flag in both cases: the default for `Chain::Unknown` enables the
    // P-COOL flow, so leaving it unset would run the certificate case against a
    // protocol config that disagrees with the submission path under test.
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
        config.set_enable_pcool_flow_for_testing(pcool);
        config
    });

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

    let gas_objects = create_gas_objects(2, sender);
    let shared_object_id = ObjectId::random();
    let shared_object = {
        let move_struct = MoveStruct::new_gas_coin(OBJECT_START_VERSION, shared_object_id, 10);
        let owner = Owner::Shared(move_struct.version());
        Object::new_move(move_struct, owner, TransactionDigest::GENESIS_MARKER)
    };
    let initial_shared_version = shared_object.version();
    let (authority_state, package_object_ref) = init_state_with_objects_and_object_basics(
        [&[shared_object], gas_objects.as_slice()].concat(),
    )
    .await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();

    // Transaction 1: shared-object Move call.
    let shared_tx = Transaction::new_move_call(
        sender,
        iota_types::IOTA_FRAMEWORK_PACKAGE_ID,
        Identifier::from_static("object_basics"),
        Identifier::from_static("set_value"),
        vec![],
        gas_objects[1].object_ref(),
        vec![
            CallArg::Shared(SharedObjectReference {
                object_id: shared_object_id,
                initial_shared_version,
                mutable: true,
            }),
            CallArg::Pure(0u64.to_le_bytes().to_vec()),
        ],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();
    let shared_tx = to_sender_signed_transaction(shared_tx, &sender_key);

    // Transaction 2: clock-using Move call (higher gas price → ordered later).
    let clock_tx = Transaction::new_move_call(
        sender,
        package_object_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("use_clock"),
        // type_args
        vec![],
        gas_objects[0].object_ref(),
        vec![CallArg::CLOCK_IMMUTABLE],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp * 2,
    )
    .unwrap();
    let clock_tx = to_sender_signed_transaction(clock_tx, &sender_key);

    let (processed_consensus_transactions, assigned_versions) = if pcool {
        // Submit as UserTransactionV1 — no certificates needed.
        let transactions = vec![
            SequencedConsensusTransaction::new_test(ConsensusTransaction {
                kind: ConsensusTransactionKind::UserTransactionV1(Box::new(
                    AttestedTransaction::new(shared_tx, None),
                )),
                tracking_id: Default::default(),
            }),
            SequencedConsensusTransaction::new_test(ConsensusTransaction {
                kind: ConsensusTransactionKind::UserTransactionV1(Box::new(
                    AttestedTransaction::new(clock_tx, None),
                )),
                tracking_id: Default::default(),
            }),
        ];
        let (scheduled, assigned_versions) = authority_state
            .epoch_store_for_testing()
            .process_consensus_transactions_for_tests(
                transactions,
                &Arc::new(CheckpointServiceNoop {}),
                authority_state.get_object_cache_reader().as_ref(),
                &authority_state.metrics,
                false,
                &authority_state,
            )
            .await
            .unwrap();
        (drop_attestations(scheduled), assigned_versions)
    } else {
        // Submit as certificates (original path).
        let mut certificates = vec![];
        certificates.push(
            certify_transaction(&authority_state, shared_tx)
                .await
                .unwrap(),
        );
        certificates.push(
            certify_transaction(&authority_state, clock_tx)
                .await
                .unwrap(),
        );
        send_batch_consensus_no_execution(&authority_state, &certificates, false).await
    };

    let assigned_versions = assigned_versions.into_map();

    // Tests that new consensus commit prologue transaction is added to the batch,
    // and it is the first transaction.
    assert_eq!(processed_consensus_transactions.len(), 3);
    assert!(matches!(
        processed_consensus_transactions[0]
            .as_tx()
            .unwrap()
            .data()
            .transaction()
            .kind(),
        TransactionKind::ConsensusCommitPrologueV1(..)
    ));

    // Tests that the system clock object is updated by the new consensus commit
    // prologue transaction.
    let get_assigned_version = |txn_key: &TransactionKey| -> Version {
        assigned_versions
            .get(txn_key)
            .expect("versions should be set")
            .iter()
            .filter_map(|VersionAssignment { object_id, version }| {
                if object_id == &ObjectId::CLOCK {
                    Some(*version)
                } else {
                    None
                }
            })
            .next()
            .unwrap()
    };
    let clock_v1 = get_assigned_version(&processed_consensus_transactions[0].key());
    let clock_v2 = get_assigned_version(&processed_consensus_transactions[1].key());
    assert!(clock_v1 < clock_v2);
}

#[tokio::test]
async fn test_consensus_message_processed() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

    let gas_object_id = ObjectId::random();
    let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
    let mut gas_object_ref = gas_object.object_ref();

    let shared_object_id = ObjectId::random();
    let shared_object = {
        let move_struct = MoveStruct::new_gas_coin(OBJECT_START_VERSION, shared_object_id, 10);
        let owner = Owner::Shared(move_struct.version());
        Object::new_move(move_struct, owner, TransactionDigest::GENESIS_MARKER)
    };
    let initial_shared_version = shared_object.version();

    let dir = tempfile::TempDir::new().unwrap();
    let network_config = iota_swarm_config::network_config_builder::ConfigBuilder::new(&dir)
        .committee_size(2.try_into().unwrap())
        .with_objects(vec![gas_object.clone(), shared_object.clone()])
        .build();
    let genesis = network_config.genesis;

    let sec1 = network_config.validator_configs[0]
        .authority_key_pair()
        .copy();
    let sec2 = network_config.validator_configs[1]
        .authority_key_pair()
        .copy();

    let authority1 = init_state_with_objects_and_committee(
        vec![gas_object.clone(), shared_object.clone()],
        &genesis,
        &sec1,
    )
    .await;
    let authority2 = init_state_with_objects_and_committee(
        vec![gas_object.clone(), shared_object.clone()],
        &genesis,
        &sec2,
    )
    .await;

    let seed = [1u8; 32];
    let mut rng = StdRng::from_seed(seed);
    for _ in 0..50 {
        let certificate = make_test_transaction(
            &sender,
            &sender_key,
            &[],
            &[(shared_object_id, initial_shared_version, true)],
            &gas_object_ref,
            &[&authority1, &authority2],
            Uniform::new(0, 100000).unwrap().sample(&mut rng),
            None,
            None,
        )
        .await;
        let transaction_digest = certificate.digest();

        // on authority1, we always sequence via consensus
        let assigned_versions = send_consensus(&authority1, &certificate).await;
        let (effects1, _execution_error_opt) = authority1.execute_for_test(
            &certificate,
            ExecutionEnv::new().with_assigned_versions(assigned_versions),
        );

        // now, on authority2, we send 0 or 1 consensus messages, then we either
        // sequence and execute via effects or via handle_certificate_v1, then
        // send 0 or 1 consensus messages.
        let send_first = rng.random_bool(0.5);
        let assigned_versions2 = if send_first {
            Some(send_consensus(&authority2, &certificate).await)
        } else {
            None
        };

        let effects2 = if send_first && rng.random_bool(0.5) {
            authority2
                .execute_for_test(
                    &certificate,
                    ExecutionEnv::new().with_assigned_versions(assigned_versions2.unwrap()),
                )
                .0
                .into_message()
        } else {
            let epoch_store = authority2.epoch_store_for_testing();
            let assigned_versions = epoch_store
                .acquire_shared_version_assignments_from_effects(
                    &VerifiedExecutableTransaction::new_from_certificate(certificate.clone()),
                    &effects1,
                    authority2.get_object_cache_reader().as_ref(),
                )
                .unwrap();
            authority2.execute_for_test(
                &certificate,
                ExecutionEnv::new().with_assigned_versions(assigned_versions),
            );
            authority2
                .get_transaction_cache_reader()
                .get_executed_effects(transaction_digest)
                .unwrap()
        };

        assert_eq!(effects1.data(), &effects2);

        // If we didn't send consensus before handle_node_sync_certificate, we need to
        // do it now.
        if !send_first {
            send_consensus(&authority2, &certificate).await;
        }

        // Sometimes send one more consensus message.
        if rng.random_bool(0.5) {
            send_consensus(&authority2, &certificate).await;
        }

        // Update to the new gas object for new tx
        gas_object_ref = *effects1
            .data()
            .mutated()
            .iter()
            .map(|mutated| mutated.reference())
            .find(|objref| objref.object_id == gas_object_ref.object_id)
            .unwrap();
    }

    // verify the two validators are in sync.
    assert_eq!(
        authority1
            .epoch_store_for_testing()
            .get_next_object_version(&shared_object_id),
        authority2
            .epoch_store_for_testing()
            .get_next_object_version(&shared_object_id),
    );
}

/// The `UserTransactionV1` counterpart of `test_consensus_message_processed`.
/// On the first validator every transaction is sequenced, executed, then
/// sequenced again in a later commit. On the second validator it is either
/// sequenced first, or executed from the first validator's effects before it
/// is sequenced. Every copy after the first must change nothing.
#[tokio::test]
async fn test_user_transaction_v1_sequenced_in_two_commits() {
    telemetry_subscribers::init_for_testing();

    const ITERATIONS: u32 = 8;
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_objects = create_gas_objects(ITERATIONS, sender);
    let shared_object_id = ObjectId::random();
    let shared_object = {
        let move_struct = MoveStruct::new_gas_coin(OBJECT_START_VERSION, shared_object_id, 10);
        let owner = Owner::Shared(move_struct.version());
        Object::new_move(move_struct, owner, TransactionDigest::GENESIS_MARKER)
    };
    let initial_shared_version = shared_object.version();
    let mut genesis_objects = gas_objects.clone();
    genesis_objects.push(shared_object);

    let dir = tempfile::TempDir::new().unwrap();
    let network_config = iota_swarm_config::network_config_builder::ConfigBuilder::new(&dir)
        .committee_size(2.try_into().unwrap())
        .with_objects(genesis_objects.clone())
        .build();
    let genesis = network_config.genesis;
    let key1 = network_config.validator_configs[0]
        .authority_key_pair()
        .copy();
    let key2 = network_config.validator_configs[1]
        .authority_key_pair()
        .copy();
    let authority1 =
        init_state_with_objects_and_committee(genesis_objects.clone(), &genesis, &key1).await;
    let authority2 = init_state_with_objects_and_committee(genesis_objects, &genesis, &key2).await;
    let rgp = authority1.reference_gas_price_for_testing().unwrap();

    let sequence = |authority: Arc<AuthorityState>, transaction: TransactionEnvelope| async move {
        let (schedulables, assigned_versions) = authority
            .epoch_store_for_testing()
            .process_consensus_transactions_for_tests(
                vec![SequencedConsensusTransaction::new_test(
                    ConsensusTransaction::new_user_transaction(transaction),
                )],
                &Arc::new(CheckpointServiceNoop {}),
                authority.get_object_cache_reader().as_ref(),
                &authority.metrics,
                true,
                &authority,
            )
            .await
            .unwrap();
        (
            schedulables
                .into_iter()
                .map(|schedulable| schedulable.as_tx().unwrap().clone())
                .collect::<Vec<_>>(),
            assigned_versions.into_map(),
        )
    };
    let execute = |authority: Arc<AuthorityState>,
                   executable: VerifiedExecutableTransaction,
                   assigned_versions: Vec<VersionAssignment>| async move {
        let epoch_store = authority.epoch_store_for_testing();
        let digest = *executable.digest();
        epoch_store.assign_to_a_new_commit_for_testing(&[executable.key()]);
        authority.execution_scheduler().enqueue_transactions(
            vec![(
                executable,
                ExecutionEnv::new().with_assigned_versions(assigned_versions),
            )],
            &epoch_store,
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            authority
                .get_transaction_cache_reader()
                .try_notify_read_executed_effects("", &[digest]),
        )
        .await
        .expect("the transaction did not execute")
        .unwrap()
        .pop()
        .unwrap()
    };
    let next_version = |authority: &AuthorityState| {
        authority
            .epoch_store_for_testing()
            .get_next_object_version(&shared_object_id)
    };

    // Every combination of the second validator's two choices, twice.
    let choices = [(false, false), (false, true), (true, false), (true, true)]
        .into_iter()
        .cycle();
    for (gas_object, (sequenced_first, sequenced_again)) in gas_objects.iter().zip(choices) {
        let gas_ref = authority1
            .get_object(&gas_object.id())
            .unwrap()
            .object_ref();
        let data = Transaction::new_move_call(
            sender,
            ObjectId::FRAMEWORK,
            Identifier::from_static("object_basics"),
            Identifier::from_static("create"),
            vec![],
            gas_ref,
            vec![
                CallArg::Shared(SharedObjectReference::new(
                    shared_object_id,
                    initial_shared_version,
                    true,
                )),
                CallArg::Pure(16u64.to_le_bytes().to_vec()),
                CallArg::pure(&AccountAddress::new(sender.into_bytes())),
            ],
            TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
            rgp,
        )
        .unwrap();
        let transaction: TransactionEnvelope = authority1
            .epoch_store_for_testing()
            .verify_transaction(to_sender_signed_transaction(data, &sender_key))
            .unwrap()
            .into();
        let digest = *transaction.digest();

        let (mut executables, assigned_versions) =
            sequence(authority1.clone(), transaction.clone()).await;
        assert_eq!(executables.len(), 1);
        let executable = executables.pop().unwrap();
        let effects1 = execute(
            authority1.clone(),
            executable.clone(),
            assigned_versions
                .get(&executable.key())
                .cloned()
                .unwrap_or_default(),
        )
        .await;
        let next_version1 = next_version(&authority1);

        let (second_copy, second_copy_versions) =
            sequence(authority1.clone(), transaction.clone()).await;
        assert!(
            second_copy.is_empty(),
            "a second copy must not be scheduled"
        );
        assert!(second_copy_versions.is_empty());
        assert_eq!(next_version1, next_version(&authority1));
        assert_eq!(
            authority1
                .get_transaction_cache_reader()
                .get_executed_effects(&digest)
                .unwrap(),
            effects1
        );

        let effects2 = if sequenced_first {
            let (mut executables, assigned_versions) =
                sequence(authority2.clone(), transaction.clone()).await;
            assert_eq!(executables.len(), 1);
            let executable = executables.pop().unwrap();
            let assigned = assigned_versions
                .get(&executable.key())
                .cloned()
                .unwrap_or_default();
            execute(authority2.clone(), executable, assigned).await
        } else {
            let assigned = authority2
                .epoch_store_for_testing()
                .acquire_shared_version_assignments_from_effects(
                    &executable,
                    &effects1,
                    authority2.get_object_cache_reader().as_ref(),
                )
                .unwrap();
            let effects2 = execute(authority2.clone(), executable, assigned).await;
            // The first commit holding it keeps it, so that it reaches the
            // checkpoint as on the first validator; the scheduler skips running
            // it again.
            let (scheduled, _) = sequence(authority2.clone(), transaction.clone()).await;
            assert_eq!(
                scheduled
                    .iter()
                    .map(|executable| *executable.digest())
                    .collect::<Vec<_>>(),
                vec![digest]
            );
            effects2
        };
        if sequenced_again {
            let (scheduled, _) = sequence(authority2.clone(), transaction.clone()).await;
            assert!(scheduled.is_empty());
        }

        assert_eq!(effects1, effects2);
        assert_eq!(
            authority2
                .get_transaction_cache_reader()
                .get_executed_effects(&digest)
                .unwrap(),
            effects2
        );
        assert_eq!(next_version(&authority1), next_version(&authority2));
    }
}

#[sim_test]
async fn test_choose_next_system_packages() {
    telemetry_subscribers::init_for_testing();
    let o1 = random_object_ref();
    let o2 = random_object_ref();
    let o3 = random_object_ref();

    fn sort(mut v: Vec<ObjectReference>) -> Vec<ObjectReference> {
        v.sort();
        v
    }

    fn ver(v: u64) -> ProtocolVersion {
        ProtocolVersion::new(v)
    }

    macro_rules! make_capabilities {
        ($v: expr, $name: expr, $packages: expr) => {
            AuthorityCapabilitiesV1::new(
                $name,
                Chain::Unknown,
                SupportedProtocolVersions::new_for_testing(1, $v),
                $packages,
            )
        };

        ($v: expr, $name: expr, $packages: expr, $digest: expr) => {{
            let mut cap = AuthorityCapabilitiesV1::new(
                $name,
                Chain::Unknown,
                SupportedProtocolVersions::new_for_testing(1, $v),
                $packages,
            );

            for (version, digest) in cap.supported_protocol_versions.versions.iter_mut() {
                if version.as_u64() == $v {
                    *digest = $digest;
                }
            }

            cap
        }};
    }

    let committee = Committee::new_simple_test_committee().0;
    let v = &committee.voting_rights;
    let protocol_config_digest = SupportedProtocolVersionsWithHashes::protocol_config_digest(
        &ProtocolConfig::get_for_version(ProtocolVersion::new(1), Chain::Unknown),
    );
    let buffer_stake_for_protocol_upgrade_bps_for_testing = 7500;

    // Create an active validators list for testing
    // get_validators_supporting_protocol_version
    let active_validators: Vec<AggregateAuthorityPublicKey> = v
        .iter()
        .map(|(name, _weight)| committee.public_key(name).unwrap().clone())
        .collect();

    // all validators agree on new system packages, but without a new protocol
    // version, so no upgrade.
    let capabilities = vec![
        make_capabilities!(1, v[0].0, vec![o1, o2]),
        make_capabilities!(1, v[1].0, vec![o1, o2]),
        make_capabilities!(1, v[2].0, vec![o1, o2]),
        make_capabilities!(1, v[3].0, vec![o1, o2]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(1));
    assert_eq!(result.2, vec![]);

    // Verify get_validators_supporting_protocol_version returns correct validators
    // for decided version
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0, // decided protocol version
        result.1, // protocol digest
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support version 1

    // one validator disagrees, stake buffer means no upgrade
    let capabilities = vec![
        make_capabilities!(2, v[0].0, vec![o1, o2]),
        make_capabilities!(2, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o2]),
        make_capabilities!(2, v[3].0, vec![o1, o3]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(1));
    assert_eq!(result.2, vec![]);

    // Verify get_validators_supporting_protocol_version returns correct validators
    // for decided version
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0, // decided protocol version
        result.1, // protocol digest
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators still support version 1

    // Now 2f+1 is enough to upgrade
    let buffer_stake_for_protocol_upgrade_bps_for_testing = 0;

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(2));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    // for decided version
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0, // decided protocol version (ver(2))
        result.1, // protocol digest
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support

    // committee is split, can't upgrade even with 0 stake buffer
    let capabilities = vec![
        make_capabilities!(2, v[0].0, vec![o1, o2]),
        make_capabilities!(2, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o3]),
        make_capabilities!(2, v[3].0, vec![o1, o3]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(1));
    assert_eq!(result.2, vec![]);

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support version 1 without upgrading

    // all validators agree on packages, and a proto upgrade
    let capabilities = vec![
        make_capabilities!(2, v[0].0, vec![o1, o2]),
        make_capabilities!(2, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o2]),
        make_capabilities!(2, v[3].0, vec![o1, o2]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(2));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support version 2

    // all validators agree on packages, but not protocol version.
    let capabilities = vec![
        make_capabilities!(1, v[0].0, vec![o1, o2]),
        make_capabilities!(1, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o2]),
        make_capabilities!(2, v[3].0, vec![o1, o2]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(1));
    assert_eq!(result.2, vec![]);

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support version 1  without making an upgrade

    // all validators support 3, so we advance by multiple versions at once.
    let capabilities = vec![
        make_capabilities!(3, v[0].0, vec![o1, o2]),
        make_capabilities!(3, v[1].0, vec![o1, o2]),
        make_capabilities!(3, v[2].0, vec![o1, o2]),
        make_capabilities!(3, v[3].0, vec![o1, o3]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(3));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support version 3

    // one validator is having a problem with packages, so its vote does not count.
    let capabilities = vec![
        make_capabilities!(2, v[0].0, vec![]),
        make_capabilities!(1, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o2]),
        make_capabilities!(2, v[3].0, vec![o1, o2]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(1));
    assert_eq!(result.2, vec![]);

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support version 1

    let capabilities = vec![
        make_capabilities!(3, v[0].0, vec![o1, o2]),
        make_capabilities!(3, v[1].0, vec![o1, o2]),
        make_capabilities!(4, v[2].0, vec![o1, o2]),
        make_capabilities!(5, v[3].0, vec![o1, o2]),
    ];

    // packages are identical between all currently supported versions, so we can
    // upgrade to 3 which is the highest supported version
    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(3));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support version 3

    let capabilities = vec![
        make_capabilities!(2, v[0].0, vec![]),
        make_capabilities!(2, v[1].0, vec![]),
        make_capabilities!(3, v[2].0, vec![o1, o2]),
        make_capabilities!(3, v[3].0, vec![o1, o3]),
    ];

    // Even though 2f+1 validators agree on version 2, we don't have an agreement
    // about the packages. In this situation it is likely that (v2, []) is a
    // valid upgrade, but we don't have a way to detect that. The upgrade simply
    // won't happen until everyone moves to 3.
    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(1));
    assert_eq!(result.2, sort(vec![]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support version 1

    // all validators support 2, but they disagree on the digest of the protocol
    // config for 2, so no upgrade happens.
    let digest_a = Digest::random();
    let digest_b = Digest::random();
    let capabilities = vec![
        make_capabilities!(2, v[0].0, vec![o1, o2], digest_a),
        make_capabilities!(2, v[1].0, vec![o1, o2], digest_a),
        make_capabilities!(2, v[2].0, vec![o1, o2], digest_b),
        make_capabilities!(2, v[3].0, vec![o1, o2], digest_b),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(1));
    assert_eq!(result.2, sort(vec![]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &active_validators,
        &capabilities,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // All validators support version 1

    // === Test cases with non-committee authorities (0 voting weight) ===

    // Create additional non-committee authorities with 0 voting weight
    // Generate more keys and skip the first 4 to avoid overlap with committee
    // members
    let all_keys = random_committee_key_pairs_of_size(7); // Generate 7 keys total
    let zero_weight_authorities: Vec<AuthorityName> = all_keys
        .iter()
        .skip(4) // Skip the first 4 keys that are used by the committee
        .take(3) // Take the next 3 keys for zero-weight authorities
        .map(|key| AuthorityName::from(key.public()))
        .collect();

    // Create expanded active_validators list including zero-weight authorities
    let mut all_active_validators = active_validators;
    for (i, _auth) in zero_weight_authorities.iter().enumerate() {
        all_active_validators.push(all_keys[4 + i].public().clone()); // Indices 4, 5, 6 for zero-weight authorities
    }

    // Test 1: Zero-weight authorities support the same version as quorum - should
    // not affect an outcome
    let capabilities_with_zero_weight = vec![
        make_capabilities!(2, v[0].0, vec![o1, o2]),
        make_capabilities!(2, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o2]),
        make_capabilities!(2, v[3].0, vec![o1, o2]),
        // Zero-weight authorities supporting the same version
        make_capabilities!(2, zero_weight_authorities[0], vec![o1, o2]),
        make_capabilities!(2, zero_weight_authorities[1], vec![o1, o2]),
        make_capabilities!(2, zero_weight_authorities[2], vec![o1, o2]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities_with_zero_weight.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(2));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    // including zero-weight authorities
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &all_active_validators,
        &capabilities_with_zero_weight,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3, 4, 5, 6]); // All validators (including zero-weight) support version 2

    // Test 2: Zero-weight authorities support a higher version than quorum
    let capabilities_higher_version = vec![
        make_capabilities!(2, v[0].0, vec![o1, o2]),
        make_capabilities!(2, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o2]),
        make_capabilities!(2, v[3].0, vec![o1, o2]),
        // Zero-weight authorities supporting higher version
        make_capabilities!(3, zero_weight_authorities[0], vec![o1, o2]),
        make_capabilities!(4, zero_weight_authorities[1], vec![o1, o2]),
        make_capabilities!(5, zero_weight_authorities[2], vec![o1, o2]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities_higher_version.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(2));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &all_active_validators,
        &capabilities_higher_version,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3, 4, 5, 6]); // All validators support version 2 (zero-weight authorities support higher versions)

    // Test 3: Zero-weight authorities support lower version than quorum
    let capabilities_lower_version = vec![
        make_capabilities!(3, v[0].0, vec![o1, o2]),
        make_capabilities!(3, v[1].0, vec![o1, o2]),
        make_capabilities!(3, v[2].0, vec![o1, o2]),
        make_capabilities!(3, v[3].0, vec![o1, o2]),
        // Zero-weight authorities supporting lower version
        make_capabilities!(1, zero_weight_authorities[0], vec![o1, o2]),
        make_capabilities!(2, zero_weight_authorities[1], vec![o1, o2]),
        make_capabilities!(1, zero_weight_authorities[2], vec![o1, o2]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities_lower_version.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(3));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &all_active_validators,
        &capabilities_lower_version,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3]); // Only the committee validators support version 3

    // Test 4: Zero-weight authorities support different objects/capabilities
    let capabilities_different_objects = vec![
        make_capabilities!(2, v[0].0, vec![o1, o2]),
        make_capabilities!(2, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o2]),
        make_capabilities!(2, v[3].0, vec![o1, o2]),
        // Zero-weight authorities with different capabilities
        make_capabilities!(2, zero_weight_authorities[0], vec![o1, o3]),
        make_capabilities!(2, zero_weight_authorities[1], vec![o2, o3]),
        make_capabilities!(2, zero_weight_authorities[2], vec![o3]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities_different_objects.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(2));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &all_active_validators,
        &capabilities_different_objects,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3, 4, 5, 6]); // All validators support version 2

    // Test 5: Edge case - Only capabilities from zero-weight authorities
    let capabilities_only_zero_weight = vec![
        // Committee validators with no capabilities (empty packages)
        make_capabilities!(1, v[0].0, vec![]),
        make_capabilities!(1, v[1].0, vec![]),
        make_capabilities!(1, v[2].0, vec![]),
        make_capabilities!(1, v[3].0, vec![]),
        // Only zero-weight authorities have capabilities
        make_capabilities!(2, zero_weight_authorities[0], vec![o1, o2]),
        make_capabilities!(3, zero_weight_authorities[1], vec![o1, o2]),
        make_capabilities!(4, zero_weight_authorities[2], vec![o1, o2]),
    ];

    // Should not upgrade since zero-weight authorities cannot form a quorum
    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities_only_zero_weight.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(1));
    assert_eq!(result.2, vec![]);

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &all_active_validators,
        &capabilities_only_zero_weight,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3, 4, 5, 6]); // All validators support version 1

    // Test 6: Zero-weight authorities with conflicting capabilities don't interfere
    let capabilities_conflicting_zero_weight = vec![
        // Committee forming quorum for v2 with o1,o2
        make_capabilities!(2, v[0].0, vec![o1, o2]),
        make_capabilities!(2, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o2]),
        make_capabilities!(1, v[3].0, vec![o1, o3]), // One disagreeing committee member
        // Zero-weight authorities with completely different proposals
        make_capabilities!(3, zero_weight_authorities[0], vec![o2, o3]),
        make_capabilities!(4, zero_weight_authorities[1], vec![o1, o3]),
        make_capabilities!(5, zero_weight_authorities[2], vec![o3]),
    ];

    // Should upgrade to v2 with o1,o2 despite zero-weight conflicting opinions
    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities_conflicting_zero_weight.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(2));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &all_active_validators,
        &capabilities_conflicting_zero_weight,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 4, 5, 6]); // Committee validators [0,1,2] + zero-weight authorities [4,5,6] support version 2

    // Test 7: Mixed scenario - some zero-weight authorities agree with quorum,
    // others don't
    let capabilities_mixed_agreement = vec![
        make_capabilities!(2, v[0].0, vec![o1, o2]),
        make_capabilities!(2, v[1].0, vec![o1, o2]),
        make_capabilities!(2, v[2].0, vec![o1, o2]),
        make_capabilities!(2, v[3].0, vec![o1, o2]),
        // Some zero-weight authorities agree
        make_capabilities!(2, zero_weight_authorities[0], vec![o1, o2]),
        // Others disagree with version
        make_capabilities!(1, zero_weight_authorities[1], vec![o1, o2]),
        // Others disagree with packages
        make_capabilities!(2, zero_weight_authorities[2], vec![o1, o3]),
    ];

    let result = AuthorityState::choose_protocol_version_and_system_packages_v1(
        ProtocolVersion::MIN,
        protocol_config_digest,
        &committee,
        capabilities_mixed_agreement.clone(),
        buffer_stake_for_protocol_upgrade_bps_for_testing,
    );
    assert_eq!(result.0, ver(2));
    assert_eq!(result.2, sort(vec![o1, o2]));

    // Verify get_validators_supporting_protocol_version returns correct validators
    let supporting_validators = AuthorityState::get_validators_supporting_protocol_version(
        result.0,
        result.1,
        &all_active_validators,
        &capabilities_mixed_agreement,
    );
    assert_eq!(supporting_validators, vec![0, 1, 2, 3, 4, 6]); // Committee validators [0,1,2,3] + agreeing zero-weight authorities [4,6] support version 2
}

#[tokio::test]
async fn test_gas_smashing() {
    // run a create move object transaction with a given set o gas coins and a
    // budget
    async fn create_obj(
        sender: Address,
        sender_key: AccountPrivateKey,
        gas_coins: Vec<Object>,
        gas_budget: u64,
    ) -> (Arc<AuthorityState>, TransactionEffects) {
        let object_ids: Vec<_> = gas_coins.iter().map(|obj| obj.id()).collect();
        let (authority_state, pkg_ref) = init_state_with_objects_and_object_basics(gas_coins).await;
        let effects = create_move_object_with_gas_coins(
            &pkg_ref.object_id,
            &authority_state,
            &object_ids,
            gas_budget,
            &sender,
            &sender_key,
        )
        .await
        .unwrap();
        (authority_state, effects)
    }

    // make a `coin_num` coins distributing `gas_amount` across them
    fn make_gas_coins(owner: Address, gas_amount: u64, coin_num: u64) -> Vec<Object> {
        let mut objects = vec![];
        let coin_balance = gas_amount / coin_num;
        for _ in 1..coin_num {
            let gas_object_id = ObjectId::random();
            objects.push(Object::with_id_owner_gas_for_testing(
                gas_object_id,
                owner,
                coin_balance,
            ));
        }
        // in case integer division dropped something, make a coin with whatever is left
        let amount_left = gas_amount - (coin_balance * (coin_num - 1));
        let gas_object_id = ObjectId::random();
        objects.push(Object::with_id_owner_gas_for_testing(
            gas_object_id,
            owner,
            amount_left,
        ));
        objects
    }

    // run an object creation transaction with the given amount of gas and coins
    async fn run_and_check(
        reference_gas_used: u64,
        coin_num: u64,
        budget: u64,
        success: bool,
    ) -> u64 {
        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
        let gas_coins = make_gas_coins(sender, reference_gas_used, coin_num);
        let gas_coin_ids: Vec<_> = gas_coins.iter().map(|obj| obj.id()).collect();
        let (state, effects) = create_obj(sender, sender_key, gas_coins, budget).await;
        // check transaction
        if success {
            assert!(effects.status().is_success());
        } else {
            assert!(effects.status().is_failure());
        }
        // gas object in effects is first coin in vector of coins
        assert_eq!(gas_coin_ids[0], effects.gas_object().reference().object_id);
        // object is created on success and gas at position 0 mutated
        let created = usize::from(success);
        assert_eq!(
            (effects.created().len(), effects.mutated().len()),
            (created, 1)
        );
        // extra coin are deleted
        assert_eq!(effects.deleted().len() as u64, coin_num - 1);
        for gas_coin_id in &gas_coin_ids[1..] {
            assert!(
                effects
                    .deleted()
                    .iter()
                    .any(|deleted| deleted.object_id == *gas_coin_id)
            );
        }
        // balance on first coin is correct
        let balance =
            iota_types::gas::get_gas_balance(&state.get_object(&gas_coin_ids[0]).unwrap()).unwrap();
        let gas_used = effects.gas_cost_summary().gas_used();
        assert!(reference_gas_used > balance);
        assert_eq!(reference_gas_used, balance + gas_used);
        gas_used
    }

    // get the cost of the transaction so we can play with multiple gas coins
    // 100,000 should be enough money for that transaction.
    let gas_used = run_and_check(100_000_000, 1, 100_000_000, true).await;

    // add something to the gas used to account for multiple gas coins being charged
    // for
    let reference_gas_used = gas_used + 1_000;
    let three_coin_gas = run_and_check(reference_gas_used, 3, reference_gas_used, true).await;
    run_and_check(reference_gas_used, 10, reference_gas_used - 100, true).await;

    // make less then required to succeed
    let reference_gas_used = gas_used - 1;
    run_and_check(reference_gas_used, 2, reference_gas_used - 10, false).await;
    run_and_check(reference_gas_used, 30, reference_gas_used, false).await;
    // use a small amount less than what 3 coins above reported (with success)
    run_and_check(three_coin_gas, 3, three_coin_gas - 1, false).await;
}

#[tokio::test]
async fn test_for_inc_201_dev_inspect() {
    use iota_move_build::BuildConfig;

    let sender = Address::random();
    let gas_object_id = ObjectId::random();
    let (_, fullnode, _) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;

    // Module bytes
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("src/unit_tests/data/publish_with_event");
    let modules = BuildConfig::new_for_testing()
        .build(&path)
        .unwrap()
        .get_package_bytes(false);

    let mut builder = ProgrammableTransactionBuilder::new();
    builder.command(Command::new_publish(
        modules,
        BuiltInFramework::all_package_ids(),
    ));
    let kind = TransactionKind::new_programmable(builder.finish());
    let result = dev_inspect(
        &fullnode,
        sender,
        kind,
        Some(fullnode.reference_gas_price_for_testing().unwrap() + 1000),
    )
    .unwrap();
    let events = simulated_events(&fullnode, &result);

    assert_eq!(1, events.data.len());
    assert_eq!(
        "PublishEvent".to_string(),
        events.data[0].struct_tag.name().to_string()
    );
    assert_eq!(json!({"foo":"bar"}), events.data[0].parsed_json);
}

#[tokio::test]
async fn test_for_inc_201_dry_run() {
    use iota_move_build::BuildConfig;

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (_, fullnode, _) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;

    // Module bytes
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("src/unit_tests/data/publish_with_event");
    let modules = BuildConfig::new_for_testing()
        .build(&path)
        .unwrap()
        .get_package_bytes(false);

    let mut builder = ProgrammableTransactionBuilder::new();
    builder.publish_immutable(modules, BuiltInFramework::all_package_ids());
    let kind = TransactionKind::new_programmable(builder.finish());

    let rgp = fullnode.reference_gas_price_for_testing().unwrap();
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![],
        TEST_ONLY_GAS_UNIT_FOR_PUBLISH * rgp,
        rgp,
    );

    let signed = to_sender_signed_transaction(txn, &sender_key);
    let result = fullnode
        .simulate_transaction(signed.data().transaction().clone(), VmChecks::Enabled)
        .unwrap();
    assert_eq!(result.effects.status(), &ExecutionStatus::Success);

    let events = simulated_events(&fullnode, &result);
    assert_eq!(1, events.data.len());
    assert_eq!(
        "PublishEvent".to_string(),
        events.data[0].struct_tag.name().to_string()
    );
    assert_eq!(json!({"foo":"bar"}), events.data[0].parsed_json);
}

/// A query for a transaction's events is answered from the transaction
/// itself, before its checkpoint exists: an executed transaction's event
/// comes back without a timestamp, one without events gives an empty page,
/// and a cursor naming another transaction's event is refused.
#[tokio::test]
async fn test_transaction_events_are_queryable_before_their_checkpoint() {
    use iota_json_rpc_types::EventFilter;
    use iota_storage::{
        key_value_store::TransactionKeyValueStore, key_value_store_metrics::KeyValueStoreMetrics,
    };
    use iota_types::event::EventID;

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (validator, fullnode, object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;

    let create = |value: u64| {
        call_move_(
            &validator,
            Some(&fullnode),
            &gas_object_id,
            &sender,
            &sender_key,
            &object_basics.object_id,
            "object_basics",
            "create",
            vec![],
            vec![
                TestCallArg::Pure(bcs::to_bytes(&value).unwrap()),
                TestCallArg::Pure(bcs::to_bytes(&sender).unwrap()),
            ],
            false,
        )
    };
    let created = create(1).await.unwrap();
    let first = created.created()[0].reference().object_id;
    let second = create(2).await.unwrap().created()[0].reference().object_id;
    let update = call_move_(
        &validator,
        Some(&fullnode),
        &gas_object_id,
        &sender,
        &sender_key,
        &object_basics.object_id,
        "object_basics",
        "update",
        vec![],
        vec![TestCallArg::Object(first), TestCallArg::Object(second)],
        false,
    )
    .await
    .unwrap();
    assert!(update.status().is_success());

    let kv_store = Arc::new(TransactionKeyValueStore::new(
        "rocksdb",
        KeyValueStoreMetrics::new_for_tests(),
        fullnode.clone(),
    ));
    let query = |digest, cursor| {
        fullnode.query_events(
            &kv_store,
            EventFilter::Transaction(digest),
            cursor,
            10,
            false,
        )
    };

    let events = query(*update.transaction_digest(), None).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id.tx_digest, *update.transaction_digest());
    assert_eq!(
        events[0].timestamp_ms, None,
        "the transaction has no checkpoint yet"
    );

    let events = query(*created.transaction_digest(), None).await.unwrap();
    assert!(events.is_empty());

    let foreign_cursor = EventID {
        tx_digest: *created.transaction_digest(),
        event_seq: 0,
    };
    assert!(
        query(*update.transaction_digest(), Some(foreign_cursor))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn test_function_not_found() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object_id = ObjectId::random();
    let (_, fullnode, _) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas_object_id)]).await;

    let mut builder = ProgrammableTransactionBuilder::new();
    builder
        .move_call(
            ObjectId::STD,
            Identifier::OPTION_MODULE,
            Identifier::from_static("bad_function"),
            vec![],
            vec![],
        )
        .unwrap();
    let kind = TransactionKind::new_programmable(builder.finish());

    let rgp = fullnode.reference_gas_price_for_testing().unwrap();
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![],
        TEST_ONLY_GAS_UNIT_FOR_PUBLISH * rgp,
        rgp,
    );

    let signed = to_sender_signed_transaction(txn, &sender_key);
    let result = fullnode
        .simulate_transaction(signed.data().transaction().clone(), VmChecks::Enabled)
        .unwrap();
    let effects: IotaTransactionBlockEffects = result.effects.clone().try_into().unwrap();
    assert_eq!(
        effects.status(),
        &IotaExecutionStatus::Failure {
            error: "Function Not Found in command 0".to_string(),
        }
    );

    assert_eq!(execution_error_source(&result), Some("Could not resolve function 'bad_function' in module 0000000000000000000000000000000000000000000000000000000000000001::option".to_string()),)
}

#[tokio::test]
async fn test_arity_mismatch() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas = ObjectId::random();
    let obj_id = ObjectId::random();
    let (_, authority, _) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![(sender, gas), (sender, obj_id)])
            .await;

    let mut builder = ProgrammableTransactionBuilder::new();
    builder
        .move_call(
            ObjectId::STD,
            Identifier::OPTION_MODULE,
            Identifier::from_static("is_none"),
            vec![TypeTag::U64],
            vec![],
        )
        .unwrap();
    let kind = TransactionKind::new_programmable(builder.finish());

    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![],
        TEST_ONLY_GAS_UNIT_FOR_PUBLISH * rgp,
        rgp,
    );

    let signed = to_sender_signed_transaction(txn, &sender_key);
    let result = authority
        .simulate_transaction(signed.data().transaction().clone(), VmChecks::Enabled)
        .unwrap();
    let effects: IotaTransactionBlockEffects = result.effects.clone().try_into().unwrap();
    assert_eq!(
        effects.status(),
        &IotaExecutionStatus::Failure {
            error: "Arity mismatch for Move function. The number of arguments does not match the number of parameters in command 0".to_string(),
        }
    );

    assert_eq!(
        execution_error_source(&result),
        Some("Expected 1 argument calling function 'is_none', but found 0".to_string()),
    )
}

#[tokio::test]
async fn test_publish_transitive_dependencies_ok() {
    use iota_move_build::BuildConfig;

    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas_id = ObjectId::random();
    let state = init_state_with_ids(vec![(sender, gas_id)]).await;
    let rgp = state.reference_gas_price_for_testing().unwrap();

    // Get gas object
    let gas_object = state.get_object(&gas_id).unwrap();
    let gas_ref = gas_object.object_ref();

    // Publish `package C`
    let mut package_c_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    package_c_path.extend(["src", "unit_tests", "data", "transitive_dependencies", "c"]);

    // Set `c` to 0x0 address so that compiler doesn't complain about
    // this being a non-zero address when publishing. We can't set the address
    // in the manifest either, because then we'll get a "Conflicting addresses"
    // if we try to set `c`'s address via `additional_named_addresses`.
    let mut build_config = BuildConfig::new_for_testing();
    build_config
        .config
        .additional_named_addresses
        .insert("c".to_string(), AccountAddress::ZERO);

    let modules = build_config
        .build(&package_c_path)
        .unwrap()
        .get_package_bytes(/* with_unpublished_deps */ false);

    let mut builder = ProgrammableTransactionBuilder::new();
    builder.publish_immutable(modules, vec![]);
    let kind = TransactionKind::new_programmable(builder.finish());
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![gas_ref],
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );
    let signed = to_sender_signed_transaction(txn, &key);
    let txn_effects = send_and_confirm_transaction(&state, signed)
        .await
        .unwrap()
        .1
        .into_data();
    let object_ref_c = *txn_effects.created()[0].reference();
    let gas_ref = *txn_effects.gas_object().reference();

    // Publish `package B`
    let mut package_b_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    package_b_path.extend(["src", "unit_tests", "data", "transitive_dependencies", "b"]);

    let mut build_config = BuildConfig::new_for_testing();
    build_config.config.additional_named_addresses.extend([
        ("b".to_string(), AccountAddress::ZERO),
        (
            "c".to_string(),
            AccountAddress::new(object_ref_c.object_id.into_bytes()),
        ),
    ]);

    let modules = build_config
        .build(&package_b_path)
        .unwrap()
        .get_package_bytes(/* with_unpublished_deps */ false);

    let mut builder = ProgrammableTransactionBuilder::new();

    builder.publish_immutable(modules, vec![object_ref_c.object_id]); // Note: B depends on C

    let kind = TransactionKind::new_programmable(builder.finish());
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![gas_ref],
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );
    let signed = to_sender_signed_transaction(txn, &key);
    let txn_effects = send_and_confirm_transaction(&state, signed)
        .await
        .unwrap()
        .1
        .into_data();
    let object_ref_b = *txn_effects.created()[0].reference();
    let gas_ref = *txn_effects.gas_object().reference();

    // Publish `package A`
    let mut package_a_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    package_a_path.extend(["src", "unit_tests", "data", "transitive_dependencies", "a"]);

    let mut build_config = BuildConfig::new_for_testing();
    build_config.config.additional_named_addresses.extend([
        ("a".to_string(), AccountAddress::ZERO),
        (
            "b".to_string(),
            AccountAddress::new(object_ref_b.object_id.into_bytes()),
        ),
        (
            "c".to_string(),
            AccountAddress::new(object_ref_c.object_id.into_bytes()),
        ),
    ]);

    let modules = build_config
        .build(&package_a_path)
        .unwrap()
        .get_package_bytes(/* with_unpublished_deps */ false);

    let mut builder = ProgrammableTransactionBuilder::new();

    builder.publish_immutable(
        modules,
        vec![object_ref_b.object_id, object_ref_c.object_id],
    ); // Note: A depends on B and C.

    let kind = TransactionKind::new_programmable(builder.finish());
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![gas_ref],
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );
    let signed = to_sender_signed_transaction(txn, &key);
    let txn_effects = send_and_confirm_transaction(&state, signed)
        .await
        .unwrap()
        .1
        .into_data();
    let object_ref_a = *txn_effects.created()[0].reference();
    let gas_ref = *txn_effects.gas_object().reference();

    // Publish `package root`
    let mut package_root_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    package_root_path.extend([
        "src",
        "unit_tests",
        "data",
        "transitive_dependencies",
        "root",
    ]);

    let mut build_config = BuildConfig::new_for_testing();
    build_config.config.additional_named_addresses.extend([
        ("examples".to_string(), AccountAddress::ZERO),
        (
            "a".to_string(),
            AccountAddress::new(object_ref_a.object_id.into_bytes()),
        ),
        (
            "b".to_string(),
            AccountAddress::new(object_ref_b.object_id.into_bytes()),
        ),
        (
            "c".to_string(),
            AccountAddress::new(object_ref_c.object_id.into_bytes()),
        ),
    ]);

    let modules = build_config
        .build(&package_root_path)
        .unwrap()
        .get_package_bytes(/* with_unpublished_deps */ false);

    let mut builder = ProgrammableTransactionBuilder::new();
    let mut deps = BuiltInFramework::all_package_ids();
    // Note: root depends on A, B, C.
    deps.extend([
        object_ref_a.object_id,
        object_ref_b.object_id,
        object_ref_c.object_id,
    ]);
    builder.publish_immutable(modules, deps);

    let kind = TransactionKind::new_programmable(builder.finish());
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![gas_ref],
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH * 2,
        rgp,
    );
    let signed = to_sender_signed_transaction(txn, &key);

    let status = send_and_confirm_transaction(&state, signed)
        .await
        .unwrap()
        .1
        .into_data()
        .into_status();

    assert!(status.is_success(), "Transaction failed: {status:?}");
}

#[tokio::test]
async fn test_publish_missing_dependency() {
    use iota_move_build::BuildConfig;

    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas_id = ObjectId::random();
    let state = init_state_with_ids(vec![(sender, gas_id)]).await;

    // Get gas object
    let gas_object = state.get_object(&gas_id).unwrap();
    let gas_ref = gas_object.object_ref();

    // Module bytes
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.extend(["src", "unit_tests", "data", "object_basics"]);

    let modules = BuildConfig::new_for_testing()
        .build(&path)
        .unwrap()
        .get_package_bytes(/* with_unpublished_deps */ false);

    let mut builder = ProgrammableTransactionBuilder::new();
    builder.publish_immutable(modules, vec![ObjectId::FRAMEWORK]);
    let kind = TransactionKind::new_programmable(builder.finish());

    let rgp = state.reference_gas_price_for_testing().unwrap();
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![gas_ref],
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );

    let signed = to_sender_signed_transaction(txn, &key);
    let (failure, _) = send_and_confirm_transaction(&state, signed)
        .await
        .unwrap()
        .1
        .into_data()
        .into_status()
        .unwrap_err();

    assert_eq!(ExecutionError::PublishUpgradeMissingDependency, failure);
}

#[tokio::test]
async fn test_publish_missing_transitive_dependency() {
    use iota_move_build::BuildConfig;

    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas_id = ObjectId::random();
    let state = init_state_with_ids(vec![(sender, gas_id)]).await;

    // Get gas object
    let gas_object = state.get_object(&gas_id).unwrap();
    let gas_ref = gas_object.object_ref();

    // Module bytes
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.extend(["src", "unit_tests", "data", "object_basics"]);

    let modules = BuildConfig::new_for_testing()
        .build(&path)
        .unwrap()
        .get_package_bytes(/* with_unpublished_deps */ false);

    let mut builder = ProgrammableTransactionBuilder::new();
    builder.publish_immutable(modules, vec![ObjectId::STD]);
    let kind = TransactionKind::new_programmable(builder.finish());

    let rgp = state.reference_gas_price_for_testing().unwrap();
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![gas_ref],
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );

    let signed = to_sender_signed_transaction(txn, &key);
    let (failure, _) = send_and_confirm_transaction(&state, signed)
        .await
        .unwrap()
        .1
        .into_data()
        .into_status()
        .unwrap_err();

    assert_eq!(ExecutionError::PublishUpgradeMissingDependency, failure);
}

#[tokio::test]
async fn test_publish_not_a_package_dependency() {
    use iota_move_build::BuildConfig;

    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas_id = ObjectId::random();
    let state = init_state_with_ids(vec![(sender, gas_id)]).await;

    // Get gas object
    let gas_object = state.get_object(&gas_id).unwrap();
    let gas_ref = gas_object.object_ref();

    // Module bytes
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.extend(["src", "unit_tests", "data", "object_basics"]);

    let modules = BuildConfig::new_for_testing()
        .build(&path)
        .unwrap()
        .get_package_bytes(/* with_unpublished_deps */ false);

    let mut builder = ProgrammableTransactionBuilder::new();
    let mut deps = BuiltInFramework::all_package_ids();
    // One of these things is not like the others
    deps.push(ObjectId::SYSTEM_STATE);
    builder.publish_immutable(modules, deps);
    let kind = TransactionKind::new_programmable(builder.finish());

    let rgp = state.reference_gas_price_for_testing().unwrap();
    let txn = Transaction::new_with_gas_coins(
        kind,
        sender,
        vec![gas_ref],
        rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        rgp,
    );

    let signed = to_sender_signed_transaction(txn, &key);
    let failure = send_and_confirm_transaction(&state, signed)
        .await
        .unwrap_err();

    assert_eq!(
        IotaError::UserInput {
            error: UserInputError::MoveObjectAsPackage {
                object_id: ObjectId::SYSTEM_STATE
            }
        },
        failure,
    )
}

pub fn create_gas_objects(num: u32, owner: Address) -> Vec<Object> {
    let mut objects = vec![];
    for _ in 0..num {
        let gas_object_id = ObjectId::random();
        objects.push(Object::with_id_owner_for_testing(gas_object_id, owner));
    }
    objects
}

fn create_shared_objects(num: u32) -> Vec<Object> {
    let mut objects = vec![];
    for _ in 0..num {
        let shared_object_id = ObjectId::random();
        let shared_object = {
            let move_struct = MoveStruct::new_gas_coin(OBJECT_START_VERSION, shared_object_id, 10);
            let owner = Owner::Shared(move_struct.version());
            Object::new_move(move_struct, owner, TransactionDigest::GENESIS_MARKER)
        };
        objects.push(shared_object);
    }
    objects
}

async fn test_consensus_handler_per_object_congestion_control(
    mode: PerObjectCongestionControlMode,
    pcool: bool,
) {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

    // In this test, we tests transactions that operate on 2 shared objects. The
    // idea is that one of them is more expensive to operate on than the other.
    // And we want to test that the system will defer transactions that operate
    // on the more expensive object and allow transactions that operate on the
    // cheaper object to go through.
    //
    // We will create 2 batches of commits. So here, we create gas objects for each
    // of them separately.
    let shared_objects = create_shared_objects(2);

    let non_congested_tx_count = match mode {
        PerObjectCongestionControlMode::None => unreachable!(),
        PerObjectCongestionControlMode::TotalGasBudget
        | PerObjectCongestionControlMode::TotalComputationUnits => 5,
        PerObjectCongestionControlMode::TotalTxCount => 2,
    };
    let gas_objects_commit_1 = create_gas_objects(5 + non_congested_tx_count, sender);
    let gas_objects_commit_2 = create_gas_objects(non_congested_tx_count, sender);

    // Create the cluster with controlled per object congestion control.
    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_enable_pcool_flow_for_testing(pcool);
    protocol_config.set_per_object_congestion_control_mode_for_testing(mode);

    match mode {
        PerObjectCongestionControlMode::None => unreachable!(),
        PerObjectCongestionControlMode::TotalGasBudget
        | PerObjectCongestionControlMode::TotalComputationUnits => {
            protocol_config
                .set_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing(
                    200_000_000,
                );
            // Set the allowed overshoot to 0 to simplify the test.
            protocol_config.set_max_congestion_limit_overshoot_per_commit_for_testing(0);
        }
        PerObjectCongestionControlMode::TotalTxCount => {
            protocol_config
                .set_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing(2);
            // Set the allowed overshoot to 0 to simplify the test.
            protocol_config.set_max_congestion_limit_overshoot_per_commit_for_testing(0);
        }
    }
    protocol_config.set_max_deferral_rounds_for_congestion_control_for_testing(1000); // Set to a large number so that we don't hit this limit.
    let authority = TestAuthorityBuilder::new()
        .with_reference_gas_price(1000)
        .with_protocol_config(protocol_config)
        .build()
        .await;
    let mut genesis_objects = gas_objects_commit_1.clone();
    genesis_objects.extend(gas_objects_commit_2.clone());
    genesis_objects.extend(shared_objects.clone());
    authority.insert_genesis_objects(&genesis_objects);

    // Create first batch of commits. Here, we create 5 transactions that operate on
    // the first shared object with very high gas budget. And
    // `non_congested_tx_count` transactions that operate on the second shared
    // object with low gas budget (so that there won't be any congestion on the
    // second object).
    //
    // For transaction operates on the expensive object, we use gas price from 1000
    // to 5000, and for transaction operates on the cheaper object, we use gas
    // price of 1000.
    let mut transactions: Vec<TestTransaction> = vec![];
    for (index, gas_object) in gas_objects_commit_1.iter().enumerate() {
        let transaction = make_test_transaction_for_flow(
            pcool,
            &sender,
            &sender_key,
            &[],
            &[(
                if index < 5 {
                    shared_objects[0].id()
                } else {
                    shared_objects[1].id()
                },
                OBJECT_START_VERSION,
                true,
            )],
            &gas_object.object_ref(),
            &[&authority],
            12345,
            if index < 5 {
                Some(1000 * (index + 1) as u64)
            } else {
                Some(1000)
            },
            if index < 5 {
                Some(100_000_000)
            } else {
                Some(10_000_000)
            },
        )
        .await;
        transactions.push(transaction);
    }

    // We shuffle the transactions so that transactions in the list do not have any
    // order in terms of gas price.
    transactions.shuffle(&mut rand::rng());

    // Sends the first batch of transactions. We should expect that 2 transactions
    // operate on the expensive object should go through, and all transactions
    // operate on the cheaper object should go through. We also check that the
    // scheduled transactions on the expensive object have the highest gas price.
    let scheduled_txns = send_test_transactions_no_execution(&authority, &transactions, true).await;
    assert_eq!(scheduled_txns.0.len(), 2 + non_congested_tx_count as usize);
    for cert in scheduled_txns.0.iter() {
        let cert = cert.as_tx().unwrap();
        assert!(
            cert.data().transaction().gas_price() >= 4000
                || cert
                    .shared_input_objects()
                    .into_iter()
                    .any(|obj| { obj.object_id == shared_objects[1].id() })
        );
    }

    // Checks that deferral keys are formed correctly.
    let epoch_store = authority.epoch_store_for_testing();
    let commit_round = epoch_store.get_highest_pending_checkpoint_height() / 2;
    let deferred_txns = epoch_store.get_all_deferred_transactions_for_test();
    assert_eq!(deferred_txns.len(), 1);
    assert_eq!(deferred_txns[0].1.len(), 3);
    let deferral_key = deferred_txns[0].0;
    match deferral_key {
        DeferralKey::ConsensusRound {
            future_round,
            deferred_from_round,
        } => {
            assert_eq!(future_round, commit_round + 1);
            assert_eq!(deferred_from_round, commit_round);
        }
        DeferralKey::Randomness {
            deferred_from_round,
        } => {
            panic!("Expected ConsensusRound, got RandomnessDkg: {deferred_from_round:?}");
        }
    }

    // Create second batch of commits. Here, we create another
    // `non_congested_tx_count` transactions that operate on the cheap object.
    let mut new_transactions: Vec<TestTransaction> = vec![];
    for gas_object in gas_objects_commit_2.iter() {
        let transaction = make_test_transaction_for_flow(
            pcool,
            &sender,
            &sender_key,
            &[],
            &[(shared_objects[1].id(), OBJECT_START_VERSION, true)],
            &gas_object.object_ref(),
            &[&authority],
            12345,
            Some(1000),
            Some(10_000_000),
        )
        .await;
        new_transactions.push(transaction);
    }

    // Sends the second batch of transactions. We should expect that another 2
    // transactions operate on the expensive object, which are deferred from the
    // previous round, should go through, and all the new transactions operate on
    // the cheaper object should go through.
    let scheduled_txns =
        send_test_transactions_no_execution(&authority, &new_transactions, true).await;
    assert_eq!(scheduled_txns.0.len(), 2 + non_congested_tx_count as usize);
    for cert in scheduled_txns.0.iter() {
        let cert = cert.as_tx().unwrap();
        assert!(
            cert.data().transaction().gas_price() >= 2000
                || cert
                    .shared_input_objects()
                    .into_iter()
                    .any(|obj| { obj.object_id == shared_objects[1].id() })
        );
    }

    let deferred_txns = authority
        .epoch_store_for_testing()
        .get_all_deferred_transactions_for_test();
    assert_eq!(deferred_txns.len(), 1);
    assert_eq!(deferred_txns[0].1.len(), 1);
    let deferral_key = deferred_txns[0].0;
    match deferral_key {
        DeferralKey::ConsensusRound {
            future_round,
            deferred_from_round,
        } => {
            assert_eq!(future_round, commit_round + 2);
            assert_eq!(deferred_from_round, commit_round);
        }
        DeferralKey::Randomness {
            deferred_from_round,
        } => {
            panic!("Expected ConsensusRound, got RandomnessDkg: {deferred_from_round:?}");
        }
    }

    // Sends the last batch with no new transaction. The last deferred transactions
    // should go through.
    let scheduled_txns = send_test_transactions_no_execution(&authority, &[], true).await;
    assert_eq!(scheduled_txns.0.len(), 1);
    assert!(
        authority
            .epoch_store_for_testing()
            .get_all_deferred_transactions_for_test()
            .is_empty()
    );
}

#[sim_test]
async fn test_consensus_handler_per_object_congestion_control_using_budget() {
    test_consensus_handler_per_object_congestion_control(
        PerObjectCongestionControlMode::TotalGasBudget,
        false,
    )
    .await;
}

#[sim_test]
async fn test_consensus_handler_per_object_congestion_control_using_budget_pcool_flow() {
    test_consensus_handler_per_object_congestion_control(
        PerObjectCongestionControlMode::TotalGasBudget,
        true,
    )
    .await;
}

#[sim_test]
async fn test_consensus_handler_per_object_congestion_control_using_tx_count() {
    test_consensus_handler_per_object_congestion_control(
        PerObjectCongestionControlMode::TotalTxCount,
        false,
    )
    .await;
}

#[sim_test]
async fn test_consensus_handler_per_object_congestion_control_using_tx_count_pcool_flow() {
    test_consensus_handler_per_object_congestion_control(
        PerObjectCongestionControlMode::TotalTxCount,
        true,
    )
    .await;
}

// Tests congestion control triggered transaction cancellation in consensus
// handler:
//   1. Consensus handler cancels transactions that are deferred for too many rounds.
//   2. Shared locks for cancelled transaction are set correctly.
//   3. Input objects can be read correctly.
//   4. Consensus commit prologue contains cancelled transaction version assignment.
#[sim_test]
async fn test_consensus_handler_congestion_control_transaction_cancellation() {
    consensus_handler_congestion_control_transaction_cancellation(false).await;
}

#[sim_test]
async fn test_consensus_handler_congestion_control_transaction_cancellation_pcool_flow() {
    consensus_handler_congestion_control_transaction_cancellation(true).await;
}

async fn consensus_handler_congestion_control_transaction_cancellation(pcool: bool) {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

    // Test setup. We will create some shared object transactions with one that will
    // be cancelled at round 3.
    let shared_objects = create_shared_objects(2);
    let gas_objects = create_gas_objects(3, sender);
    let gas_objects_cancelled_txn = create_gas_objects(2, sender);
    let owned_objects_cancelled_txn = vec![
        Object::with_id_owner_version_for_testing(
            ObjectId::random(),
            1.into(),
            Owner::Address(sender),
        ),
        Object::with_id_owner_version_for_testing(
            ObjectId::random(),
            2.into(),
            Owner::Address(sender),
        ),
    ];

    // Create the cluster with controlled per object congestion control and
    // cancellation.
    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_enable_pcool_flow_for_testing(pcool);
    if pcool {
        // The owned object is spent in the commit right after the one that
        // cancelled its transaction, so validation must see that commit's
        // results.
        protocol_config.set_pcool_deterministic_validation_horizon_distance_for_testing(1);
    }
    protocol_config.set_per_object_congestion_control_mode_for_testing(
        PerObjectCongestionControlMode::TotalGasBudget,
    );
    protocol_config
        .set_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing(100_000_000);
    protocol_config.set_max_deferral_rounds_for_congestion_control_for_testing(2);
    let authority = TestAuthorityBuilder::new()
        .with_reference_gas_price(1000)
        .with_protocol_config(protocol_config)
        .build()
        .await;
    let mut genesis_objects = gas_objects.clone();
    genesis_objects.extend(gas_objects_cancelled_txn.clone());
    genesis_objects.extend(shared_objects.clone());
    genesis_objects.extend(owned_objects_cancelled_txn.clone());
    authority.insert_genesis_objects(&genesis_objects);

    let mut transactions: Vec<TestTransaction> = vec![];
    let gas_price_of_non_cancelled_txs = 2_000;
    let gas_price_of_cancelled_txs = 1_000;
    let suggested_gas_price = gas_price_of_non_cancelled_txs + 1;

    // Create 3 transactions that operate on shared_objects[0]. These transactions
    // will go through eventually.
    for gas_object in gas_objects.iter() {
        let transaction = make_test_transaction_for_flow(
            pcool,
            &sender,
            &sender_key,
            &[],
            &[(shared_objects[0].id(), OBJECT_START_VERSION, true)],
            &gas_object.object_ref(),
            &[&authority],
            12345,
            Some(gas_price_of_non_cancelled_txs),
            Some(100_000_000),
        )
        .await;
        transactions.push(transaction);
    }

    // Create another transaction that operates on shared_objects[0] and
    // shared_objects[1]. Due to its lower gas price, it'll be deferred for 3
    // rounds and then cancelled. shared_objects[0] will be considered as
    // congested object.
    let cancelled_txn = make_test_transaction_for_flow(
        pcool,
        &sender,
        &sender_key,
        &owned_objects_cancelled_txn,
        &[
            (shared_objects[0].id(), OBJECT_START_VERSION, true),
            (shared_objects[1].id(), OBJECT_START_VERSION, true),
        ],
        &gas_objects_cancelled_txn[0].object_ref(),
        &[&authority],
        12345,
        Some(gas_price_of_cancelled_txs),
        Some(100_000_000),
    )
    .await;
    transactions.push(cancelled_txn.clone());

    // We shuffle the transactions so that transactions in the list do not have any
    // order in terms of gas price.
    transactions.shuffle(&mut rand::rng());

    // Sends all transactions to consensus. Expect first 2 rounds with 1 user
    // transaction per round going through.
    let (scheduled_txns, _) =
        send_test_transactions_no_execution(&authority, &transactions, false).await;
    assert_eq!(scheduled_txns.len(), 2);
    // Note that consensus handler also generates consensus commit prologue
    // transaction, and it must be the first one.
    assert!(matches!(
        scheduled_txns[0]
            .as_tx()
            .unwrap()
            .data()
            .transaction()
            .kind(),
        TransactionKind::ConsensusCommitPrologueV1(..)
    ));
    assert!(
        scheduled_txns[1]
            .as_tx()
            .unwrap()
            .data()
            .transaction()
            .gas_price()
            == gas_price_of_non_cancelled_txs
    );

    let (scheduled_txns, _) = send_test_transactions_no_execution(&authority, &[], false).await;
    assert_eq!(scheduled_txns.len(), 2);
    assert!(matches!(
        scheduled_txns[0]
            .as_tx()
            .unwrap()
            .data()
            .transaction()
            .kind(),
        TransactionKind::ConsensusCommitPrologueV1(..)
    ));
    assert!(
        scheduled_txns[1]
            .as_tx()
            .unwrap()
            .data()
            .transaction()
            .gas_price()
            == gas_price_of_non_cancelled_txs
    );

    // Run consensus round 3. 2 user transactions will come out with 1 transaction
    // being cancelled.
    let (scheduled_txns, assigned_versions) =
        send_test_transactions_no_execution(&authority, &[], false).await;
    assert_eq!(scheduled_txns.len(), 3); // 3 = 2 user transactions + 1 consensus commit prologue transaction.
    assert!(
        authority
            .epoch_store_for_testing()
            .get_all_deferred_transactions_for_test()
            .is_empty()
    );

    // Check cancelled transaction shared object version assignments. Compared as
    // an ordered list: the order is what reaches the consensus commit prologue.
    let assigned_versions = assigned_versions.into_map();
    let cancelled_txn_assigned_versions =
        assigned_versions.get(&cancelled_txn.key()).unwrap().clone();
    assert_eq!(
        vec![
            VersionAssignment::new(
                shared_objects[0].id(),
                Version::new_congested_with_suggested_gas_price(suggested_gas_price).unwrap()
            ),
            VersionAssignment::new(
                shared_objects[1].id(),
                Version::new_congested_with_suggested_gas_price(suggested_gas_price).unwrap()
            )
        ],
        cancelled_txn_assigned_versions
    );

    // Load shared objects.
    let input_loader = TransactionInputLoader::new(authority.get_object_cache_reader().clone());
    let input_objects = input_loader
        .read_objects_for_execution(
            &cancelled_txn.key(),
            &TxLockGuard::guard_for_tests(),
            &cancelled_txn.data().transaction().input_objects().unwrap(),
            &cancelled_txn_assigned_versions,
            authority.epoch_store_for_testing().epoch(),
        )
        .unwrap();

    // The lamport version should be the lamport version of the owned objects.
    assert_eq!(input_objects.lamport_timestamp(&[]), 3);

    // Check SharedInput data.
    let shared_inputs = input_objects.filter_shared_objects();
    assert_eq!(
        shared_inputs,
        vec![
            SharedInput::Cancelled((
                shared_objects[0].id(),
                Version::new_congested_with_suggested_gas_price(suggested_gas_price).unwrap()
            )),
            SharedInput::Cancelled((
                shared_objects[1].id(),
                Version::new_congested_with_suggested_gas_price(suggested_gas_price).unwrap()
            ))
        ]
    );

    // Test get_cancelled_objects.
    let (cancelled_objects, cancellation_reason) = input_objects.get_cancelled_objects().unwrap();
    assert_eq!(
        cancelled_objects,
        CancelledObjects::SharedObjects(vec![shared_objects[0].id(), shared_objects[1].id()])
    );
    assert_eq!(
        cancellation_reason,
        Version::new_congested_with_suggested_gas_price(suggested_gas_price).unwrap()
    );

    // Consensus commit prologue contains cancelled txn shared object version
    // assignment.
    if let TransactionKind::ConsensusCommitPrologueV1(prologue_txn) = scheduled_txns[0]
        .as_tx()
        .unwrap()
        .data()
        .transaction()
        .kind()
    {
        assert!(matches!(
            &prologue_txn.consensus_determined_version_assignments,
            ConsensusDeterminedVersionAssignments::CanceledTransactions{ canceled_transactions }
            if canceled_transactions == &[CanceledTransaction{
                 digest: *cancelled_txn.digest(),
                 version_assignments: vec![
                    VersionAssignment::new(
                        shared_objects[0].id(),
                        Version::new_congested_with_suggested_gas_price(suggested_gas_price)
                        .unwrap(),
                    ),
                    VersionAssignment::new(
                        shared_objects[1].id(),
                        Version::new_congested_with_suggested_gas_price(suggested_gas_price)
                        .unwrap(),
                    )
                ]
            }]
        ));
    } else {
        panic!("First scheduled transaction must be a ConsensusCommitPrologueV1 transaction.");
    }

    // Execute the cancelled transaction: gas is charged, the owned inputs only
    // get a new version, like every mutable input of a failed transaction, and
    // can be spent by a later transaction.
    let cancelled_executable = scheduled_txns
        .iter()
        .filter_map(|schedulable| schedulable.as_tx())
        .find(|tx| tx.digest() == cancelled_txn.digest())
        .expect("the cancelled transaction is scheduled in round 3")
        .clone();
    let (effects, _) = authority
        .try_execute_immediately(
            &cancelled_executable,
            ExecutionEnv::new().with_assigned_versions(cancelled_txn_assigned_versions),
            &authority.epoch_store_for_testing(),
        )
        .unwrap();
    assert_eq!(
        effects.status(),
        &ExecutionStatus::Failure {
            error: ExecutionError::ExecutionCanceledDueToSharedObjectCongestionV2 {
                congested_objects: vec![shared_objects[0].id(), shared_objects[1].id()],
                suggested_gas_price,
            },
            command: None
        }
    );

    let gas_object_id = gas_objects_cancelled_txn[0].id();
    assert!(
        effects
            .mutated()
            .iter()
            .any(|mutated| mutated.reference().object_id == gas_object_id)
    );
    assert!(effects.gas_cost_summary().computation_cost > 0);
    let gas_balance_after = GasCoin::try_from(&authority.get_object(&gas_object_id).unwrap())
        .unwrap()
        .value();
    assert_eq!(
        gas_balance_after,
        GAS_VALUE_FOR_TESTING - effects.gas_cost_summary().net_gas_usage() as u64
    );
    for owned_object in &owned_objects_cancelled_txn {
        let current = authority.get_object(&owned_object.id()).unwrap();
        assert!(
            effects
                .mutated()
                .iter()
                .any(|mutated| *mutated.reference() == current.object_ref())
        );
        assert!(current.version() > owned_object.version());
        assert_eq!(current.owner, owned_object.owner);
        assert_eq!(
            current.data.as_opt_struct().unwrap().contents(),
            owned_object.data.as_opt_struct().unwrap().contents()
        );
    }

    let recipient = dbg_addr(2);
    let spend_owned_object = init_transfer_transaction(
        &authority,
        sender,
        &sender_key,
        recipient,
        authority
            .get_object(&owned_objects_cancelled_txn[0].id())
            .unwrap()
            .object_ref(),
        gas_objects_cancelled_txn[1].object_ref(),
        1000 * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        1000,
    );
    let spend_effects = if pcool {
        send_user_transaction_and_execute(&authority, spend_owned_object.into())
            .await
            .1
    } else {
        send_and_confirm_transaction(&authority, spend_owned_object.into())
            .await
            .unwrap()
            .1
            .into_data()
    };
    assert!(spend_effects.status().is_success());
    assert_eq!(
        authority
            .get_object(&owned_objects_cancelled_txn[0].id())
            .unwrap()
            .owner,
        Owner::Address(recipient)
    );
}

// ============================================================================
// White-flag conflict resolution integration tests
// ============================================================================

/// Helper function to check if an object is locked, checking both quarantine
/// and DB. This mimics the three-tier lookup used in white_flag conflict
/// resolution.
fn get_object_lock(
    epoch_store: &AuthorityPerEpochStore,
    obj_ref: &ObjectReference,
) -> Option<TransactionDigest> {
    // Tier 1: Check quarantine (uncommitted commits)
    if let Some(locked_by) = epoch_store.get_quarantined_owned_object_lock(obj_ref) {
        return Some(locked_by);
    }

    // Tier 2: Check DB (committed data)
    epoch_store
        .tables()
        .ok()
        .and_then(|tables| tables.get_locked_transaction(obj_ref).ok().flatten())
}

#[sim_test]
async fn test_post_consensus_white_flag_simple_conflict() {
    telemetry_subscribers::init_for_testing();

    // Setup: Two transactions competing for the same owned object
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient1 = dbg_addr(2);
    let recipient2 = dbg_addr(3);
    let object_id = ObjectId::random();
    let gas1_id = ObjectId::random();
    let gas2_id = ObjectId::random();

    let (authority, _) = init_state_with_ids_and_object_basics(vec![
        (sender, object_id),
        (sender, gas1_id),
        (sender, gas2_id),
    ])
    .await;

    let epoch_store = authority.epoch_store_for_testing();
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let object = authority.get_object(&object_id).unwrap();
    let gas1 = authority.get_object(&gas1_id).unwrap();
    let gas2 = authority.get_object(&gas2_id).unwrap();

    // Create two conflicting transactions
    let verified_tx1 = init_transfer_transaction(
        &authority,
        sender,
        &sender_key,
        recipient1,
        object.object_ref(),
        gas1.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let verified_tx2 = init_transfer_transaction(
        &authority,
        sender,
        &sender_key,
        recipient2,
        object.object_ref(),
        gas2.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    // Create consensus transactions
    let consensus_tx1 = ConsensusTransaction {
        kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
            verified_tx1.clone().into(),
            None,
        ))),
        tracking_id: Default::default(),
    };
    let consensus_tx2 = ConsensusTransaction {
        kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
            verified_tx2.clone().into(),
            None,
        ))),
        tracking_id: Default::default(),
    };

    let sequenced_txs = vec![
        SequencedConsensusTransaction::new_test(consensus_tx1),
        SequencedConsensusTransaction::new_test(consensus_tx2),
    ];

    // Process through consensus
    let checkpoint_service = Arc::new(CheckpointServiceNoop {});
    let (executable_txs, _) = epoch_store
        .process_consensus_transactions_for_tests(
            sequenced_txs,
            &checkpoint_service,
            authority.get_object_cache_reader().as_ref(),
            &authority.metrics,
            true,
            authority.as_ref(),
        )
        .await
        .unwrap();

    // Verify: Only tx1 should be executable, tx2 should be dropped
    assert_eq!(
        executable_txs.len(),
        1,
        "Only tx1 should be executable, tx2 dropped"
    );
    assert_eq!(
        executable_txs[0]
            .as_tx()
            .unwrap()
            .inner()
            .transaction()
            .digest(),
        *verified_tx1.digest(),
        "The executable transaction should be tx1"
    );

    // Verify: tx1 should have locked the object (check quarantine + DB)
    let lock = get_object_lock(&epoch_store, &object.object_ref());
    assert_eq!(
        lock,
        Some(*verified_tx1.digest()),
        "tx1 should lock the object, tx2 should be dropped"
    );

    // TODO: Verify: tx1 should be finalized
    // assert!(
    //     epoch_store
    // TODO: Verify: tx2 should have a status (dropped)
    // assert!(
    //     epoch_store
}

/// Pins the post-consensus owned-object conflict seam under P-COOL: the
/// conflict winner selected by `validate_and_resolve_conflicts` is enqueued
/// into the execution scheduler and executes, while the dropped loser never
/// executes.
///
/// Execution is observed black-box (`is_tx_already_executed`), so the
/// assertions do not depend on the scheduler implementation.
async fn survivor_executes(use_execution_scheduler: bool) {
    telemetry_subscribers::init_for_testing();

    // Select the scheduler before the authority is built (read by
    // ExecutionSchedulerWrapper::new); the uses_execution_scheduler() assertion
    // below double-checks the choice took effect.
    set_scheduler_env(use_execution_scheduler);

    // Setup: two transactions competing for the same owned object.
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient1 = dbg_addr(2);
    let recipient2 = dbg_addr(3);
    let object_id = ObjectId::random();
    let gas1_id = ObjectId::random();
    let gas2_id = ObjectId::random();

    let (authority, _) = init_state_with_ids_and_object_basics(vec![
        (sender, object_id),
        (sender, gas1_id),
        (sender, gas2_id),
    ])
    .await;

    let epoch_store = authority.epoch_store_for_testing();
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let object = authority.get_object(&object_id).unwrap();
    let gas1 = authority.get_object(&gas1_id).unwrap();
    let gas2 = authority.get_object(&gas2_id).unwrap();

    let verified_tx1 = init_transfer_transaction(
        &authority,
        sender,
        &sender_key,
        recipient1,
        object.object_ref(),
        gas1.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let verified_tx2 = init_transfer_transaction(
        &authority,
        sender,
        &sender_key,
        recipient2,
        object.object_ref(),
        gas2.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let consensus_tx1 = ConsensusTransaction {
        kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
            verified_tx1.clone().into(),
            None,
        ))),
        tracking_id: Default::default(),
    };
    let consensus_tx2 = ConsensusTransaction {
        kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
            verified_tx2.clone().into(),
            None,
        ))),
        tracking_id: Default::default(),
    };

    let sequenced_txs = vec![
        SequencedConsensusTransaction::new_test(consensus_tx1),
        SequencedConsensusTransaction::new_test(consensus_tx2),
    ];

    // Run the full post-consensus pipeline (validation + owned-object conflict
    // resolution). Only the winner (tx1) survives.
    let checkpoint_service = Arc::new(CheckpointServiceNoop {});
    let (executable_txs, assigned_versions) = epoch_store
        .process_consensus_transactions_for_tests(
            sequenced_txs,
            &checkpoint_service,
            authority.get_object_cache_reader().as_ref(),
            &authority.metrics,
            true,
            authority.as_ref(),
        )
        .await
        .unwrap();

    assert_eq!(
        executable_txs.len(),
        1,
        "only the conflict winner should survive post-consensus validation"
    );
    assert_eq!(
        executable_txs[0].as_tx().unwrap().digest(),
        verified_tx1.digest(),
        "the survivor should be tx1 (first in consensus order)"
    );

    // Confirm the wrapper selected the scheduler this run is meant to exercise.
    assert_eq!(
        authority.uses_execution_scheduler(),
        use_execution_scheduler
    );

    // Hand the survivor to the execution scheduler via the `enqueue` seam. In
    // production the consensus handler submits through AsyncTransactionScheduler;
    // here we enqueue directly to keep the test focused on the seam.
    let assigned_versions = assigned_versions.into_map();
    let executable_txs: Vec<_> = drop_attestations(executable_txs)
        .into_iter()
        .map(|txn| {
            let key = txn.key();
            (
                txn,
                ExecutionEnv::new().with_assigned_versions(
                    assigned_versions.get(&key).cloned().unwrap_or_default(),
                ),
            )
        })
        .collect();
    authority
        .execution_scheduler()
        .enqueue(executable_txs, &epoch_store);

    // The winner's owned input is available, so it must become ready and execute.
    // Observe execution black-box, with no dependency on the scheduler internals:
    // the signal comes from the shared write path (`write_transaction_outputs` ->
    // `executed_effects_digests_notify_read`), not a TransactionManager-specific
    // hook, so this survives the ExecutionScheduler swap. Bound the wait so a
    // regression where the scheduler never makes the winner ready fails clearly
    // instead of hanging until the harness slow-timeout.
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        authority
            .get_transaction_cache_reader()
            .try_notify_read_executed_effects("", &[*verified_tx1.digest()]),
    )
    .await
    .expect("conflict winner did not execute within 20s after being enqueued")
    .unwrap();
    // Cross-check through an independent read path (not the notify_read that
    // just resolved).
    assert!(
        authority.is_tx_already_executed(verified_tx1.digest()),
        "the conflict winner must execute after being enqueued"
    );

    // The dropped loser was never enqueued, so it must never execute.
    assert!(
        !authority.is_tx_already_executed(verified_tx2.digest()),
        "the dropped conflict loser must not execute"
    );
}

#[sim_test]
async fn test_post_consensus_white_flag_survivor_executes_transaction_manager() {
    survivor_executes(false).await;
}

#[sim_test]
async fn test_post_consensus_white_flag_survivor_executes_execution_scheduler() {
    survivor_executes(true).await;
}

/// Under `ExecutionScheduler`, a transaction that has been dispatched to the
/// execution driver but is still executing must be counted by
/// `num_pending_transactions()` — the value that feeds overload admission —
/// exactly as the legacy `TransactionManager` counts it.
///
/// This holds only if the scheduler's `ExecutingGuard` is kept alive for the
/// whole execution; dropping it at dispatch reports 0 here, silently
/// under-counting in-flight work for overload control.
///
/// Simulator-only: it relies on the `transaction_execution_delay` fail point
/// (a no-op outside `msim`) to freeze execution at a deterministic point, so
/// the count can be observed mid-execution. Under the simulator the scheduling
/// is deterministic, so the observation is race-free.
// The fail point only fires under the simulator; outside it, execution would not
// pause and this test could not observe the mid-execution window.
#[cfg(msim)]
#[sim_test]
async fn execution_scheduler_counts_executing_transaction() {
    use iota_macros::{clear_fail_point, register_fail_point_async};

    // Select the ExecutionScheduler; this invariant is about its accounting.
    set_scheduler_env(true);

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    // Build the authority first, so the object-basics package publish executes
    // before the fail point is registered — only our transfer should be frozen.
    let (authority, _) =
        init_state_with_ids_and_object_basics(vec![(sender, object_id), (sender, gas_id)]).await;
    assert!(authority.uses_execution_scheduler());

    let epoch_store = authority.epoch_store_for_testing();
    let object = authority.get_object(&object_id).unwrap();
    let gas = authority.get_object(&gas_id).unwrap();

    // Freeze execution just before the transaction runs: signal when it has
    // reached that point, then block until the test releases it.
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    {
        let entered = entered.clone();
        let release = release.clone();
        register_fail_point_async("transaction_execution_delay", move || {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                entered.notify_one();
                release.notified().await;
            }
        });
    }

    let cert = init_certified_transfer_transaction(
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas.object_ref(),
        &authority,
    );
    let digest = *cert.digest();

    // The input is available, so the scheduler dispatches immediately and the
    // transaction blocks at the fail point mid-execution.
    authority.execution_scheduler().enqueue(
        vec![(
            Schedulable::Transaction(VerifiedExecutableTransaction::new_from_certificate(cert)),
            ExecutionEnv::new(),
        )],
        &epoch_store,
    );

    // Wait until the transaction is executing (blocked at the fail point).
    tokio::time::timeout(std::time::Duration::from_secs(20), entered.notified())
        .await
        .expect("transaction did not reach execution within 20s");

    // Dispatched but not finished, so it must still be counted.
    let count = authority.execution_scheduler().num_pending_transactions();

    // Release execution and let it finish before asserting, so the fail point is
    // always cleared even if the assertion below fails.
    release.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        authority
            .get_transaction_cache_reader()
            .try_notify_read_executed_effects("", &[digest]),
    )
    .await
    .expect("transaction did not finish executing within 20s")
    .unwrap();
    clear_fail_point("transaction_execution_delay");

    assert!(
        count >= 1,
        "an executing (dispatched, not-yet-finished) transaction must be counted by \
         num_pending_transactions(); got {count}. If 0, the scheduler dropped its \
         ExecutingGuard at dispatch instead of holding it through execution."
    );
}

/// The `ExecutingGuard` of a transaction that is dispatched and still executing
/// must be dropped when the epoch is terminated — the execution runs inside
/// `within_alive_epoch`, so cancelling it releases the guard even though the
/// transaction never finishes. Otherwise the executing gauge (the second half
/// of `num_pending_transactions()`) would leak into the next epoch and
/// permanently inflate overload admission. This is an
/// ExecutionScheduler-specific failure mode: the TransactionManager reads live
/// `Inner` state and cannot leak a guard.
///
/// Simulator-only: relies on the `transaction_execution_delay` fail point to
/// freeze execution at a deterministic point.
#[cfg(msim)]
#[sim_test]
async fn execution_scheduler_drops_executing_guard_on_epoch_termination() {
    use iota_macros::{clear_fail_point, register_fail_point_async};

    set_scheduler_env(true);

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    // Build the authority first, so the object-basics package publish executes
    // before the fail point is registered — only our transfer should be frozen.
    let (authority, _) =
        init_state_with_ids_and_object_basics(vec![(sender, object_id), (sender, gas_id)]).await;
    assert!(authority.uses_execution_scheduler());

    let epoch_store = authority.epoch_store_for_testing();
    let object = authority.get_object(&object_id).unwrap();
    let gas = authority.get_object(&gas_id).unwrap();

    // Freeze execution mid-flight: signal when reached, block until released.
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    {
        let entered = entered.clone();
        let release = release.clone();
        register_fail_point_async("transaction_execution_delay", move || {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                entered.notify_one();
                release.notified().await;
            }
        });
    }

    let cert = init_certified_transfer_transaction(
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas.object_ref(),
        &authority,
    );
    authority.execution_scheduler().enqueue(
        vec![(
            Schedulable::Transaction(VerifiedExecutableTransaction::new_from_certificate(cert)),
            ExecutionEnv::new(),
        )],
        &epoch_store,
    );

    // Wait until the transaction is executing (blocked at the fail point).
    tokio::time::timeout(std::time::Duration::from_secs(20), entered.notified())
        .await
        .expect("transaction did not reach execution within 20s");
    assert!(
        authority.execution_scheduler().num_pending_transactions() >= 1,
        "the in-flight transaction must be counted before epoch termination"
    );

    // Terminate the epoch: cancelling the driver task's within_alive_epoch future
    // drops the ExecutingGuard. epoch_terminated() only returns once all such
    // futures have been cancelled, so the count is 0 synchronously afterward.
    epoch_store.epoch_terminated().await;
    assert_eq!(
        authority.execution_scheduler().num_pending_transactions(),
        0,
        "epoch termination must drop the ExecutingGuard of an in-flight transaction; a leaked \
         gauge would carry false in-flight work into the next epoch"
    );

    // Release the now-cancelled fail point and clear it for hygiene.
    release.notify_one();
    clear_fail_point("transaction_execution_delay");
}

/// Enqueuing the SAME not-yet-executed certificate twice must still execute it
/// exactly once. The ExecutionScheduler spawns one task per enqueue (unlike the
/// TransactionManager, which dedups at enqueue), so under it two dispatch
/// attempts race and idempotency is enforced downstream by the execution
/// driver's transaction lock and already-executed check. A regression would
/// either double-execute or leave the executing gauge stuck above 0. The
/// outcome must be identical under both schedulers.
///
/// Simulator-only: `#[sim_test]` gives deterministic scheduling of the two
/// racing tasks.
#[cfg(msim)]
#[sim_test]
async fn duplicate_enqueue_executes_once_transaction_manager() {
    duplicate_enqueue_executes_once(false).await;
}

#[cfg(msim)]
#[sim_test]
async fn duplicate_enqueue_executes_once_execution_scheduler() {
    duplicate_enqueue_executes_once(true).await;
}

#[cfg(msim)]
async fn duplicate_enqueue_executes_once(use_execution_scheduler: bool) {
    set_scheduler_env(use_execution_scheduler);

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let (authority, _) =
        init_state_with_ids_and_object_basics(vec![(sender, object_id), (sender, gas_id)]).await;
    assert_eq!(
        authority.uses_execution_scheduler(),
        use_execution_scheduler
    );

    let epoch_store = authority.epoch_store_for_testing();
    let object = authority.get_object(&object_id).unwrap();
    let gas = authority.get_object(&gas_id).unwrap();

    let cert = init_certified_transfer_transaction(
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas.object_ref(),
        &authority,
    );
    let digest = *cert.digest();

    // Enqueue the same certificate twice in one batch.
    authority.execution_scheduler().enqueue(
        vec![
            (
                Schedulable::Transaction(VerifiedExecutableTransaction::new_from_certificate(
                    cert.clone(),
                )),
                ExecutionEnv::new(),
            ),
            (
                Schedulable::Transaction(VerifiedExecutableTransaction::new_from_certificate(cert)),
                ExecutionEnv::new(),
            ),
        ],
        &epoch_store,
    );

    // It executes, and successfully: a failed status here would mean the
    // duplicate dispatch corrupted execution rather than being absorbed.
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        authority
            .get_transaction_cache_reader()
            .try_notify_read_executed_effects("", &[digest]),
    )
    .await
    .expect("transaction did not finish executing within 20s")
    .unwrap();
    // Cross-check through an independent read path, and require a SUCCESSFUL
    // status: a failure here would mean the duplicate dispatch corrupted
    // execution rather than being absorbed.
    assert!(authority.is_tx_already_executed(&digest));
    let effects = authority
        .get_transaction_cache_reader()
        .get_executed_effects(&digest)
        .unwrap();
    effects.status().unwrap();

    // The duplicate leaves no leaked in-flight work: both the pending and the
    // executing gauge return to 0 once the second attempt observes the first's
    // effects and drops its guard. Poll to let that settle (assert on the gauge,
    // not the executed-transactions counter, which can momentarily race to 2).
    let mut count = authority.execution_scheduler().num_pending_transactions();
    for _ in 0..200 {
        if count == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        count = authority.execution_scheduler().num_pending_transactions();
    }
    assert_eq!(
        count, 0,
        "a duplicate enqueue must not leave in-flight work behind; num_pending_transactions()={count}"
    );
}

#[sim_test]
async fn test_post_consensus_white_flag_no_conflict() {
    telemetry_subscribers::init_for_testing();

    // Setup: Two transactions using different objects
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object1_id = ObjectId::random();
    let object2_id = ObjectId::random();
    let gas1_id = ObjectId::random();
    let gas2_id = ObjectId::random();

    let (authority, _) = init_state_with_ids_and_object_basics(vec![
        (sender, object1_id),
        (sender, object2_id),
        (sender, gas1_id),
        (sender, gas2_id),
    ])
    .await;

    let epoch_store = authority.epoch_store_for_testing();
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let object1 = authority.get_object(&object1_id).unwrap();
    let object2 = authority.get_object(&object2_id).unwrap();
    let gas1 = authority.get_object(&gas1_id).unwrap();
    let gas2 = authority.get_object(&gas2_id).unwrap();

    // Create two non-conflicting transactions
    let verified_tx1 = init_transfer_transaction(
        &authority,
        sender,
        &sender_key,
        recipient,
        object1.object_ref(),
        gas1.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let verified_tx2 = init_transfer_transaction(
        &authority,
        sender,
        &sender_key,
        recipient,
        object2.object_ref(),
        gas2.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    // Create consensus transactions
    let consensus_tx1 = ConsensusTransaction {
        kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
            verified_tx1.clone().into(),
            None,
        ))),
        tracking_id: Default::default(),
    };
    let consensus_tx2 = ConsensusTransaction {
        kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
            verified_tx2.clone().into(),
            None,
        ))),
        tracking_id: Default::default(),
    };

    let sequenced_txs = vec![
        SequencedConsensusTransaction::new_test(consensus_tx1),
        SequencedConsensusTransaction::new_test(consensus_tx2),
    ];

    // Process through consensus
    let checkpoint_service = Arc::new(CheckpointServiceNoop {});
    let (executable_txs, _) = epoch_store
        .process_consensus_transactions_for_tests(
            sequenced_txs,
            &checkpoint_service,
            authority.get_object_cache_reader().as_ref(),
            &authority.metrics,
            true,
            authority.as_ref(),
        )
        .await
        .unwrap();

    // Verify: Both transactions should be executable
    assert_eq!(
        executable_txs.len(),
        2,
        "Both transactions should be executable"
    );
    let executable_digests: std::collections::HashSet<_> = executable_txs
        .iter()
        .map(|tx| tx.as_tx().unwrap().inner().transaction().digest())
        .collect();
    assert!(executable_digests.contains(verified_tx1.digest()));
    assert!(executable_digests.contains(verified_tx2.digest()));

    // Verify: Both transactions should have locked their respective objects
    let lock1 = get_object_lock(&epoch_store, &object1.object_ref());
    assert_eq!(
        lock1,
        Some(*verified_tx1.digest()),
        "tx1 should lock object1"
    );

    let lock2 = get_object_lock(&epoch_store, &object2.object_ref());
    assert_eq!(
        lock2,
        Some(*verified_tx2.digest()),
        "tx2 should lock object2"
    );
}

#[sim_test]
async fn test_post_consensus_white_flag_conflict_different_commits() {
    telemetry_subscribers::init_for_testing();

    // Test that a transaction in a second commit is dropped if it conflicts
    // with a lock from a first commit that was persisted to DB
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas1_id = ObjectId::random();
    let gas2_id = ObjectId::random();

    let (authority, _) = init_state_with_ids_and_object_basics(vec![
        (sender, object_id),
        (sender, gas1_id),
        (sender, gas2_id),
    ])
    .await;

    let epoch_store = authority.epoch_store_for_testing();
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let object = authority.get_object(&object_id).unwrap();
    let gas1 = authority.get_object(&gas1_id).unwrap();
    let gas2 = authority.get_object(&gas2_id).unwrap();

    // First commit: tx1 locks the object
    let verified_tx1 = init_transfer_transaction(
        &authority,
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas1.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let consensus_tx1 = ConsensusTransaction {
        kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
            verified_tx1.clone().into(),
            None,
        ))),
        tracking_id: Default::default(),
    };

    let checkpoint_service = Arc::new(CheckpointServiceNoop {});
    let (executable_txs, _) = epoch_store
        .process_consensus_transactions_for_tests(
            vec![SequencedConsensusTransaction::new_test(consensus_tx1)],
            &checkpoint_service,
            authority.get_object_cache_reader().as_ref(),
            &authority.metrics,
            true,
            authority.as_ref(),
        )
        .await
        .unwrap();

    // Verify tx1 was executable
    assert_eq!(executable_txs.len(), 1);
    assert_eq!(
        executable_txs[0]
            .as_tx()
            .unwrap()
            .inner()
            .transaction()
            .digest(),
        *verified_tx1.digest()
    );

    // Verify tx1 locked the object
    let lock = get_object_lock(&epoch_store, &object.object_ref());
    assert_eq!(lock, Some(*verified_tx1.digest()));

    // Second commit: tx2 tries to use the same object (should be dropped)
    let tx2 = init_transfer_transaction(
        &authority,
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas2.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let verified_tx2 = epoch_store.verify_transaction(tx2.into()).unwrap();
    let consensus_tx2 = ConsensusTransaction {
        kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
            verified_tx2.clone().into(),
            None,
        ))),
        tracking_id: Default::default(),
    };

    let (executable_txs2, _) = epoch_store
        .process_consensus_transactions_for_tests(
            vec![SequencedConsensusTransaction::new_test(consensus_tx2)],
            &checkpoint_service,
            authority.get_object_cache_reader().as_ref(),
            &authority.metrics,
            true,
            authority.as_ref(),
        )
        .await
        .unwrap();

    // Verify tx2 was dropped (not executable)
    assert_eq!(executable_txs2.len(), 0);

    // Verify: object is still locked by tx1 (tx2 was dropped)
    let lock = get_object_lock(&epoch_store, &object.object_ref());
    assert_eq!(
        lock,
        Some(*verified_tx1.digest()),
        "Lock should still be held by tx1"
    );

    // TODO: tx2 should have a status (dropped)
    // assert!(
    //     epoch_store
}

#[tokio::test]
async fn test_single_authority_reconfigure() {
    let state = TestAuthorityBuilder::new().build().await;
    assert_eq!(state.epoch_store_for_testing().epoch(), 0);
    state.reconfigure_for_testing().await;
    assert_eq!(state.epoch_store_for_testing().epoch(), 1);
}

/// Regression test: a deferred transaction must be executed in a later round,
/// not dropped.
///
/// A transaction acquires its owned-object locks when
/// `validate_and_resolve_conflicts` first processes it in some round; if the
/// transaction is deferred in that round, it is then reloaded and re-validated
/// by the same function in a next round. The lock-conflict check used to treat
/// the transaction's *own* prior-round lock as a conflict and drop it
/// immediately in the next round, effectively breaking the core logic of the
/// deferral machinery: a deferred transaction should eventually be executed or
/// cancelled.
///
/// Deferral has more than one trigger (shared-object congestion, randomness not
/// yet available); this test uses congestion as the lever because it is the
/// simplest to force deterministically. Two transactions touch the same shared
/// object in one commit; with a per-commit limit of one transaction per shared
/// object and zero overshoot, the first executes and the second is deferred,
/// then must execute in the next round instead of being dropped.
///
/// Driving the consensus handler commit-by-commit places both transactions in
/// the same commit deterministically, independent of the simulator seed.
#[sim_test]
async fn test_pcool_deferred_tx_not_dropped_next_round_but_executed() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

    // One shared object both transactions contend on, plus a distinct gas coin
    // each so the only contention is the shared object (congestion), not the gas.
    let shared_objects = create_shared_objects(1);
    let gas_objects = create_gas_objects(2, sender);

    // Under the P-COOL flow (where the bug lived), force congestion-driven
    // deferral: count each transaction as one unit of cost, allow only one unit
    // per shared object per commit, and forbid any overshoot, so the second
    // transaction touching the shared object in the same commit is deferred.
    // Allow one deferral round so the deferred transaction has a next round to
    // execute in, rather than being cancelled.
    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_per_object_congestion_control_mode_for_testing(
        PerObjectCongestionControlMode::TotalTxCount,
    );
    protocol_config.set_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing(1);
    protocol_config.set_max_congestion_limit_overshoot_per_commit_for_testing(0);
    protocol_config.set_max_deferral_rounds_for_congestion_control_for_testing(1);

    let authority = TestAuthorityBuilder::new()
        .with_reference_gas_price(1000)
        .with_protocol_config(protocol_config)
        .build()
        .await;
    let mut genesis_objects = gas_objects.clone();
    genesis_objects.extend(shared_objects.clone());
    authority.insert_genesis_objects(&genesis_objects);

    // Build two `UserTransactionV1` transactions touching the same shared object,
    // each paid by a distinct gas coin. The move call is never executed (the
    // consensus handler only schedules here), so a placeholder `set_value` call
    // is enough to declare the shared-object input for congestion accounting.
    let epoch_store = authority.epoch_store_for_testing();
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let make_user_tx = |gas_object: &Object| {
        let tx = Transaction::new_move_call(
            sender,
            ObjectId::FRAMEWORK,
            Identifier::from_static("object_basics"),
            Identifier::from_static("set_value"),
            vec![],
            gas_object.object_ref(),
            vec![
                CallArg::Shared(SharedObjectReference::new(
                    shared_objects[0].id(),
                    OBJECT_START_VERSION,
                    true,
                )),
                CallArg::Pure(16u64.to_le_bytes().to_vec()),
            ],
            rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
            rgp,
        )
        .unwrap();
        let tx = to_sender_signed_transaction(tx, &sender_key);
        epoch_store.verify_transaction(tx).unwrap()
    };
    let tx1 = make_user_tx(&gas_objects[0]);
    let tx2 = make_user_tx(&gas_objects[1]);
    let tx1_digest = *tx1.digest();
    let tx2_digest = *tx2.digest();

    let seq = |tx: VerifiedTransaction| {
        SequencedConsensusTransaction::new_test(ConsensusTransaction {
            kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
                tx.into(),
                None,
            ))),
            tracking_id: Default::default(),
        })
    };
    let process = |txns: Vec<SequencedConsensusTransaction>| {
        let authority = &authority;
        async move {
            authority
                .epoch_store_for_testing()
                .process_consensus_transactions_for_tests(
                    txns,
                    &Arc::new(CheckpointServiceNoop {}),
                    authority.get_object_cache_reader().as_ref(),
                    &authority.metrics,
                    true,
                    authority,
                )
                .await
                .unwrap()
                .0
                .iter()
                .map(|tx| *tx.as_tx().unwrap().digest())
                .collect::<Vec<_>>()
        }
    };

    // Round r: both transactions are sequenced in one commit.
    // `validate_and_resolve_conflicts` sets owned-object (gas) locks for BOTH
    // before congestion scheduling defers the second one.
    let scheduled_r = process(vec![seq(tx1), seq(tx2)]).await;
    assert_eq!(
        scheduled_r,
        vec![tx1_digest],
        "only the first transaction executes in round r; the second is deferred"
    );
    assert_eq!(
        authority
            .epoch_store_for_testing()
            .get_all_deferred_transactions_for_test()
            .len(),
        1,
        "the second transaction must be deferred, not dropped"
    );

    // Round r+1: no new transactions. The deferred transaction is reloaded and
    // re-validated, where it finds its OWN gas-coin lock from round r. With the
    // self-exemption it survives and executes; without it, it is dropped as
    // `ObjectLockConflict` and never executes.
    let scheduled_r1 = process(vec![]).await;
    assert_eq!(
        scheduled_r1,
        vec![tx2_digest],
        "the deferred transaction must be executed in the next round, not dropped"
    );
    assert!(
        authority
            .epoch_store_for_testing()
            .get_all_deferred_transactions_for_test()
            .is_empty(),
        "no transaction should remain deferred"
    );
    assert_eq!(
        authority
            .metrics
            .consensus_handler_validation_dropped_transactions
            .get(),
        0,
        "no transaction should be dropped during post-consensus validation"
    );
}

/// Tests graduated load shedding based on the consensus queue length
/// in the P-COOL flow, through
/// [`AuthorityState::reserve_consensus_queue_slot()`]. Verifies that:
/// - below soft limit: all transactions are accepted
/// - between soft and hard limit: some transactions are rejected
/// - at/above hard limit: all transactions are rejected
/// In the certificate flow, graduated load shedding should not run.
#[tokio::test]
async fn test_consensus_queue_graduated_load_shedding() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object1 = Object::with_owner_for_testing(sender);
    let gas_object2 = Object::with_owner_for_testing(sender);

    let hard_limit = 20_000;
    let soft_limit_pct: u32 = 50;
    let soft_limit = hard_limit * soft_limit_pct as usize / 100;

    let authority_state = TestAuthorityBuilder::new().build().await;
    authority_state.insert_genesis_objects(&[gas_object1.clone(), gas_object2.clone()]);

    let consensus_adapter = Arc::new(ConsensusAdapter::new(
        Arc::new(MockConsensusClient::new()),
        CheckpointStore::new_for_tests(),
        authority_state.name,
        Arc::new(ConnectionMonitorStatusForTests {}),
        hard_limit,
        hard_limit / 2,
        None,
        None,
        ConsensusAdapterMetrics::new_test(),
        soft_limit_pct,
    ));

    let recipient = Address::random();
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let tx = make_transfer_object_transaction(
        gas_object1.object_ref(),
        gas_object2.object_ref(),
        sender,
        &sender_key,
        recipient,
        rgp,
    );

    // Below and at soft limit, all transactions should be accepted.
    for num_inflight_txs in [0, soft_limit - 1, soft_limit] {
        consensus_adapter.set_num_inflight_transactions_for_testing(num_inflight_txs as u64);
        let result = authority_state.reserve_consensus_queue_slot(&consensus_adapter, tx.data());

        assert!(
            result.is_ok(),
            "no shedding expected below/at soft limit ({num_inflight_txs} <= {soft_limit})",
        );
    }

    // Below, at, and above hard limit: metric should report the graduated
    // percentage (capped at 100% at/above hard limit).
    // At 15_000: 100 * 5_000 / 10_000 = 50%. At/above 20_000: capped at 100%.
    // At 15_000, whether a specific tx is rejected depends on its digest, so
    // we check the metric instead. At/above the hard limit, rejection is
    // deterministic (100% graduated shedding).
    for (num_inflight_txs, expected_pct, expect_err) in [
        (15_000, 50, false),         // graduated, non-deterministic
        (hard_limit, 100, true),     // at hard limit: 100% shedding
        (hard_limit + 1, 100, true), // above hard limit: 100% shedding
    ] {
        consensus_adapter.set_num_inflight_transactions_for_testing(num_inflight_txs as u64);
        let result = authority_state.reserve_consensus_queue_slot(&consensus_adapter, tx.data());

        assert_eq!(
            authority_state
                .metrics
                .consensus_queue_load_shedding_percentage
                .get(),
            expected_pct as i64,
            "with num_inflight_txs = {num_inflight_txs} and hard_limit = {hard_limit}, expected \
                consensus queue load shedding percentage metric should be {expected_pct}%",
        );

        if expect_err {
            assert!(
                result.is_err(),
                "at/above hard limit ({num_inflight_txs} >= {hard_limit}), transaction should \
                    always be rejected (100% graduated shedding)",
            );
        }
    }

    // In the certificate flow, `check_system_overload()` applies no graduated
    // shedding, only the binary hard cutoff.
    consensus_adapter.set_num_inflight_transactions_for_testing(hard_limit as u64);
    let do_authority_overload_check = false;
    let result = authority_state.check_system_overload(
        &consensus_adapter,
        tx.data(),
        do_authority_overload_check,
    );
    assert!(
        result.is_ok(),
        "in certificate mode, no graduated shedding expected below/at hard limit",
    );
}

/// [`AuthorityState::reserve_consensus_queue_slot()`] counts the transaction
/// before judging it, keeps the slot counted until it is dropped, and
/// releases it when it rejects.
#[tokio::test]
async fn consensus_queue_slot_is_counted_before_the_check_and_released_on_rejection() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object1 = Object::with_owner_for_testing(sender);
    let gas_object2 = Object::with_owner_for_testing(sender);

    let hard_limit: usize = 20_000;
    // With the soft limit at the hard limit, graduated shedding accepts every
    // transaction below the hard limit and rejects every one at it, so the
    // outcome does not depend on the transaction digest.
    let soft_limit_pct: u32 = 100;

    let authority_state = TestAuthorityBuilder::new().build().await;
    let consensus_adapter = Arc::new(ConsensusAdapter::new(
        Arc::new(MockConsensusClient::new()),
        CheckpointStore::new_for_tests(),
        authority_state.name,
        Arc::new(ConnectionMonitorStatusForTests {}),
        hard_limit,
        hard_limit,
        None,
        None,
        ConsensusAdapterMetrics::new_test(),
        soft_limit_pct,
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let tx = make_transfer_object_transaction(
        gas_object1.object_ref(),
        gas_object2.object_ref(),
        sender,
        &sender_key,
        Address::random(),
        rgp,
    );

    // One place is left: the first admission takes it, and its slot counts
    // until it is dropped.
    consensus_adapter.set_num_inflight_transactions_for_testing(hard_limit as u64 - 1);
    let first = authority_state
        .reserve_consensus_queue_slot(&consensus_adapter, tx.data())
        .unwrap();
    assert_eq!(first.queue_length_before(), hard_limit as u64 - 1);
    assert_eq!(
        consensus_adapter.num_inflight_transactions(),
        hard_limit as u64
    );

    // A second admission while the first still holds its slot counts the
    // first, so it is rejected, and its own slot is released.
    let second = authority_state.reserve_consensus_queue_slot(&consensus_adapter, tx.data());
    assert!(
        matches!(second, Err(IotaError::TooManyTransactionsPendingConsensus)),
        "the second admission should count the first and be rejected",
    );
    assert_eq!(
        consensus_adapter.num_inflight_transactions(),
        hard_limit as u64
    );

    drop(first);
    assert_eq!(
        consensus_adapter.num_inflight_transactions(),
        hard_limit as u64 - 1
    );
}

/// A slot passed to [`ConsensusAdapter::submit_with_slot()`] is released when
/// the epoch has ended before the submission task starts.
#[tokio::test]
async fn consensus_queue_slot_is_released_when_the_epoch_has_ended() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object1 = Object::with_owner_for_testing(sender);
    let gas_object2 = Object::with_owner_for_testing(sender);

    let authority_state = TestAuthorityBuilder::new().build().await;
    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));
    let tx = make_transfer_object_transaction(
        gas_object1.object_ref(),
        gas_object2.object_ref(),
        sender,
        &sender_key,
        Address::random(),
        authority_state.reference_gas_price_for_testing().unwrap(),
    );

    let epoch_store = authority_state.epoch_store_for_testing();
    epoch_store.epoch_terminated().await;

    let slot = consensus_adapter.reserve_inflight_slot();
    assert_eq!(consensus_adapter.num_inflight_transactions(), 1);
    consensus_adapter
        .submit_with_slot(
            ConsensusTransaction::new_user_transaction(tx),
            None,
            &epoch_store,
            slot,
        )
        .unwrap()
        .await
        .unwrap();
    assert_eq!(consensus_adapter.num_inflight_transactions(), 0);
}

/// [`AuthorityState::reserve_consensus_queue_slot()`] rejects a transaction
/// when no submit permit is free, however short the consensus queue, and
/// releases its slot.
#[tokio::test]
async fn consensus_queue_slot_needs_a_free_submit_permit() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object1 = Object::with_owner_for_testing(sender);
    let gas_object2 = Object::with_owner_for_testing(sender);

    let authority_state = TestAuthorityBuilder::new().build().await;
    // An empty queue far below its limit, and no submit permits at all.
    let no_permits = 0;
    let consensus_adapter = Arc::new(ConsensusAdapter::new(
        Arc::new(MockConsensusClient::new()),
        CheckpointStore::new_for_tests(),
        authority_state.name,
        Arc::new(ConnectionMonitorStatusForTests {}),
        20_000,
        no_permits,
        None,
        None,
        ConsensusAdapterMetrics::new_test(),
        50,
    ));
    let tx = make_transfer_object_transaction(
        gas_object1.object_ref(),
        gas_object2.object_ref(),
        sender,
        &sender_key,
        Address::random(),
        authority_state.reference_gas_price_for_testing().unwrap(),
    );

    let result = authority_state.reserve_consensus_queue_slot(&consensus_adapter, tx.data());
    assert!(
        matches!(result, Err(IotaError::TooManyTransactionsPendingConsensus)),
        "an admission without a free submit permit should be rejected",
    );
    assert_eq!(consensus_adapter.num_inflight_transactions(), 0);
}

/// Admissions that arrive together near the limit fill exactly the places left
/// in the consensus queue. Each is judged by the queue before its own slot, so
/// slots taken after it, including those of admissions about to be rejected,
/// do not get it rejected.
#[tokio::test]
async fn concurrent_admissions_fill_exactly_the_places_left_in_the_consensus_queue() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object1 = Object::with_owner_for_testing(sender);
    let gas_object2 = Object::with_owner_for_testing(sender);

    let hard_limit: usize = 1_000;
    let places_left: usize = 20;
    // With the soft limit at the hard limit, graduated shedding accepts every
    // transaction below the hard limit and rejects every one at it, so the
    // outcome does not depend on the transaction digest.
    let soft_limit_pct: u32 = 100;

    let authority_state = TestAuthorityBuilder::new().build().await;
    let consensus_adapter = Arc::new(ConsensusAdapter::new(
        Arc::new(MockConsensusClient::new()),
        CheckpointStore::new_for_tests(),
        authority_state.name,
        Arc::new(ConnectionMonitorStatusForTests {}),
        hard_limit,
        hard_limit,
        None,
        None,
        ConsensusAdapterMetrics::new_test(),
        soft_limit_pct,
    ));
    let tx = make_transfer_object_transaction(
        gas_object1.object_ref(),
        gas_object2.object_ref(),
        sender,
        &sender_key,
        Address::random(),
        authority_state.reference_gas_price_for_testing().unwrap(),
    );

    consensus_adapter.set_num_inflight_transactions_for_testing((hard_limit - places_left) as u64);
    // Many threads admit at once, each keeping the slots it was given.
    let accepted: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..16)
            .map(|_| {
                scope.spawn(|| {
                    (0..10)
                        .filter_map(|_| {
                            authority_state
                                .reserve_consensus_queue_slot(&consensus_adapter, tx.data())
                                .ok()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| thread.join().expect("an admission thread panicked"))
            .collect()
    });

    assert_eq!(accepted.len(), places_left);
    assert_eq!(
        consensus_adapter.num_inflight_transactions(),
        hard_limit as u64
    );
    drop(accepted);
    assert_eq!(
        consensus_adapter.num_inflight_transactions(),
        (hard_limit - places_left) as u64
    );
}

/// [`ConsensusAdapter::submit_recovered()`] counts every transaction recovered
/// from the pending consensus table at once, before its submission task
/// starts, so admissions right after a restart see them.
#[tokio::test]
async fn recovered_transactions_count_in_the_consensus_queue_before_their_tasks_start() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object1 = Object::with_owner_for_testing(sender);
    let gas_object2 = Object::with_owner_for_testing(sender);

    let authority_state = TestAuthorityBuilder::new().build().await;
    let epoch_store = authority_state.epoch_store_for_testing();
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let recovered: Vec<_> = (0..2)
        .map(|_| {
            ConsensusTransaction::new_user_transaction(make_transfer_object_transaction(
                gas_object1.object_ref(),
                gas_object2.object_ref(),
                sender,
                &sender_key,
                Address::random(),
                rgp,
            ))
        })
        .collect();
    epoch_store
        .insert_pending_consensus_transactions(&recovered, None)
        .unwrap();

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));
    // The test runtime runs one task at a time, so no submission task has
    // started when the count is read.
    consensus_adapter.submit_recovered(&epoch_store);
    assert_eq!(
        consensus_adapter.num_inflight_transactions(),
        recovered.len() as u64
    );
}

/// In the P-COOL flow, [`AuthorityState::reserve_consensus_queue_slot()`]
/// refuses a transaction when every attestation dry run is taken and no place
/// is left to wait for one, and names the attestation limit as the source.
/// [`AuthorityState::acquire_attestation_permit()`] refuses and counts the
/// same way. The certificate flow does not check that limit.
#[tokio::test]
async fn overload_check_refuses_while_every_attestation_dry_run_is_taken() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_object1 = Object::with_owner_for_testing(sender);
    let gas_object2 = Object::with_owner_for_testing(sender);
    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[gas_object1.clone(), gas_object2.clone()])
        .with_authority_overload_config(AuthorityOverloadConfig {
            max_concurrent_attestations: NonZeroUsize::new(1),
            max_queued_attestations: Some(0),
            ..Default::default()
        })
        .build()
        .await;
    let consensus_adapter = Arc::new(ConsensusAdapter::new(
        Arc::new(MockConsensusClient::new()),
        CheckpointStore::new_for_tests(),
        authority_state.name,
        Arc::new(ConnectionMonitorStatusForTests {}),
        100_000,
        100_000,
        None,
        None,
        ConsensusAdapterMetrics::new_test(),
        50,
    ));
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let tx = make_transfer_object_transaction(
        gas_object1.object_ref(),
        gas_object2.object_ref(),
        sender,
        &sender_key,
        Address::random(),
        rgp,
    );
    let check = |pcool_flow_enabled| {
        if pcool_flow_enabled {
            // The P-COOL admission check. The slot it takes is released at
            // once.
            authority_state
                .reserve_consensus_queue_slot(&consensus_adapter, tx.data())
                .map(drop)
        } else {
            authority_state.check_system_overload(&consensus_adapter, tx.data(), false)
        }
    };

    check(true).unwrap();

    let permit = authority_state.acquire_attestation_permit().await.unwrap();
    let result = check(true);
    assert!(
        matches!(result, Err(IotaError::ValidatorOverloadedRetryAfter { .. })),
        "expected an overload rejection, got {result:?}"
    );
    assert_eq!(
        authority_state
            .metrics
            .transaction_overload_sources
            .with_label_values(&["attestation"])
            .get(),
        1
    );
    assert_eq!(authority_state.metrics.attestations_rejected_total.get(), 1);
    check(false).unwrap();

    let error = authority_state.acquire_attestation_permit().await.err();
    assert!(
        matches!(error, Some(IotaError::ValidatorOverloadedRetryAfter { .. })),
        "expected an overload rejection, got {error:?}"
    );
    assert_eq!(
        authority_state
            .metrics
            .transaction_overload_sources
            .with_label_values(&["attestation"])
            .get(),
        2
    );
    assert_eq!(authority_state.metrics.attestations_rejected_total.get(), 2);

    drop(permit);
    check(true).unwrap();
}

/// Builds an authority with the P-COOL flow, and with it deny rule
/// governance, toggled.
async fn authority_with_pcool_flow(enabled: bool) -> Arc<AuthorityState> {
    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_enable_pcool_flow_for_testing(enabled);
    TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config)
        .build()
        .await
}

/// The end-of-epoch transaction creates the `TransactionDenyRules` object
/// exactly when the P-COOL flow is enabled and the object does
/// not exist at epoch start.
#[rstest::rstest]
#[tokio::test]
async fn advance_epoch_tx_creates_deny_rules_object_under_flag(
    #[values(false, true)] enabled: bool,
) {
    use iota_sdk_types::GasCostSummary;
    use iota_types::IOTA_TRANSACTION_DENY_RULES_OBJECT_ID;

    use crate::authority::epoch_start_configuration::EpochStartConfigTrait;

    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_enable_pcool_flow_for_testing(enabled);
    let authority = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config)
        .build()
        .await;
    let epoch_store = authority.epoch_store_for_testing();
    assert!(
        epoch_store
            .epoch_start_config()
            .transaction_deny_rules_obj_initial_shared_version()
            .is_none()
    );

    // One full score for the single-validator test committee.
    let (_, _, effects) = authority
        .create_and_execute_advance_epoch_tx(
            &epoch_store,
            &GasCostSummary::new(0, 0, 0, 0, 0),
            1, // checkpoint
            0, // epoch_start_timestamp_ms
            vec![u16::MAX as u64 + 1],
        )
        .await
        .expect("advance epoch tx must succeed");

    let created = effects
        .created()
        .iter()
        .any(|created| created.reference().object_id == IOTA_TRANSACTION_DENY_RULES_OBJECT_ID);
    assert_eq!(created, enabled);
}

/// A `TransactionDenyRuleProposal` whose declared authority matches `author` is
/// recorded through the consensus pipeline and its rules become active for the
/// next commit; a proposal whose author does not match the consensus block
/// author is dropped by `verify_consensus_transaction`.
#[tokio::test]
async fn deny_rule_proposal_through_consensus_updates_active_set() {
    use iota_sdk_types::{Address, DenyRuleSet};
    use iota_types::{
        deny_rule_governance::DenyRuleConfig, messages_consensus::TransactionDenyRuleProposal,
    };

    let authority = TestAuthorityBuilder::new().build().await;
    let epoch_store = authority.epoch_store_for_testing();
    // Single-validator test committee: this authority holds all stake and
    // clears both the f+1 and 2f+1 thresholds alone.
    let me = epoch_store.name;
    let checkpoint_service = Arc::new(CheckpointServiceNoop {});

    // Drive a proposal through consensus, authored by this validator.
    let denied = Address::new([9u8; 32]);
    let proposal = TransactionDenyRuleProposal {
        authority: me,
        generation: 1,
        proposed_rules: DenyRuleSet {
            denied_addresses: [denied].into(),
            user_transaction_disabled: true,
            ..Default::default()
        },
    };
    let sequenced = SequencedConsensusTransaction {
        certificate_author_index: 0,
        certificate_author: me,
        consensus_index: Default::default(),
        transaction: crate::consensus_handler::SequencedConsensusTransactionKind::External(
            ConsensusTransaction::new_transaction_deny_rule_proposal(proposal),
        ),
    };
    epoch_store
        .process_consensus_transactions_for_tests(
            vec![sequenced],
            &checkpoint_service,
            authority.get_object_cache_reader().as_ref(),
            &authority.metrics,
            true,
            authority.as_ref(),
        )
        .await
        .unwrap();

    // Recorded and aggregated: the rules are active for subsequent commits.
    let active = epoch_store.get_active_transaction_deny_rules();
    assert!(active.is_address_denied(&denied));
    assert!(active.user_transaction_disabled());

    // A proposal whose declared authority does not match the consensus block
    // author is dropped before recording, leaving the active set unchanged.
    let other = AuthorityName::ZERO;
    let forged = TransactionDenyRuleProposal {
        authority: other,
        generation: 2,
        proposed_rules: rules_denying(Address::new([1u8; 32])),
    };
    let sequenced = SequencedConsensusTransaction {
        certificate_author_index: 0,
        certificate_author: me, // author != forged.authority
        consensus_index: Default::default(),
        transaction: crate::consensus_handler::SequencedConsensusTransactionKind::External(
            ConsensusTransaction::new_transaction_deny_rule_proposal(forged),
        ),
    };
    epoch_store
        .process_consensus_transactions_for_tests(
            vec![sequenced],
            &checkpoint_service,
            authority.get_object_cache_reader().as_ref(),
            &authority.metrics,
            true,
            authority.as_ref(),
        )
        .await
        .unwrap();

    let active = epoch_store.get_active_transaction_deny_rules();
    assert!(!active.is_address_denied(&Address::new([1u8; 32])));
    assert!(active.is_address_denied(&denied)); // original still in force
}

/// With the feature flag disabled, a well-formed proposal is ignored by the
/// consensus handler and never affects the active set.
#[tokio::test]
async fn deny_rule_proposal_ignored_when_flag_disabled() {
    use iota_sdk_types::Address;
    use iota_types::{
        deny_rule_governance::DenyRuleConfig, messages_consensus::TransactionDenyRuleProposal,
    };

    let authority = authority_with_pcool_flow(false).await;
    let epoch_store = authority.epoch_store_for_testing();
    let me = epoch_store.name;

    let denied = Address::new([9u8; 32]);
    let proposal = TransactionDenyRuleProposal {
        authority: me,
        generation: 1,
        proposed_rules: rules_denying(denied),
    };
    let sequenced = SequencedConsensusTransaction {
        certificate_author_index: 0,
        certificate_author: me,
        consensus_index: Default::default(),
        transaction: crate::consensus_handler::SequencedConsensusTransactionKind::External(
            ConsensusTransaction::new_transaction_deny_rule_proposal(proposal),
        ),
    };
    epoch_store
        .process_consensus_transactions_for_tests(
            vec![sequenced],
            &Arc::new(CheckpointServiceNoop {}),
            authority.get_object_cache_reader().as_ref(),
            &authority.metrics,
            true,
            authority.as_ref(),
        )
        .await
        .unwrap();

    assert!(
        !epoch_store
            .get_active_transaction_deny_rules()
            .is_address_denied(&denied)
    );
}

fn rules_denying(address: iota_sdk_types::Address) -> iota_sdk_types::DenyRuleSet {
    iota_sdk_types::DenyRuleSet {
        denied_addresses: [address].into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn test_effects_equivocation_prevented_at_signing_not_execution() {
    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let recipient = dbg_addr(2);
    let object_id = ObjectId::random();
    let gas_object_id = ObjectId::random();
    let authority_state =
        init_state_with_ids(vec![(sender, object_id), (sender, gas_object_id)]).await;
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let transfer_transaction = init_transfer_transaction(
        &authority_state,
        sender,
        &sender_key,
        recipient,
        object.object_ref(),
        gas_object.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let epoch_store = authority_state.epoch_store_for_testing();
    let executable = VerifiedExecutableTransaction::new_from_checkpoint(
        transfer_transaction,
        epoch_store.epoch(),
        1,
    );
    let tx_digest = *executable.digest();

    // Simulate having previously signed different effects for this transaction, as
    // could happen if a divergent re-execution occurs after signed effects were
    // returned to a client but before the transaction was committed to a
    // checkpoint.
    let previously_signed_digest = TransactionEffectsDigest::random();
    let previously_signed_sig = AuthoritySignInfo::new(
        epoch_store.epoch(),
        &TestEffectsBuilder::new(executable.data()).build(),
        Intent::iota_app(IntentScope::TransactionEffects),
        authority_state.name,
        &*authority_state.secret,
    );
    epoch_store
        .insert_effects_digest_and_signature(
            &tx_digest,
            &previously_signed_digest,
            &previously_signed_sig,
        )
        .unwrap();

    // Execution must not consult previously signed effects: it succeeds even
    // though the resulting effects differ from the previously signed digest.
    epoch_store.assign_to_a_new_commit_for_testing(&[executable.key()]);
    let (effects, execution_error) = authority_state
        .try_execute_immediately(&executable, ExecutionEnv::new(), &epoch_store)
        .unwrap();
    assert!(execution_error.is_none());
    assert_ne!(effects.digest(), previously_signed_digest);

    // Signing must refuse to contradict the previously signed effects.
    let err = authority_state
        .get_signed_effects_and_maybe_resign(&tx_digest, &epoch_store)
        .unwrap_err();
    assert!(matches!(
        err,
        IotaError::GenericAuthority { ref error }
            if error.contains("differs from previously signed effects digest")
    ));

    // Recording a conflicting digest for the same transaction is rejected.
    let err = epoch_store
        .insert_effects_digest_and_signature(&tx_digest, &effects.digest(), &previously_signed_sig)
        .unwrap_err();
    assert!(matches!(
        err,
        IotaError::GenericAuthority { ref error }
            if error.contains("differs from previously signed effects digest")
    ));

    // Re-recording the same digest remains idempotent.
    epoch_store
        .insert_effects_digest_and_signature(
            &tx_digest,
            &previously_signed_digest,
            &previously_signed_sig,
        )
        .unwrap();
}

/// Simulates `transaction` under both `VmChecks` modes and asserts that each
/// run is rejected by the size limit named by `limit_name`.
#[track_caller]
fn assert_simulation_rejects_for_size(
    fullnode: &AuthorityState,
    transaction: Transaction,
    limit_name: &str,
) {
    for checks in [VmChecks::Enabled, VmChecks::Disabled] {
        let Err(error) = fullnode.simulate_transaction(transaction.clone(), checks) else {
            panic!("{checks:?} should reject the transaction");
        };
        let IotaError::UserInput { error } = &error else {
            panic!("unexpected error for {checks:?}: {error:?}");
        };
        assert_size_limit_err(error, limit_name);
    }
}

#[tokio::test]
async fn simulate_rejects_a_randomness_input_past_the_last_input_index() {
    let (_validator, fullnode, _object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;

    // The randomness object sits at an index no `Argument::Input` can name.
    // The payload is also above `max_tx_size_bytes`, so the size cap answers
    // first; the input count itself is covered in iota-types.
    let pt = ptb_with_pure_inputs(MAX_PROGRAMMABLE_TX_INPUTS + 1, 0, true);
    let transaction =
        Transaction::new_programmable(Address::random(), vec![], pt, 10_000_000, 1000);
    assert_simulation_rejects_for_size(
        &fullnode,
        transaction,
        "serialized transaction size exceeded maximum",
    );
}

#[tokio::test]
async fn simulate_rejects_a_transaction_above_the_size_limit() {
    let (_validator, fullnode, _object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(vec![]).await;
    let pt = {
        let epoch_store = fullnode.epoch_store_for_testing();
        ptb_above_max_tx_size(epoch_store.protocol_config())
    };
    let transaction =
        Transaction::new_programmable(Address::random(), vec![], pt, 10_000_000, 1000);
    assert_simulation_rejects_for_size(
        &fullnode,
        transaction,
        "serialized transaction size exceeded maximum",
    );
}

/// A simulation meters the packages a transaction publishes with the node's
/// own `VerifierSigningConfig` under both `VmChecks` modes. Execution verifies
/// a published package with neither a limit nor a meter, trusting signing to
/// have bounded it, so a simulation that skips the signing-time checks has to
/// bound it itself.
#[tokio::test]
async fn simulate_meters_published_packages_with_the_node_signing_limits() {
    use iota_config::verifier_signing_config::VerifierSigningConfig;
    use iota_move_build::BuildConfig;
    use iota_types::crypto::get_authority_key_pair;

    // A one-tick meter fails the first function it meters.
    let node_limits: VerifierSigningConfig = serde_yaml::from_str(concat!(
        "max-per-fun-meter-units: 1\n",
        "max-per-mod-meter-units: 1\n",
        "max-per-pkg-meter-units: 1\n",
    ))
    .unwrap();
    let fullnode_key_pair = get_authority_key_pair().1;
    let fullnode = TestAuthorityBuilder::new()
        .with_keypair(&fullnode_key_pair)
        .with_verifier_signing_config(node_limits)
        .build()
        .await;

    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("src/unit_tests/data/object_basics");
    let modules = BuildConfig::new_for_testing()
        .build(&path)
        .unwrap()
        .get_package_bytes(false);
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.publish_immutable(modules, BuiltInFramework::all_package_ids());
    // Gas is left unset for the simulation to fill in, the way the RPC layer
    // leaves it.
    let transaction =
        Transaction::new_programmable(Address::random(), vec![], builder.finish(), 0, 0);

    for checks in [VmChecks::Enabled, VmChecks::Disabled] {
        let Err(error) = fullnode.simulate_transaction(transaction.clone(), checks) else {
            panic!("{checks:?} should reject the package under the node's signing limits");
        };
        assert!(
            matches!(
                error,
                IotaError::UserInput {
                    error: UserInputError::PackageVerificationTimedout { .. }
                }
            ),
            "unexpected error for {checks:?}: {error:?}"
        );
    }
}

/// The epoch boundary expires the historic-object buckets outside the
/// retention, which counts the epochs kept beyond the current one.
#[tokio::test]
async fn reconfiguration_expires_buckets_beyond_the_retention() {
    use iota_types::storage::ObjectKey;

    let authority = TestAuthorityBuilder::new()
        .with_num_epochs_to_retain(1)
        .build()
        .await;
    let historic = authority.get_historic_objects();

    let relocated: Vec<ObjectKey> = (0..=3)
        .map(|epoch| {
            let object = Object::immutable_with_id_for_testing(ObjectId::random());
            let key = ObjectKey(object.id(), object.version());
            let bucket = historic.ensure(epoch).unwrap();
            let objects = &authority.database_for_testing().perpetual_tables.objects;
            let mut batch = objects.batch();
            batch
                .insert_batch_tagged(&bucket.objects, [(key, object)])
                .unwrap();
            batch.write().unwrap();
            key
        })
        .collect();

    // Retaining one epoch beyond epoch 3 keeps the buckets of 3 and 2.
    authority.advance_historic_buckets(3).await.unwrap();
    assert_eq!(historic.earliest_bucket_epoch(), Some(2));
    assert_eq!(historic.get(&relocated[0]).unwrap(), None);
    assert_eq!(historic.get(&relocated[1]).unwrap(), None);
    assert!(historic.get(&relocated[2]).unwrap().is_some());
    assert!(historic.get(&relocated[3]).unwrap().is_some());
}

/// A bucket from the epoch of a checkpoint an object retention guard holds on
/// survives the epoch boundary that would expire it, so a response still
/// reading the versions a transaction superseded finds them; the next boundary
/// after the guard is dropped expires it.
#[tokio::test]
async fn reconfiguration_keeps_the_buckets_a_retention_guard_reads() {
    use iota_types::storage::ObjectKey;

    let authority = TestAuthorityBuilder::new()
        .with_num_epochs_to_retain(0)
        .build()
        .await;
    let historic = authority.get_historic_objects();
    let relocated: Vec<ObjectKey> = (0..=2)
        .map(|epoch| {
            let object = Object::immutable_with_id_for_testing(ObjectId::random());
            let key = ObjectKey(object.id(), object.version());
            let bucket = historic.ensure(epoch).unwrap();
            let objects = &authority.database_for_testing().perpetual_tables.objects;
            let mut batch = objects.batch();
            batch
                .insert_batch_tagged(&bucket.objects, [(key, object)])
                .unwrap();
            batch.write().unwrap();
            key
        })
        .collect();

    // A request arrives once checkpoint 5, of epoch 1, is executed.
    let retained = crate::test_utils::executed_checkpoint(1, 5);
    authority
        .checkpoint_store
        .insert_certified_checkpoint(&retained)
        .unwrap();
    authority.record_executed_for_object_retention(retained.sequence_number());
    let guard = authority.retain_objects();

    // A retention of 0 would keep only epoch 2's bucket.
    authority.advance_historic_buckets(2).await.unwrap();
    assert_eq!(historic.get(&relocated[0]).unwrap(), None);
    assert!(historic.get(&relocated[1]).unwrap().is_some());
    assert!(historic.get(&relocated[2]).unwrap().is_some());

    drop(guard);
    authority.advance_historic_buckets(3).await.unwrap();
    assert_eq!(historic.get(&relocated[1]).unwrap(), None);
    assert_eq!(historic.get(&relocated[2]).unwrap(), None);
}

/// The background expiry runs for each epoch announced to it, and again once
/// a retention guard that kept a bucket is dropped, without waiting for the
/// next epoch.
#[tokio::test]
async fn the_background_expiry_drops_a_kept_bucket_once_its_guard_is_dropped() {
    use iota_types::storage::ObjectKey;

    let authority = TestAuthorityBuilder::new()
        .with_num_epochs_to_retain(0)
        .build()
        .await;
    let historic = authority.get_historic_objects();
    let relocated: Vec<ObjectKey> = (0..=2)
        .map(|epoch| {
            let object = Object::immutable_with_id_for_testing(ObjectId::random());
            let key = ObjectKey(object.id(), object.version());
            let bucket = historic.ensure(epoch).unwrap();
            let objects = &authority.database_for_testing().perpetual_tables.objects;
            let mut batch = objects.batch();
            batch
                .insert_batch_tagged(&bucket.objects, [(key, object)])
                .unwrap();
            batch.write().unwrap();
            key
        })
        .collect();

    let retained = crate::test_utils::executed_checkpoint(1, 5);
    authority
        .checkpoint_store
        .insert_certified_checkpoint(&retained)
        .unwrap();
    authority.record_executed_for_object_retention(retained.sequence_number());
    let guard = authority.retain_objects();

    let gone = |key: ObjectKey| async move {
        for _ in 0..200 {
            if historic.get(&key).unwrap().is_none() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    };

    authority.historic_bucket_expiry.send_replace(2);
    assert!(gone(relocated[0]).await, "epoch 0's bucket must expire");
    assert!(historic.get(&relocated[1]).unwrap().is_some());

    drop(guard);
    assert!(
        gone(relocated[1]).await,
        "epoch 1's bucket must expire once its guard is dropped"
    );
    assert!(historic.get(&relocated[2]).unwrap().is_some());
}

/// A retention of `u64::MAX` turns object expiry off.
#[tokio::test]
async fn reconfiguration_retains_every_bucket_when_expiry_is_disabled() {
    use iota_types::storage::ObjectKey;

    let authority = TestAuthorityBuilder::new()
        .with_num_epochs_to_retain(u64::MAX)
        .build()
        .await;
    let historic = authority.get_historic_objects();

    let object = Object::immutable_with_id_for_testing(ObjectId::random());
    let relocated = ObjectKey(object.id(), object.version());
    let bucket = historic.ensure(0).unwrap();
    let objects = &authority.database_for_testing().perpetual_tables.objects;
    let mut batch = objects.batch();
    batch
        .insert_batch_tagged(&bucket.objects, [(relocated, object)])
        .unwrap();
    batch.write().unwrap();

    for epoch in 1..=3 {
        authority.advance_historic_buckets(epoch).await.unwrap();
    }
    assert_eq!(historic.earliest_bucket_epoch(), Some(0));
    assert!(historic.get(&relocated).unwrap().is_some());
}

/// The epoch boundary expires the ledger and checkpoint buckets outside the
/// retention, counted back from the epoch just executed. A bucket state sync
/// wrote for a later epoch is neither dropped nor counted.
#[tokio::test]
async fn reconfiguration_expires_ledger_buckets_beyond_the_retention() {
    use iota_sdk_types::TransactionEffectsDigest;
    use iota_types::messages_checkpoint::{FullCheckpointContents, VerifiedCheckpoint};

    use crate::checkpoints::test_checkpoint_with_contents;

    const SYNCED_AHEAD_EPOCH: EpochId = 5;

    let authority = TestAuthorityBuilder::new()
        .with_num_epochs_to_retain_for_checkpoints(2)
        .build()
        .await;
    let ledger = authority.get_historic_ledger();
    let checkpoint_store = &authority.checkpoint_store;
    let historic_checkpoints = &checkpoint_store.historic_checkpoints;

    let epochs = [0, 1, 2, 3, SYNCED_AHEAD_EPOCH];
    let seeded: Vec<(TransactionDigest, VerifiedCheckpoint)> = epochs
        .iter()
        .map(|&epoch| {
            let digest = TransactionDigest::random();
            let bucket = ledger.ensure(epoch).unwrap();
            let mut batch = bucket.executed_effects.batch();
            batch
                .insert_batch_tagged(
                    &bucket.executed_effects,
                    [(digest, TransactionEffectsDigest::random())],
                )
                .unwrap()
                .insert_batch_tagged(&bucket.tx_to_checkpoint, [(digest, epoch)])
                .unwrap();
            batch.write().unwrap();

            let full_contents = FullCheckpointContents::random_for_testing();
            let checkpoint = test_checkpoint_with_contents(epoch, epoch, &full_contents);
            checkpoint_store
                .insert_checkpoint_contents(&checkpoint, full_contents.checkpoint_contents())
                .unwrap();
            checkpoint_store
                .insert_certified_checkpoint(&checkpoint)
                .unwrap();
            (digest, checkpoint)
        })
        .collect();

    // Entering epoch 4 leaves epoch 3, and retaining two epochs from there
    // keeps 2 and 3.
    authority.advance_historic_buckets(4).await.unwrap();
    assert_eq!(ledger.earliest_bucket_epoch(), Some(2));
    assert_eq!(historic_checkpoints.earliest_bucket_epoch(), Some(2));

    for (&epoch, (digest, checkpoint)) in epochs.iter().zip(&seeded) {
        let retained = epoch >= 2;
        assert_eq!(
            ledger
                .get_transaction_checkpoint(digest)
                .unwrap()
                .map(|(_, sequence)| sequence),
            retained.then_some(epoch),
            "epoch {epoch}'s transaction history",
        );
        assert_eq!(
            checkpoint_store
                .get_checkpoint_by_digest(checkpoint.digest())
                .unwrap()
                .is_some(),
            retained,
            "epoch {epoch}'s checkpoint history",
        );
        assert_eq!(
            checkpoint_store
                .get_checkpoint_contents(&checkpoint.contents_digest)
                .unwrap()
                .is_some(),
            retained,
            "epoch {epoch}'s checkpoint contents",
        );
    }
}

/// The index history retains exactly the configured number of epochs,
/// counting the epoch being entered.
#[tokio::test]
async fn the_index_history_retains_exactly_the_configured_epochs() {
    const EPOCHS_TO_RETAIN: u64 = 2;

    let authority = TestAuthorityBuilder::new()
        .with_num_epochs_to_retain_for_indexes(EPOCHS_TO_RETAIN)
        .build()
        .await;
    let indexes = authority.rpc_indexes_store.clone().unwrap();

    for epoch in 0..=3 {
        indexes.ensure_history_bucket_exists(epoch).unwrap();
    }
    assert_eq!(indexes.retained_history_epochs(), vec![0, 1, 2, 3]);

    authority.advance_historic_buckets(4).await.unwrap();

    assert_eq!(indexes.retained_history_epochs(), vec![2, 3, 4]);
    // A dropped epoch's bucket cannot be reopened.
    assert!(indexes.ensure_history_bucket_exists(1).is_err());
    assert!(indexes.ensure_history_bucket_exists(2).is_ok());
}

/// Expiring the checkpoint buckets moves `HighestPruned` up to the last
/// checkpoint of the newest expired epoch, and never back down.
#[tokio::test]
async fn expiring_the_checkpoint_buckets_moves_the_pruned_watermark() {
    use iota_types::messages_checkpoint::FullCheckpointContents;

    use crate::checkpoints::test_checkpoint_with_contents;

    let authority = TestAuthorityBuilder::new()
        .with_num_epochs_to_retain_for_checkpoints(2)
        .build()
        .await;
    let checkpoint_store = &authority.checkpoint_store;

    // Two checkpoints per epoch, so landing on the epoch's last one is checked.
    for epoch in 0..=3 {
        for sequence in [epoch * 2, epoch * 2 + 1] {
            let full_contents = FullCheckpointContents::random_for_testing();
            let checkpoint = test_checkpoint_with_contents(epoch, sequence, &full_contents);
            checkpoint_store
                .insert_checkpoint_contents(&checkpoint, full_contents.checkpoint_contents())
                .unwrap();
            checkpoint_store
                .insert_certified_checkpoint(&checkpoint)
                .unwrap();
            if sequence == epoch * 2 + 1 {
                checkpoint_store
                    .insert_epoch_last_checkpoint(epoch, &checkpoint)
                    .unwrap();
            }
        }
    }
    assert_eq!(
        checkpoint_store
            .get_highest_pruned_checkpoint_seq_number()
            .unwrap(),
        None,
    );

    // Keeps epochs 2 and 3, so up to epoch 1's last checkpoint is gone.
    authority.advance_historic_buckets(4).await.unwrap();
    assert_eq!(
        checkpoint_store
            .get_highest_pruned_checkpoint_seq_number()
            .unwrap(),
        Some(3),
    );

    // A higher watermark, as a formal-snapshot restore leaves, stays.
    let restored = checkpoint_store
        .get_checkpoint_by_sequence_number(5)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_pruned_checkpoint(&restored)
        .unwrap();
    authority.advance_historic_buckets(4).await.unwrap();
    assert_eq!(
        checkpoint_store
            .get_highest_pruned_checkpoint_seq_number()
            .unwrap(),
        Some(5),
    );
}

/// `HighestPruned` follows the ledger history when it has dropped more epochs
/// than the checkpoint history, since a checkpoint without its transactions
/// cannot be served either.
#[tokio::test]
async fn the_pruned_watermark_follows_the_higher_of_the_ledger_and_checkpoint_floors() {
    use iota_types::messages_checkpoint::FullCheckpointContents;

    use crate::checkpoints::test_checkpoint_with_contents;

    let authority = TestAuthorityBuilder::new()
        .with_num_epochs_to_retain_for_checkpoints(2)
        .build()
        .await;
    let checkpoint_store = &authority.checkpoint_store;
    for epoch in 0..=3 {
        let full_contents = FullCheckpointContents::random_for_testing();
        let checkpoint = test_checkpoint_with_contents(epoch, epoch, &full_contents);
        checkpoint_store
            .insert_checkpoint_contents(&checkpoint, full_contents.checkpoint_contents())
            .unwrap();
        checkpoint_store
            .insert_certified_checkpoint(&checkpoint)
            .unwrap();
        checkpoint_store
            .insert_epoch_last_checkpoint(epoch, &checkpoint)
            .unwrap();
        authority.get_historic_ledger().ensure(epoch).unwrap();
    }

    // The ledger history already dropped everything below epoch 4, as an
    // expiry whose checkpoint half failed leaves it.
    authority.get_historic_ledger().prune(4, 0, &|| {}).unwrap();
    authority.advance_historic_buckets(4).await.unwrap();

    assert_eq!(
        checkpoint_store
            .get_highest_pruned_checkpoint_seq_number()
            .unwrap(),
        Some(3),
    );
}

/// A restart does not write the genesis checkpoint again once epoch 0's
/// checkpoint bucket has expired.
#[tokio::test]
async fn a_restart_leaves_the_genesis_checkpoint_alone_once_its_epoch_expired() {
    use iota_types::messages_checkpoint::FullCheckpointContents;

    use crate::checkpoints::test_checkpoint_with_contents;

    let authority = TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .with_num_epochs_to_retain_for_checkpoints(2)
        .build()
        .await;
    let checkpoint_store = &authority.checkpoint_store;
    let genesis = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    let genesis_contents = checkpoint_store
        .get_checkpoint_contents(&genesis.contents_digest)
        .unwrap()
        .unwrap();

    // A later checkpoint the node has synced, so that a reset of the synced
    // watermark to genesis is observable.
    let full_contents = FullCheckpointContents::random_for_testing();
    let synced = test_checkpoint_with_contents(1, 9, &full_contents);
    checkpoint_store
        .insert_certified_checkpoint(&synced)
        .unwrap();
    checkpoint_store
        .set_highest_synced_checkpoint_subtle(&synced)
        .unwrap();

    for epoch in 1..=3 {
        authority.advance_historic_buckets(epoch).await.unwrap();
    }
    assert!(
        checkpoint_store
            .get_checkpoint_by_digest(genesis.digest())
            .unwrap()
            .is_none(),
        "epoch 0's bucket must have been expired for this to model a restart",
    );

    checkpoint_store.insert_genesis_checkpoint(
        genesis,
        genesis_contents,
        &authority.epoch_store_for_testing(),
    );
    assert_eq!(
        checkpoint_store
            .get_highest_synced_checkpoint_seq_number()
            .unwrap(),
        Some(9),
    );
}

/// The gRPC read store advertises object availability from the oldest bucket
/// it holds, and claims nothing below the executed watermark when that
/// bucket's epoch has no recorded start.
#[tokio::test]
async fn object_availability_follows_the_oldest_bucket_held() {
    use iota_node_storage::GrpcStateReader;

    // No genesis execution, so no bucket is written for epoch 0.
    let authority = TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .disable_execute_genesis_transactions()
        .build()
        .await;
    let checkpoint_store = &authority.checkpoint_store;
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    checkpoint_store
        .update_highest_executed_checkpoint(&genesis_checkpoint)
        .unwrap();

    let grpc_read_store = GrpcReadStore::new(
        authority.clone(),
        RocksDbStore::new(
            authority.execution_cache_trait_pointers.clone(),
            authority.committee_store().clone(),
            checkpoint_store.clone(),
        ),
    );

    let historic = authority.get_historic_objects();
    assert_eq!(
        historic.earliest_bucket_epoch(),
        None,
        "the fixture must start with no bucket for this to model a restore"
    );

    assert_eq!(
        grpc_read_store
            .get_lowest_available_checkpoint_objects()
            .unwrap(),
        1
    );

    // Nothing records where epoch 7 started.
    historic.ensure(7).unwrap();
    assert_eq!(
        grpc_read_store
            .get_lowest_available_checkpoint_objects()
            .unwrap(),
        1
    );

    // Epoch 0 needs no recorded start.
    historic.ensure(0).unwrap();
    assert_eq!(
        grpc_read_store
            .get_lowest_available_checkpoint_objects()
            .unwrap(),
        0
    );
}

/// A bucket that cannot be expired does not fail the reconfiguration; its
/// durable expiring marker keeps its versions unreadable and the next open
/// finishes the expiry.
#[tokio::test]
async fn a_failed_expiry_does_not_fail_reconfiguration() {
    use typed_store::Map;

    use crate::authority::historic_objects::HistoricObjects;

    let authority = TestAuthorityBuilder::new()
        .with_num_epochs_to_retain(1)
        .build()
        .await;
    let historic = authority.get_historic_objects();
    let oldest = historic.ensure(0).unwrap();
    for epoch in 1..=3 {
        historic.ensure(epoch).unwrap();
    }

    let store = authority.database_for_testing();
    HistoricObjects::corrupt_recorded_tombstones_for_testing(&store.perpetual_tables.objects.db, 0)
        .unwrap();

    authority
        .advance_historic_buckets(3)
        .await
        .expect("a failed expiry must not fail the epoch boundary");

    // The expiry did run and fail.
    assert!(oldest.expiring.get(&()).unwrap().is_some());
}

/// The background compaction compacts a closed epoch's checkpoint bucket that
/// holds several sorted runs, and does nothing once the work is stopped.
#[tokio::test]
async fn closed_bucket_compaction_compacts_until_stopped() {
    use iota_types::messages_checkpoint::FullCheckpointContents;

    use crate::checkpoints::test_checkpoint_with_contents;

    let authority = TestAuthorityBuilder::new().build().await;
    let checkpoint_store = authority.checkpoint_store.clone();
    let flat = &checkpoint_store.tables.watermarks;
    for sequence in [3, 4] {
        let contents = FullCheckpointContents::random_for_testing();
        let checkpoint = test_checkpoint_with_contents(1, sequence, &contents);
        checkpoint_store
            .insert_checkpoint_contents(&checkpoint, contents.checkpoint_contents())
            .unwrap();
        flat.flush_all().unwrap();
    }
    let cf_name = crate::epoch_buckets::bucket_cf_name("hist_ckpt_e", 1);
    assert_eq!(flat.db.sorted_runs(&cf_name).unwrap(), 2);

    let (_sender, mut epochs) = tokio::sync::watch::channel(2);
    epochs.borrow_and_update();
    let compact = |stopped: bool| {
        AuthorityState::compact_closed_buckets(
            2,
            authority.historic_objects.clone(),
            authority.historic_ledger.clone(),
            checkpoint_store.clone(),
            authority.rpc_indexes_store.clone(),
            epochs.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(stopped)),
        )
    };

    compact(true).await;
    assert_eq!(
        flat.db.sorted_runs(&cf_name).unwrap(),
        2,
        "stopped work compacts nothing"
    );
    compact(false).await;
    assert_eq!(flat.db.sorted_runs(&cf_name).unwrap(), 1);
}

/// The checkpoint contents a validator serves to state-sync peers carry the
/// signatures consensus pinned, also when the validator executed another copy
/// of the transaction with other signatures. Each replica executes one
/// certificate of T1 on arrival, the way `handle_certificates` does for an
/// owned-object-only certificate, then processes a consensus commit carrying
/// the pinned copy, and a real checkpoint builder builds checkpoint 0. The
/// served contents are checked with `FullCheckpointContents::verify`, the
/// check a state-sync receiver applies before accepting them. Each replica is
/// checked with the full-contents cache on (served from the builder's cache)
/// and off (rebuilt by `RocksDbStore` from the stored transactions).
#[tokio::test]
async fn served_checkpoint_contents_carry_the_pinned_signatures() {
    use std::time::Duration;

    use fastcrypto::{
        hash::{HashFunction, Sha256},
        rsa::{Base64UrlUnpadded, Encoding as _},
    };
    use iota_sdk_crypto::{Signer, secp256r1::Secp256r1PrivateKey};
    use iota_sdk_types::{
        CheckpointContents as SdkCheckpointContents, CheckpointSummary, PasskeyPublicKey,
        SimpleSignature, UserSignature, crypto::PasskeyAuthenticator,
    };
    use iota_types::{
        messages_checkpoint::{CertifiedCheckpointSummary, CheckpointContentsExt as _},
        storage::ReadStore as _,
    };
    use tokio::sync::mpsc;

    use crate::{
        checkpoints::{
            CheckpointMetrics, CheckpointService, CheckpointStore, FullCheckpointContentsCache,
            FullCheckpointContentsCacheMetrics,
        },
        consensus_handler::SequencedConsensusTransaction,
        execution_scheduler::ExecutionSchedulerAPI as _,
        global_state_hasher::GlobalStateHasher,
        storage::RocksDbStore,
    };

    let network =
        iota_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir().build();
    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_enable_pcool_flow_for_testing(false);

    let passkey_key = Secp256r1PrivateKey::random();
    let sender = PasskeyPublicKey::new(passkey_key.public_key()).derive_address();
    let ids: Vec<ObjectId> = (1u8..=2)
        .map(|i| {
            let mut id = [0u8; 32];
            id[0] = i;
            ObjectId::new(id)
        })
        .collect();

    let replica = || async {
        let state = TestAuthorityBuilder::new()
            .with_network_config(&network, 0)
            .with_protocol_config(protocol_config.clone())
            .build()
            .await;
        for id in &ids {
            state.insert_genesis_object(Object::with_id_owner_for_testing(*id, sender));
        }
        state
    };

    let sign = |tx: &Transaction, origin: &str| {
        let client_data_json = format!(
            r#"{{"type":"webauthn.get","challenge":"{}","origin":"{origin}"}}"#,
            Base64UrlUnpadded::encode_string(&tx.signing_digest())
        );
        let authenticator_data = vec![0u8; 37];
        let mut message = authenticator_data.clone();
        message.extend_from_slice(&Sha256::digest(client_data_json.as_bytes()).digest);
        let signature: SimpleSignature = passkey_key.sign(&message);
        let passkey =
            PasskeyAuthenticator::new(authenticator_data, client_data_json, signature).unwrap();
        TransactionEnvelope::from_user_sig_data(
            tx.clone(),
            vec![UserSignature::PasskeyAuthenticator(passkey)],
        )
    };

    let first = replica().await;
    let rgp = first.reference_gas_price_for_testing().unwrap();
    let t1 = Transaction::new_transfer(
        Address::random(),
        first.get_object(&ids[0]).unwrap().object_ref(),
        sender,
        first.get_object(&ids[1]).unwrap().object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    // Two certificates of one transaction: same digest, different user
    // signatures. The first is the copy consensus sequences.
    let pinned = init_certified_transaction(sign(&t1, "https://a.io"), &first);
    let other = init_certified_transaction(sign(&t1, "https://b.io"), &first);
    assert_eq!(pinned.digest(), other.digest());
    assert_ne!(pinned.data().signatures(), other.data().signatures());
    let digest = *pinned.digest();
    let pinned_sigs = pinned.data().signatures().to_vec();

    // (executed certificate, full-contents cache on) for each replica.
    let cases = [
        (pinned.clone(), true),
        (pinned.clone(), false),
        (other.clone(), true),
        (other.clone(), false),
    ];
    for (index, (executed, cache_on)) in cases.into_iter().enumerate() {
        let state = if index == 0 {
            first.clone()
        } else {
            replica().await
        };
        let epoch_store = state.epoch_store_for_testing().clone();
        for cert in [&pinned, &other] {
            cert.validity_check(&epoch_store.tx_validity_check_context())
                .unwrap();
            epoch_store
                .signature_verifier
                .multi_verify_certs(vec![cert.clone().into_inner()])
                .await
                .into_iter()
                .for_each(|r| {
                    r.unwrap();
                });
        }

        // Executed on arrival, before any consensus copy is sequenced.
        state
            .wait_for_certificate_execution(&executed, &epoch_store)
            .await
            .unwrap();

        let tmp_dir = iota_common::tempdir();
        let contents_cache = if cache_on {
            FullCheckpointContentsCache::default()
        } else {
            FullCheckpointContentsCache::new(0, FullCheckpointContentsCacheMetrics::new_for_tests())
        };
        let checkpoint_store =
            CheckpointStore::new_with_contents_cache(tmp_dir.path(), None, contents_cache);
        let (output, mut result) = mpsc::channel::<(SdkCheckpointContents, CheckpointSummary)>(10);
        let (certified_output, _certified_result) = mpsc::channel::<CertifiedCheckpointSummary>(10);
        let hasher = Arc::new(GlobalStateHasher::new_for_tests(
            state.get_global_state_hash_store().clone(),
        ));
        let checkpoint_service = CheckpointService::build(
            state.clone(),
            checkpoint_store.clone(),
            epoch_store.clone(),
            state.get_transaction_cache_reader().clone(),
            Arc::downgrade(&hasher),
            Box::new(output),
            Box::new(certified_output),
            CheckpointMetrics::new_for_tests(),
            100,
            30 * 1024 * 1024,
        );
        let _tasks = checkpoint_service.spawn(None).await;

        // One commit carrying the pinned copy of T1.
        let sequenced = vec![SequencedConsensusTransaction::new_test(
            ConsensusTransaction::new_certificate_message(&state.name, pinned.clone().into_inner()),
        )];
        let (schedulables, _) = epoch_store
            .process_consensus_transactions_for_tests(
                sequenced,
                &checkpoint_service,
                state.get_object_cache_reader().as_ref(),
                &state.metrics,
                true,
                &state,
            )
            .await
            .unwrap();
        // As the consensus handler does; T1 is already executed.
        state.execution_scheduler().enqueue(
            drop_attestations(schedulables)
                .into_iter()
                .map(|s| (s, ExecutionEnv::new()))
                .collect(),
            &epoch_store,
        );

        let (contents, summary) = tokio::time::timeout(Duration::from_secs(60), result.recv())
            .await
            .unwrap()
            .unwrap();
        // The contents pin the sequenced copy's signatures.
        let (_, sigs) = contents
            .into_iter_with_signatures()
            .find(|(digests, _)| digests.transaction == digest)
            .expect("checkpoint 0 holds T1");
        assert_eq!(sigs, pinned_sigs);
        // The later consensus copy did not replace the stored envelope.
        let stored = state
            .get_transaction_cache_reader()
            .get_transaction_block(&digest)
            .unwrap();
        assert_eq!(stored.data().signatures(), executed.data().signatures());

        // What this node serves to a state-sync peer.
        let rocks = RocksDbStore::new(
            state.execution_cache_trait_pointers.clone(),
            state.committee_store().clone(),
            checkpoint_store.clone(),
        );
        assert_eq!(
            checkpoint_store
                .get_full_checkpoint_contents_by_digest(&summary.contents_digest)
                .is_some(),
            cache_on,
            "served from the builder's cache only when the cache is on"
        );
        let served = rocks
            .try_get_full_checkpoint_contents(&summary.contents_digest)
            .unwrap()
            .expect("the node serves the contents of a checkpoint it built");
        let executed_pinned = executed.data().signatures() == pinned_sigs.as_slice();
        served
            .verify(summary.contents_digest)
            .unwrap_or_else(|err| {
                panic!("executed pinned copy: {executed_pinned}, cache on: {cache_on}: {err}")
            });
    }
}

/// A fullnode simulates a `ClaimAccount` of an address until its latest state
/// records the address as claimed. From then on the simulation is rejected, as
/// a validator rejects the claim before consensus.
#[tokio::test]
async fn test_simulate_rejects_a_claim_account_of_a_claimed_address() {
    use iota_types::transaction::TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE;

    let (sender, sender_key): (Address, AccountPrivateKey) = get_key_pair();
    let claim = iota_sdk_types::SmartAccountClaim::new(
        &iota_sdk_types::crypto::PublicKey::Ed25519(sender_key.public_key()),
    );
    let gas = [ObjectId::random(), ObjectId::random()];
    let (_validator, fullnode, _object_basics) =
        init_state_with_ids_and_object_basics_with_fullnode(gas.map(|id| (sender, id))).await;
    let epoch_store = fullnode.epoch_store_for_testing();
    let gas_price = epoch_store.reference_gas_price();
    let claim_paid_with = |gas_id: &ObjectId| {
        claim_account_transaction(
            &claim,
            sender,
            fullnode.get_object(gas_id).unwrap().object_ref(),
            gas_price,
            TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE * gas_price,
        )
    };
    let first = claim_paid_with(&gas[0]);
    let second = claim_paid_with(&gas[1]);

    let simulated = fullnode
        .simulate_transaction(second.clone(), VmChecks::Enabled)
        .unwrap();
    assert!(
        simulated.effects.status().is_success(),
        "{:?}",
        simulated.effects.status()
    );

    let first = epoch_store
        .verify_transaction(to_sender_signed_transaction(first, &sender_key))
        .unwrap();
    let executable =
        VerifiedExecutableTransaction::new_from_checkpoint(first, epoch_store.epoch(), 1);
    epoch_store.assign_to_a_new_commit_for_testing(&[executable.key()]);
    let (effects, execution_error) = fullnode
        .try_execute_immediately(&executable, ExecutionEnv::new(), &epoch_store)
        .unwrap();
    assert!(
        effects.status().is_success(),
        "{:?}, {execution_error:?}",
        effects.status()
    );

    for checks in [VmChecks::Enabled, VmChecks::Disabled] {
        let Err(error) = fullnode.simulate_transaction(second.clone(), checks) else {
            panic!("{checks:?} should reject the claim");
        };
        assert_eq!(
            error,
            IotaError::from(UserInputError::AccountAlreadyExplicit { address: sender }),
            "{checks:?}"
        );
    }
}
