// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{net::SocketAddr, num::NonZeroUsize};

use fastcrypto::traits::KeyPair;
use iota_config::{
    node::AuthorityOverloadConfig,
    setting::Setting,
    transaction_deny_config::{TransactionDenyConfig, TransactionDenyConfigBuilder},
};
use iota_network::api::{
    GetCheckpointRequest, GetTxStatusRequest, NotifyCapabilitiesRequest, SubmitTxRequest,
    TxStatusQuery, ValidatorPeer, ValidatorV2,
};
use iota_protocol_config::{Chain, ProtocolConfig};
use iota_sdk_types::{
    Address, Argument, Command, GasPayment, Identifier, ObjectId, ObjectReference,
    ProgrammableTransaction, SplitCoins, Transaction, TransactionDigest, TransactionEffectsDigest,
    TransactionKind,
    crypto::{Intent, IntentMessage, IntentScope, IntentScope::AuthorityCapabilities},
};
use iota_test_transaction_builder::TestTransactionBuilder;
use iota_types::{
    base_types::{AuthorityName, dbg_addr, dbg_object_id, random_object_ref},
    crypto::{
        AccountPrivateKey, AuthorityKeyPair, AuthoritySignInfo, AuthoritySignature,
        IotaAuthoritySignature, get_authority_key_pair, get_key_pair,
    },
    error::{IotaError, UserInputError},
    executable_transaction::VerifiedExecutableTransaction,
    messages_checkpoint::CheckpointResponse,
    messages_consensus::{AuthorityCapabilitiesV1, SignedAuthorityCapabilitiesV1},
    messages_grpc::{LayoutGenerationOption, TxStatusUpdate},
    object::Object,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    supported_protocol_versions::SupportedProtocolVersions,
    traffic_control::ClientIdSource,
    transaction::{
        CallArg, TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS, TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        VerifiedTransaction,
    },
    utils::{to_sender_signed_transaction, to_sender_signed_transaction_with_multi_signers},
};
use tokio_stream::StreamExt;

use super::*;
use crate::{
    authority::{
        AuthorityState, ExecutionEnv,
        authority_test_utils::init_certified_transaction,
        authority_tests::{init_state_with_ids_and_object_basics, init_state_with_object_id},
        test_authority_builder::TestAuthorityBuilder,
    },
    authority_client::{NetworkAuthorityClient, validator::ValidatorAPI},
    authority_server::{
        AuthorityServer, ValidatorService, ValidatorServiceMetrics, make_tonic_request_for_testing,
    },
    consensus_adapter::ConsensusAdapter,
};

// This is the most basic example of how to test the server logic
#[tokio::test]
async fn test_simple_request() {
    let sender = dbg_addr(1);
    let object_id = dbg_object_id(1);
    let authority_state = init_state_with_object_id(sender, object_id).await;

    // The following two fields are only needed for shared objects (not by this
    // bench).
    let server = AuthorityServer::new_for_test(authority_state.clone());

    let server_handle = server.spawn_for_test().await.unwrap();

    let client = NetworkAuthorityClient::connect(
        server_handle.address(),
        authority_state.config.network_private_key().public_key(),
    )
    .await
    .unwrap();

    let req =
        ObjectInfoRequest::latest_object_info_request(object_id, LayoutGenerationOption::Generate);

    client.handle_object_info_request(req).await.unwrap();
}

// TODO: Happy path tests for handling AuthorityCapabilities are not covered
//  here as the setup is more  complex and will be handled in end-to-end tests.

// This test verifies that the authority rejects capability notifications from
// unauthorized authorities (authorities that are not part of non-committee
// validators).
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_authority_reject_authority_capabilities() {
    telemetry_subscribers::init_for_testing();

    // Create one sender, one recipient addresses, and 2 gas objects.
    let (_sender, sender_key): (_, AuthorityKeyPair) = get_authority_key_pair();

    let mut protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
    protocol_config.set_select_committee_from_eligible_validators_for_testing(true);
    protocol_config.set_track_non_committee_eligible_validators_for_testing(true);
    protocol_config.set_select_committee_supporting_next_epoch_version(true);

    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config)
        .build()
        .await;

    // Create a validator service around the `authority_state`.
    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    // Create the validator service that will handle capability notifications
    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    // Create an authority capabilities message containing the authority's identity
    // and supported features
    let capabilities = AuthorityCapabilitiesV1::new(
        AuthorityName::new(sender_key.public().pubkey.to_bytes()), // Authority identifier
        Chain::Mainnet,                                            // Target blockchain network
        SupportedProtocolVersions::new_for_testing(1, 10),         // Protocol version range
        vec![],                                                    /* Empty capabilities list
                                                                    * for this test */
    );

    // Sign the capability message with the authority's private key
    // This creates a cryptographic proof that the message came from the claimed
    // authority
    let signature = AuthoritySignature::new_secure(
        &IntentMessage::new(Intent::iota_app(AuthorityCapabilities), &capabilities),
        &authority_state.current_epoch_for_testing(),
        &sender_key,
    );

    // Package the signed capabilities into a request message
    let request1 = HandleCapabilityNotificationRequestV1 {
        message: SignedAuthorityCapabilitiesV1::new_from_data_and_sig(capabilities, signature),
    };

    // Attempt to handle the capability notification and verify it gets rejected
    // The request should be rejected because the signer is not a non-committee
    // validator authorized to send capability notifications
    assert!(
        validator_service
            .handle_capability_notification_v1(make_tonic_request_for_testing(request1))
            .await
            .is_err(),
        "Expected capability notification from unauthorized authority to be rejected"
    );

    // Test with authority_state's own keys - this should also be rejected
    // because the authority should not accept capability notifications from itself
    let authority_capabilities = AuthorityCapabilitiesV1::new(
        authority_state.name, // Use the authority's own name
        Chain::Mainnet,
        SupportedProtocolVersions::new_for_testing(1, 10),
        vec![],
    );

    // Sign with the authority_state's own key pair
    let authority_signature = AuthoritySignature::new_secure(
        &IntentMessage::new(
            Intent::iota_app(AuthorityCapabilities),
            &authority_capabilities,
        ),
        &authority_state.current_epoch_for_testing(),
        &*authority_state.secret,
    );

    let request2 = HandleCapabilityNotificationRequestV1 {
        message: SignedAuthorityCapabilitiesV1::new_from_data_and_sig(
            authority_capabilities,
            authority_signature,
        ),
    };

    // This should also be rejected - committee validators should not accept
    // capability notifications from themselves or other committee members
    assert!(
        validator_service
            .handle_capability_notification_v1(make_tonic_request_for_testing(request2))
            .await
            .is_err(),
        "Expected capability notification from authority itself to be rejected"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_handle_capability_notification_v1_feature_disabled() {
    telemetry_subscribers::init_for_testing();

    let (_sender, sender_key): (_, AuthorityKeyPair) = get_authority_key_pair();

    let mut protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
    protocol_config.set_select_committee_from_eligible_validators_for_testing(false);
    protocol_config.set_track_non_committee_eligible_validators_for_testing(false);
    protocol_config.set_select_committee_supporting_next_epoch_version(false);

    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config)
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let capabilities = AuthorityCapabilitiesV1::new(
        AuthorityName::new(sender_key.public().pubkey.to_bytes()),
        Chain::Mainnet,
        SupportedProtocolVersions::new_for_testing(1, 10),
        vec![],
    );

    let signature = AuthoritySignature::new_secure(
        &IntentMessage::new(Intent::iota_app(AuthorityCapabilities), &capabilities),
        &authority_state.current_epoch_for_testing(),
        &sender_key,
    );

    let request = HandleCapabilityNotificationRequestV1 {
        message: SignedAuthorityCapabilitiesV1::new_from_data_and_sig(capabilities, signature),
    };

    let result = validator_service
        .handle_capability_notification_v1(make_tonic_request_for_testing(request))
        .await;

    assert!(
        result.is_err(),
        "Expected capability notification to be rejected due to feature being disabled"
    );
    let err_kind = IotaError::from(result.unwrap_err());
    assert!(
        matches!(err_kind, IotaError::UnsupportedFeature { .. }),
        "Expected UnsupportedFeature error, but got {err_kind:?}",
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_get_checkpoint_happy_path() {
    telemetry_subscribers::init_for_testing();

    let authority_state = TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state,
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    // Request the genesis checkpoint (sequence 0, certified).
    let proto_request = GetCheckpointRequest {
        sequence_number: Some(0),
        request_content: true,
        certified: true,
    };

    let response = validator_service
        .get_checkpoint(make_tonic_request_for_testing(proto_request))
        .await
        .expect("get_checkpoint should succeed for genesis checkpoint");

    let proto_resp = response.into_inner();

    // The genesis checkpoint must be present.
    assert!(
        proto_resp.checkpoint.is_some(),
        "Expected checkpoint data in response"
    );

    // Verify the proto response can be converted back to the domain type.
    let native: CheckpointResponse = proto_resp
        .try_into()
        .expect("proto → native conversion should succeed");
    assert!(native.checkpoint.is_some());
    assert!(native.contents.is_some());
}

async fn build_shared_object_transaction(
    state: &AuthorityState,
    sender: Address,
    sender_key: &AccountPrivateKey,
    gas_object_id: ObjectId,
    pkg_ref: iota_sdk_types::ObjectReference,
) -> TransactionEnvelope {
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let gas = state.get_object(&gas_object_id).unwrap();
    let tx = Transaction::new_move_call(
        sender,
        pkg_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("use_clock"),
        vec![],
        gas.object_ref(),
        vec![CallArg::CLOCK_IMMUTABLE],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();
    to_sender_signed_transaction(tx, sender_key)
}

// ── ValidatorV2 submit_tx (streaming) tests ──────────────────────────────────

/// Helper: convert a `Vec<TransactionEnvelope>` into the proto
/// `SubmitTxRequest` and wrap it in a tonic request.
fn make_v2_submit_request(
    transactions: Vec<TransactionEnvelope>,
) -> tonic::Request<SubmitTxRequest> {
    let proto: SubmitTxRequest = transactions.try_into().expect("BCS serialization failed");
    make_tonic_request_for_testing(proto)
}

/// Result from collecting a V2 stream item: either a successfully decoded
/// status or a raw `tonic::Status` error.
enum V2StreamItem {
    Ok(TransactionDigest, TxStatusUpdate),
    Err(tonic::Status),
}

/// Collect all items from a V2 streaming response.
async fn collect_v2_stream_raw(
    response: tonic::Response<crate::authority_server::StreamResponse<iota_network::api::TxStatus>>,
) -> Vec<V2StreamItem> {
    use iota_network::api::status_detail::Kind;
    let mut stream = response.into_inner();
    let mut results = Vec::new();
    while let Some(item) = stream.next().await {
        match item {
            Err(status) => results.push(V2StreamItem::Err(status)),
            Ok(status) => {
                let digest: TransactionDigest = status
                    .tx_digest
                    .expect("tx_digest present")
                    .try_into()
                    .expect("digest conversion");
                let detail = status.status.expect("status present");
                let native_result = match detail.kind.expect("kind present") {
                    Kind::Submitted(_) => TxStatusUpdate::Submitted,
                    Kind::Executed(exec) => {
                        let effects_digest = bcs::from_bytes(&exec.effects_digest)
                            .expect("effects_digest deserialization");
                        let details = exec
                            .details
                            .map(|d| bcs::from_bytes(&d).expect("details deserialization"))
                            .map(Box::new);
                        TxStatusUpdate::Executed {
                            effects_digest,
                            details,
                        }
                    }
                    Kind::Rejected(rej) => {
                        let error: IotaError =
                            bcs::from_bytes(&rej.error).expect("error deserialization");
                        TxStatusUpdate::Rejected { error }
                    }
                    Kind::Expired(exp) => TxStatusUpdate::Expired { epoch: exp.epoch },
                    Kind::TimedOut(_) => TxStatusUpdate::TimedOut,
                };
                results.push(V2StreamItem::Ok(digest, native_result));
            }
        }
    }
    results
}

/// Convenience wrapper: collect all items and panic on stream-level errors.
async fn collect_v2_stream(
    response: tonic::Response<crate::authority_server::StreamResponse<iota_network::api::TxStatus>>,
) -> Vec<(TransactionDigest, TxStatusUpdate)> {
    collect_v2_stream_raw(response)
        .await
        .into_iter()
        .map(|item| match item {
            V2StreamItem::Ok(digest, result) => (digest, result),
            V2StreamItem::Err(status) => panic!("unexpected stream error: {status}"),
        })
        .collect()
}

/// Builds a P-COOL-enabled validator service backed by a single owned object
/// and a gas coin, plus a signed transfer transaction spending them.
async fn setup_v2_transfer_tx() -> (
    Arc<ValidatorService>,
    TransactionEnvelope,
    TransactionDigest,
) {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();

    let tx = Transaction::new_transfer(
        dbg_addr(2),
        object.object_ref(),
        sender,
        gas.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);
    let expected_digest = *tx.digest();

    (validator_service, tx, expected_digest)
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_success() {
    let (validator_service, tx, expected_digest) = setup_v2_transfer_tx().await;

    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await
        .expect("submit_tx should succeed");

    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    let (digest, result) = &results[0];
    assert_eq!(*digest, expected_digest);
    assert!(
        matches!(result, TxStatusUpdate::Submitted),
        "Expected Submitted, got {result:?}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_resubmission_suppressed() {
    let (validator_service, tx, expected_digest) = setup_v2_transfer_tx().await;

    // First submission goes through.
    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx.clone()]))
        .await
        .expect("submit_tx stream should open successfully");
    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    assert!(
        matches!(results[0].1, TxStatusUpdate::Submitted),
        "Expected Submitted, got {:?}",
        results[0].1
    );

    // Resubmitting the same digest while it is still in flight (soft locks
    // held, not yet processed by consensus) must be suppressed.
    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await
        .expect("submit_tx stream should open successfully");
    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    match &results[0].1 {
        TxStatusUpdate::Rejected { error } => {
            assert!(
                matches!(
                    error,
                    IotaError::RecentlyResubmitted { digest } if *digest == expected_digest
                ),
                "Expected RecentlyResubmitted, got {error:?}"
            );
        }
        other => panic!("Expected Rejected, got {other:?}"),
    }
}

/// P-COOL counterpart of `test_authority_txn_signing_pushback`: with the
/// consensus queue at its limit, `submit_tx` rejects the transaction without
/// taking soft locks, also when it is already in flight. With validator
/// attestation, the validator's own execution overload rejects it the same
/// way.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_pushback_when_consensus_queue_is_full() {
    let (validator_service, tx, expected_digest) = setup_v2_transfer_tx().await;
    let consensus_adapter = &validator_service.consensus_adapter;
    let soft_locks = &validator_service.soft_locks;
    let rejected_during_overload = || {
        validator_service
            .metrics
            .num_rejected_tx_during_overload
            .with_label_values(&["TooManyTransactionsPendingConsensus"])
            .get()
    };
    let submit = || async {
        let response = validator_service
            .submit_tx(make_v2_submit_request(vec![tx.clone()]))
            .await
            .expect("submit_tx stream should open successfully");
        let mut results = collect_v2_stream(response).await;
        assert_eq!(results.len(), 1);
        let (digest, update) = results.pop().unwrap();
        assert_eq!(digest, expected_digest);
        update
    };
    let fill_consensus_queue = || {
        consensus_adapter.set_num_inflight_transactions_for_testing(
            consensus_adapter.max_pending_transactions() as u64,
        )
    };

    fill_consensus_queue();
    let update = submit().await;
    assert!(
        matches!(
            update,
            TxStatusUpdate::Rejected {
                error: IotaError::TooManyTransactionsPendingConsensus
            }
        ),
        "Expected TooManyTransactionsPendingConsensus, got {update:?}"
    );
    assert_eq!(rejected_during_overload(), 1);
    assert!(!soft_locks.check_in_flight(&expected_digest));
    assert_eq!(soft_locks.lock_count(), 0);

    consensus_adapter.set_num_inflight_transactions_for_testing(0);
    validator_service.state.overload_info.set_overload(100);
    let update = submit().await;
    assert!(
        matches!(
            update,
            TxStatusUpdate::Rejected {
                error: IotaError::ValidatorOverloadedRetryAfter { .. }
            }
        ),
        "Expected ValidatorOverloadedRetryAfter, got {update:?}"
    );
    assert_eq!(
        validator_service
            .state
            .metrics
            .transaction_overload_sources
            .with_label_values(&["execution_queue"])
            .get(),
        1
    );
    assert_eq!(soft_locks.lock_count(), 0);

    validator_service.state.overload_info.clear_overload();
    let update = submit().await;
    assert!(
        matches!(update, TxStatusUpdate::Submitted),
        "Expected Submitted, got {update:?}"
    );
    assert!(soft_locks.check_in_flight(&expected_digest));

    fill_consensus_queue();
    let update = submit().await;
    assert!(
        matches!(
            update,
            TxStatusUpdate::Rejected {
                error: IotaError::TooManyTransactionsPendingConsensus
            }
        ),
        "Expected TooManyTransactionsPendingConsensus, got {update:?}"
    );
    assert_eq!(rejected_during_overload(), 2);
    assert!(soft_locks.check_in_flight(&expected_digest));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_invalid_signature() {
    telemetry_subscribers::init_for_testing();

    let sender = Address::random();
    let wrong_key = AccountPrivateKey::random();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();
    let recipient = dbg_addr(2);

    let tx = Transaction::new_transfer(
        recipient,
        object.object_ref(),
        sender,
        gas.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &wrong_key);

    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await
        .expect("submit_tx stream should open successfully");

    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    match &results[0].1 {
        TxStatusUpdate::Rejected { error } => {
            let msg = format!("{error:?}").to_lowercase();
            assert!(
                msg.contains("signature"),
                "Error should mention signature, got: {msg}",
            );
        }
        other => panic!("Expected Rejected, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_feature_flag_disabled() {
    telemetry_subscribers::init_for_testing();

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_pcool_flow_for_testing(false);
        config
    });

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();
    let recipient = dbg_addr(2);

    let tx = Transaction::new_transfer(
        recipient,
        object.object_ref(),
        sender,
        gas.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);

    let result = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await;

    match result {
        Err(err) => assert!(
            err.message()
                .contains("P-COOL flow is not enabled in this protocol version"),
        ),
        Ok(_) => panic!("Expected error when P-COOL is disabled"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_already_executed() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();

    let tx = Transaction::new_transfer(
        dbg_addr(2),
        object.object_ref(),
        sender,
        gas.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);

    // Execute the transaction first.
    let cert = init_certified_transaction(tx.clone(), &authority_state);
    let (effects, _) = authority_state.execute_for_test(&cert, ExecutionEnv::new());

    // Re-submit via V2 streaming endpoint.
    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await
        .expect("submit_tx should succeed");

    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    match &results[0].1 {
        TxStatusUpdate::Executed { effects_digest, .. } => {
            assert_eq!(effects_digest, effects.digest());
        }
        other => panic!("Expected Executed, got {other:?}"),
    }
}

// Test that the already-executed fast path refuses to report effects that
// contradict effects the validator previously signed for the same
// transaction.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_refuses_contradicting_previously_signed() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();

    let tx = Transaction::new_transfer(
        dbg_addr(2),
        object.object_ref(),
        sender,
        gas.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);
    let tx_digest = *tx.digest();

    let epoch_store = authority_state.epoch_store_for_testing();
    let executable = VerifiedExecutableTransaction::new_from_checkpoint(
        VerifiedTransaction::new_unchecked(tx.clone()),
        epoch_store.epoch(),
        1,
    );
    epoch_store.assign_to_a_new_commit_for_testing(&[executable.key()]);
    let (effects, execution_error) = authority_state
        .try_execute_immediately(&executable, ExecutionEnv::new(), &epoch_store)
        .unwrap();
    assert!(execution_error.is_none());

    // Record a signed digest that differs from the executed effects,
    // simulating divergent re-execution after the effects were signed.
    let previously_signed_digest = TransactionEffectsDigest::random();
    assert_ne!(previously_signed_digest, effects.digest());
    let signature = AuthoritySignInfo::new(
        epoch_store.epoch(),
        &effects,
        Intent::iota_app(IntentScope::TransactionEffects),
        authority_state.name,
        &*authority_state.secret,
    );
    epoch_store
        .insert_effects_digest_and_signature(&tx_digest, &previously_signed_digest, &signature)
        .unwrap();

    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await
        .expect("submit_tx should succeed");

    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    match &results[0].1 {
        TxStatusUpdate::Rejected { error } => {
            assert!(
                matches!(
                    error,
                    IotaError::GenericAuthority { error }
                        if error.contains("differs from previously signed effects digest")
                ),
                "Expected equivocation refusal, got {error:?}"
            );
        }
        other => panic!("Expected Rejected, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_multiple_transactions() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_id1 = ObjectId::random();
    let gas_id2 = ObjectId::random();

    let (authority_state, pkg_ref) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_id1), (sender, gas_id2)]).await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let tx1 =
        build_shared_object_transaction(&authority_state, sender, &sender_key, gas_id1, pkg_ref)
            .await;
    let tx2 =
        build_shared_object_transaction(&authority_state, sender, &sender_key, gas_id2, pkg_ref)
            .await;

    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx1, tx2]))
        .await
        .expect("submit_tx should succeed");

    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 2, "Expected one result per transaction");
    for (i, (_digest, result)) in results.iter().enumerate() {
        assert!(
            matches!(result, TxStatusUpdate::Submitted),
            "Expected Submitted for tx {i}, got {result:?}"
        );
    }
}

/// V2 mirror of `test_submit_transaction_invalid_transaction`: a PTB with an
/// empty `SplitCoins` args list is structurally invalid and fails
/// `validity_check`, producing a `Rejected` stream item.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_invalid_transaction() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[Object::with_id_owner_for_testing(gas_id, sender)])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();

    let pt = ProgrammableTransaction {
        inputs: vec![],
        commands: vec![Command::SplitCoins(SplitCoins {
            coin: Argument::Gas,
            amounts: vec![], // empty — invalid
        })],
    };
    let tx = Transaction::new_programmable(
        sender,
        vec![gas.object_ref()],
        pt,
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);

    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await
        .expect("stream should open successfully");

    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    assert!(
        matches!(&results[0].1, TxStatusUpdate::Rejected { .. }),
        "Expected Rejected for invalid transaction, got {:?}",
        results[0].1
    );
}

/// V2 mirror of `test_submit_transaction_gas_object_validation`: a transaction
/// referencing a non-existent gas object fails during validation checks.
/// In V2, per-transaction errors from `handle_transaction_validation_checks`
/// are surfaced as `TxStatusUpdate::Rejected` stream items.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_gas_object_validation() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[Object::with_id_owner_for_testing(object_id, sender)])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();

    let tx = Transaction::new_transfer(
        dbg_addr(2),
        object.object_ref(),
        sender,
        random_object_ref(), // non-existent gas object
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);

    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await
        .expect("stream should open successfully");

    // Per-transaction validation errors are surfaced as `Rejected` stream items.
    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    assert!(
        matches!(&results[0].1, TxStatusUpdate::Rejected { .. }),
        "Expected Rejected for non-existent gas object, got {:?}",
        results[0].1
    );
}

/// V2 mirror of `test_submit_transactions_different_gas_prices_accepted`:
/// transactions with different gas prices are processed independently in
/// P-COOL mode.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_different_gas_prices_accepted() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_id1 = ObjectId::random();
    let gas_id2 = ObjectId::random();

    let (authority_state, pkg_ref) =
        init_state_with_ids_and_object_basics(vec![(sender, gas_id1), (sender, gas_id2)]).await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let gas1 = authority_state.get_object(&gas_id1).unwrap();
    let gas2 = authority_state.get_object(&gas_id2).unwrap();

    let tx1 = Transaction::new_move_call(
        sender,
        pkg_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("use_clock"),
        vec![],
        gas1.object_ref(),
        vec![CallArg::CLOCK_IMMUTABLE],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp, // base price
    )
    .unwrap();
    let tx1 = to_sender_signed_transaction(tx1, &sender_key);

    let tx2 = Transaction::new_move_call(
        sender,
        pkg_ref.object_id,
        Identifier::from_static("object_basics"),
        Identifier::from_static("use_clock"),
        vec![],
        gas2.object_ref(),
        vec![CallArg::CLOCK_IMMUTABLE],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp * 2,
        rgp * 2, // different price
    )
    .unwrap();
    let tx2 = to_sender_signed_transaction(tx2, &sender_key);

    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx1, tx2]))
        .await
        .expect("submit_tx should succeed");

    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 2, "Expected one result per transaction");
    for (i, (_digest, result)) in results.iter().enumerate() {
        assert!(
            matches!(result, TxStatusUpdate::Submitted),
            "Expected Submitted for tx {i}, got {result:?}"
        );
    }
}

/// V2 mirror of `test_submit_oversized_transaction`: a transaction exceeding
/// `max_tx_size_bytes` (128 KiB) is rejected by `validity_check`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_oversized_transaction() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[Object::with_id_owner_for_testing(gas_id, sender)])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();

    // Build a PTB whose inputs alone total ~140 KiB > max_tx_size_bytes (128 KiB).
    let inputs: Vec<_> = (0u8..10)
        .map(|i| CallArg::Pure(vec![i; 14 * 1024]))
        .collect();
    let pt = ProgrammableTransaction {
        inputs,
        commands: vec![],
    };
    let tx = Transaction::new_programmable(
        sender,
        vec![gas.object_ref()],
        pt,
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);

    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await
        .expect("stream should open successfully");

    let results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    assert!(
        matches!(&results[0].1, TxStatusUpdate::Rejected { .. }),
        "Expected Rejected for oversized transaction, got {:?}",
        results[0].1
    );
}

// ── ValidatorV2 get_tx_status (streaming) tests ──────────────────────────────

/// Helper: build a proto `GetTxStatusRequest` from digest/include_details
/// pairs.
fn make_v2_get_tx_status_request(
    queries: Vec<(TransactionDigest, bool)>,
) -> tonic::Request<GetTxStatusRequest> {
    let proto = GetTxStatusRequest {
        queries: queries
            .into_iter()
            .map(|(digest, include_details)| {
                let tx_digest: iota_network::api::TxDigest = digest.try_into().unwrap();
                TxStatusQuery {
                    tx_digest: Some(tx_digest),
                    include_details,
                }
            })
            .collect(),
    };
    make_tonic_request_for_testing(proto)
}

/// Collect all items from a get_tx_status streaming response into
/// `(TransactionDigest, TxStatusUpdate)` pairs.
async fn collect_v2_status_stream(
    response: tonic::Response<crate::authority_server::StreamResponse<iota_network::api::TxStatus>>,
) -> Vec<(TransactionDigest, TxStatusUpdate)> {
    use iota_network::api::status_detail::Kind;
    let mut stream = response.into_inner();
    let mut results = Vec::new();
    while let Some(item) = stream.next().await {
        let status = item.expect("stream item should be Ok");
        let digest: TransactionDigest = status
            .tx_digest
            .expect("tx_digest present")
            .try_into()
            .expect("digest conversion");
        let detail = status.status.expect("status present");
        let update = match detail.kind.expect("kind present") {
            Kind::Submitted(_) => TxStatusUpdate::Submitted,
            Kind::Executed(exec) => {
                let effects_digest =
                    bcs::from_bytes(&exec.effects_digest).expect("effects_digest deserialization");
                let details = exec
                    .details
                    .map(|d| Box::new(bcs::from_bytes(&d).expect("details deserialization")));
                TxStatusUpdate::Executed {
                    effects_digest,
                    details,
                }
            }
            Kind::Rejected(rej) => {
                let error = bcs::from_bytes(&rej.error).expect("error deserialization");
                TxStatusUpdate::Rejected { error }
            }
            Kind::Expired(exp) => TxStatusUpdate::Expired { epoch: exp.epoch },
            Kind::TimedOut(_) => TxStatusUpdate::TimedOut,
        };
        results.push((digest, update));
    }
    results
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_already_executed() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();

    let tx = Transaction::new_transfer(
        dbg_addr(2),
        object.object_ref(),
        sender,
        gas.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);
    let tx_digest = *tx.digest();

    // Execute the transaction first.
    let cert = init_certified_transaction(tx, &authority_state);
    let (effects, _) = authority_state.execute_for_test(&cert, ExecutionEnv::new());

    // Query status — should return Executed immediately.
    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(tx_digest, false)]))
        .await
        .expect("get_tx_status should succeed");

    let results = collect_v2_status_stream(response).await;
    assert_eq!(results.len(), 1);
    let (digest, update) = &results[0];
    assert_eq!(*digest, tx_digest);
    match update {
        TxStatusUpdate::Executed {
            effects_digest,
            details,
        } => {
            assert_eq!(effects_digest, effects.digest());
            assert!(
                details.is_none(),
                "details should be None when not requested"
            );
        }
        other => panic!("Expected Executed, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_already_executed_with_details() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();

    let tx = Transaction::new_transfer(
        dbg_addr(2),
        object.object_ref(),
        sender,
        gas.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);
    let tx_digest = *tx.digest();

    // Execute first.
    let cert = init_certified_transaction(tx, &authority_state);
    authority_state.execute_for_test(&cert, ExecutionEnv::new());

    // Query with include_details = true.
    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(tx_digest, true)]))
        .await
        .expect("get_tx_status should succeed");

    let results = collect_v2_status_stream(response).await;
    assert_eq!(results.len(), 1);
    match &results[0].1 {
        TxStatusUpdate::Executed { details, .. } => {
            assert!(
                details.is_some(),
                "details should be present when requested"
            );
        }
        other => panic!("Expected Executed, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_refuses_contradicting_previously_signed() {
    // If the validator has signed effects for a transaction, get_tx_status
    // must never acknowledge a different effects digest for it, even though
    // the acknowledgment is unsigned. Simulates divergent re-execution by
    // recording a signed digest that differs from the executed effects.
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();

    let tx = Transaction::new_transfer(
        dbg_addr(2),
        object.object_ref(),
        sender,
        gas.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);
    let tx_digest = *tx.digest();

    let epoch_store = authority_state.epoch_store_for_testing();
    let executable = VerifiedExecutableTransaction::new_from_checkpoint(
        VerifiedTransaction::new_unchecked(tx),
        epoch_store.epoch(),
        1,
    );
    epoch_store.assign_to_a_new_commit_for_testing(&[executable.key()]);
    let (effects, execution_error) = authority_state
        .try_execute_immediately(&executable, ExecutionEnv::new(), &epoch_store)
        .unwrap();
    assert!(execution_error.is_none());

    let previously_signed_digest = TransactionEffectsDigest::random();
    assert_ne!(previously_signed_digest, effects.digest());
    let signature = AuthoritySignInfo::new(
        epoch_store.epoch(),
        &effects,
        Intent::iota_app(IntentScope::TransactionEffects),
        authority_state.name,
        &*authority_state.secret,
    );
    epoch_store
        .insert_effects_digest_and_signature(&tx_digest, &previously_signed_digest, &signature)
        .unwrap();

    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(tx_digest, true)]))
        .await
        .expect("get_tx_status should succeed");

    let results = collect_v2_status_stream(response).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, tx_digest);
    match &results[0].1 {
        TxStatusUpdate::Rejected { error } => {
            assert!(
                matches!(
                    error,
                    IotaError::GenericAuthority { error }
                        if error.contains("differs from previously signed effects digest")
                ),
                "Expected equivocation refusal, got {error:?}"
            );
        }
        other => panic!("Expected Rejected, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_allows_matching_previously_signed() {
    // A previously signed digest that matches the executed effects does not
    // block get_tx_status. The query is registered before execution so that
    // the wait path serves it, exercising the equivocation check there.
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();

    let tx = Transaction::new_transfer(
        dbg_addr(2),
        object.object_ref(),
        sender,
        gas.object_ref(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let tx = to_sender_signed_transaction(tx, &sender_key);
    let tx_digest = *tx.digest();

    // Register the query before execution so it is served by the wait path.
    // get_tx_status only spawns the query task; on this single-threaded
    // runtime it first runs when the test task yields. Blocking on the timer
    // below hands it the thread: it finds no executed effects yet and parks
    // on the executed-effects notification, committing it to the wait path
    // before the transaction executes. With paused time the sleep does not
    // delay the test; the clock only advances once the query task has parked.
    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(tx_digest, true)]))
        .await
        .expect("get_tx_status should succeed");
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;

    let epoch_store = authority_state.epoch_store_for_testing();
    let executable = VerifiedExecutableTransaction::new_from_checkpoint(
        VerifiedTransaction::new_unchecked(tx),
        epoch_store.epoch(),
        1,
    );
    epoch_store.assign_to_a_new_commit_for_testing(&[executable.key()]);
    let (effects, execution_error) = authority_state
        .try_execute_immediately(&executable, ExecutionEnv::new(), &epoch_store)
        .unwrap();
    assert!(execution_error.is_none());
    authority_state
        .sign_effects(effects.clone(), &epoch_store)
        .unwrap();

    let results = collect_v2_status_stream(response).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, tx_digest);
    match &results[0].1 {
        TxStatusUpdate::Executed { effects_digest, .. } => {
            assert_eq!(*effects_digest, effects.digest());
        }
        other => panic!("Expected Executed, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_multiple_queries() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id1 = ObjectId::random();
    let gas_id1 = ObjectId::random();
    let object_id2 = ObjectId::random();
    let gas_id2 = ObjectId::random();

    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id1, sender),
            Object::with_id_owner_for_testing(gas_id1, sender),
            Object::with_id_owner_for_testing(object_id2, sender),
            Object::with_id_owner_for_testing(gas_id2, sender),
        ])
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let obj1 = authority_state.get_object(&object_id1).unwrap();
    let gas1 = authority_state.get_object(&gas_id1).unwrap();
    let obj2 = authority_state.get_object(&object_id2).unwrap();
    let gas2 = authority_state.get_object(&gas_id2).unwrap();

    // Build and execute two transactions.
    let tx1 = to_sender_signed_transaction(
        Transaction::new_transfer(
            dbg_addr(2),
            obj1.object_ref(),
            sender,
            gas1.object_ref(),
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
            rgp,
        ),
        &sender_key,
    );
    let tx2 = to_sender_signed_transaction(
        Transaction::new_transfer(
            dbg_addr(3),
            obj2.object_ref(),
            sender,
            gas2.object_ref(),
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
            rgp,
        ),
        &sender_key,
    );
    let digest1 = *tx1.digest();
    let digest2 = *tx2.digest();

    let cert1 = init_certified_transaction(tx1, &authority_state);
    let cert2 = init_certified_transaction(tx2, &authority_state);
    authority_state.execute_for_test(&cert1, ExecutionEnv::new());
    authority_state.execute_for_test(&cert2, ExecutionEnv::new());

    // Query both with different include_details settings.
    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![
            (digest1, true),
            (digest2, false),
        ]))
        .await
        .expect("get_tx_status should succeed");

    let results = collect_v2_status_stream(response).await;
    assert_eq!(results.len(), 2);

    // Results may arrive in any order due to concurrent spawns.
    for (digest, update) in &results {
        match update {
            TxStatusUpdate::Executed { details, .. } => {
                if *digest == digest1 {
                    assert!(details.is_some(), "digest1 requested details");
                } else {
                    assert!(details.is_none(), "digest2 did not request details");
                }
            }
            other => panic!("Expected Executed, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_too_many_queries() {
    telemetry_subscribers::init_for_testing();

    let authority_state = TestAuthorityBuilder::new().build().await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state,
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    // Build 33 queries (exceeds MAX_QUERIES_PER_GET_TX_STATUS = 32).
    let queries: Vec<_> = (0..33)
        .map(|_| (TransactionDigest::random(), false))
        .collect();

    let result = validator_service
        .get_tx_status(make_v2_get_tx_status_request(queries))
        .await;

    match result {
        Err(status) => assert_eq!(status.code(), tonic::Code::InvalidArgument),
        Ok(_) => panic!("should reject oversized request"),
    }
}

const STATUS_CLIENT: [u8; 4] = [10, 0, 0, 1];
const OTHER_STATUS_CLIENT: [u8; 4] = [10, 0, 0, 2];

/// A `get_tx_status` request from `client` for `queries` transactions that
/// were never submitted.
fn make_v2_get_tx_status_request_from(
    client: [u8; 4],
    queries: usize,
) -> tonic::Request<GetTxStatusRequest> {
    make_v2_get_tx_status_request_for(
        client,
        (0..queries).map(|_| TransactionDigest::random()).collect(),
    )
}

/// A `get_tx_status` request from `client` for `digests`.
fn make_v2_get_tx_status_request_for(
    client: [u8; 4],
    digests: Vec<TransactionDigest>,
) -> tonic::Request<GetTxStatusRequest> {
    let mut request =
        make_v2_get_tx_status_request(digests.into_iter().map(|digest| (digest, false)).collect());
    request
        .extensions_mut()
        .insert(tonic::transport::server::TcpConnectInfo {
            local_addr: None,
            remote_addr: Some(SocketAddr::new(client.into(), 0)),
        });
    request
}

/// A `get_tx_status` request for `queries` transactions that were never
/// submitted, which a proxy at [`STATUS_CLIENT`] forwards for `forwarded_for`.
fn make_v2_get_tx_status_request_forwarded_for(
    forwarded_for: &'static str,
    queries: usize,
) -> tonic::Request<GetTxStatusRequest> {
    let mut request = make_v2_get_tx_status_request_from(STATUS_CLIENT, queries);
    request.metadata_mut().insert(
        "x-forwarded-for",
        tonic::metadata::MetadataValue::from_static(forwarded_for),
    );
    request
}

/// A validator service with the limits of `overload_config` that identifies a
/// client by the address its request arrives from.
async fn validator_service_with_overload_config(
    overload_config: AuthorityOverloadConfig,
) -> (ValidatorService, Arc<ValidatorServiceMetrics>) {
    let authority_state = TestAuthorityBuilder::new()
        .with_authority_overload_config(overload_config)
        .build()
        .await;
    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));
    let metrics = Arc::new(ValidatorServiceMetrics::new_for_tests());
    let service = ValidatorService {
        client_id_source: Some(ClientIdSource::SocketAddr),
        ..ValidatorService::new_for_tests(authority_state, consensus_adapter, metrics.clone())
    };
    (service, metrics)
}

/// A client at its limit of status queries is refused while another client
/// is served, and is served again once its queries have their status.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn v2_get_tx_status_refuses_a_client_at_its_query_limit() {
    telemetry_subscribers::init_for_testing();

    let (service, metrics) = validator_service_with_overload_config(AuthorityOverloadConfig {
        max_pending_tx_status_queries_per_client: Setting::Value(NonZeroUsize::new(2).unwrap()),
        ..Default::default()
    })
    .await;

    let held = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 2))
        .await
        .expect("two queries are within the limit");

    let refused = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 1))
        .await
        .err()
        .expect("a third query exceeds the limit");
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
    assert_eq!(
        metrics
            .num_rejected_tx_status_requests
            .with_label_values(&["per_client"])
            .get(),
        1
    );

    let _other = service
        .get_tx_status(make_v2_get_tx_status_request_from(OTHER_STATUS_CLIENT, 2))
        .await
        .expect("another client has its own limit");

    // With paused time, the queries time out at once.
    assert_eq!(collect_v2_status_stream(held).await.len(), 2);
    let _again = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 2))
        .await
        .expect("the answered queries no longer count");
}

/// Queries beyond the limit on all clients together are refused, whichever
/// client sends them.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn v2_get_tx_status_refuses_queries_over_the_total_limit() {
    telemetry_subscribers::init_for_testing();

    let (service, metrics) = validator_service_with_overload_config(AuthorityOverloadConfig {
        max_pending_tx_status_queries: Setting::Value(NonZeroUsize::new(3).unwrap()),
        ..Default::default()
    })
    .await;

    let _held = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 2))
        .await
        .expect("two queries are within the limit");

    let refused = service
        .get_tx_status(make_v2_get_tx_status_request_from(OTHER_STATUS_CLIENT, 2))
        .await
        .err()
        .expect("four queries exceed the limit");
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
    assert_eq!(
        metrics
            .num_rejected_tx_status_requests
            .with_label_values(&["total"])
            .get(),
        1
    );

    let _third = service
        .get_tx_status(make_v2_get_tx_status_request_from(OTHER_STATUS_CLIENT, 1))
        .await
        .expect("a third query is within the limit");
}

/// A node without traffic control names no client for a request. The limit
/// per client then applies to the address the request arrives from.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn v2_get_tx_status_limits_a_client_that_traffic_control_does_not_name() {
    telemetry_subscribers::init_for_testing();

    let (service, metrics) = validator_service_with_overload_config(AuthorityOverloadConfig {
        max_pending_tx_status_queries_per_client: Setting::Value(NonZeroUsize::new(2).unwrap()),
        ..Default::default()
    })
    .await;
    let service = ValidatorService {
        client_id_source: None,
        ..service
    };

    let _held = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 2))
        .await
        .expect("two queries are within the limit");

    let refused = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 1))
        .await
        .err()
        .expect("a third query exceeds the limit");
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
    assert_eq!(
        metrics
            .num_rejected_tx_status_requests
            .with_label_values(&["per_client"])
            .get(),
        1
    );

    let _other = service
        .get_tx_status(make_v2_get_tx_status_request_from(OTHER_STATUS_CLIENT, 2))
        .await
        .expect("another client has its own limit");
}

/// With the client taken from the forwarded-for header, two clients behind
/// one proxy have a limit each.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn v2_get_tx_status_limits_each_forwarded_client_on_its_own() {
    telemetry_subscribers::init_for_testing();

    let (service, _) = validator_service_with_overload_config(AuthorityOverloadConfig {
        max_pending_tx_status_queries_per_client: Setting::Value(NonZeroUsize::new(2).unwrap()),
        ..Default::default()
    })
    .await;
    let service = ValidatorService {
        client_id_source: Some(ClientIdSource::XForwardedFor(1)),
        ..service
    };

    let _held = service
        .get_tx_status(make_v2_get_tx_status_request_forwarded_for("10.1.0.1", 2))
        .await
        .expect("two queries are within the limit");

    let refused = service
        .get_tx_status(make_v2_get_tx_status_request_forwarded_for("10.1.0.1", 1))
        .await
        .err()
        .expect("a third query exceeds the limit");
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);

    let _other = service
        .get_tx_status(make_v2_get_tx_status_request_forwarded_for("10.1.0.2", 2))
        .await
        .expect("another forwarded client has its own limit");
}

/// A query stops counting as soon as it has its status, while another query
/// of the same request still waits.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn v2_get_tx_status_stops_counting_a_query_once_it_has_its_status() {
    telemetry_subscribers::init_for_testing();

    let (service, _) = validator_service_with_overload_config(AuthorityOverloadConfig {
        max_pending_tx_status_queries_per_client: Setting::Value(NonZeroUsize::new(2).unwrap()),
        ..Default::default()
    })
    .await;

    // A dropped transaction gives its query a status at once.
    let dropped_digest = TransactionDigest::random();
    service
        .validator_state()
        .load_epoch_store_one_call_per_task()
        .insert_dropped_digests_for_testing(&[(dropped_digest, IotaError::TransactionExpired)]);

    let _held = service
        .get_tx_status(make_v2_get_tx_status_request_for(
            STATUS_CLIENT,
            vec![dropped_digest, TransactionDigest::random()],
        ))
        .await
        .expect("two queries are within the limit");
    // Lets the query of the dropped transaction end.
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;

    let _one = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 1))
        .await
        .expect("the answered query no longer counts");
    let refused = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 1))
        .await
        .err()
        .expect("the waiting query still counts");
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
}

/// A request refused for having too many queries does not count toward the
/// limit of its client.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn v2_get_tx_status_does_not_count_a_request_with_too_many_queries() {
    telemetry_subscribers::init_for_testing();

    let (service, _) = validator_service_with_overload_config(AuthorityOverloadConfig {
        max_pending_tx_status_queries_per_client: Setting::Value(NonZeroUsize::new(64).unwrap()),
        ..Default::default()
    })
    .await;

    let refused = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 33))
        .await
        .err()
        .expect("33 queries exceed the limit of one request");
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);

    let _first = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 32))
        .await
        .expect("32 queries are within the limit");
    let _second = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 32))
        .await
        .expect("64 queries are within the limit");
}

/// The queries of a response stream the client dropped stop counting toward
/// its limit.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn v2_get_tx_status_stops_counting_the_queries_of_a_dropped_stream() {
    telemetry_subscribers::init_for_testing();

    let (service, _) = validator_service_with_overload_config(AuthorityOverloadConfig {
        max_pending_tx_status_queries_per_client: Setting::Value(NonZeroUsize::new(2).unwrap()),
        ..Default::default()
    })
    .await;

    let held = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 2))
        .await
        .expect("two queries are within the limit");
    drop(held);
    // Lets the query tasks see that their stream is gone.
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;

    let _again = service
        .get_tx_status(make_v2_get_tx_status_request_from(STATUS_CLIENT, 2))
        .await
        .expect("the dropped queries no longer count");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_empty_queries_ping() {
    telemetry_subscribers::init_for_testing();

    let authority_state = TestAuthorityBuilder::new().build().await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state,
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![]))
        .await
        .expect("empty request should succeed (ping)");

    let results = collect_v2_status_stream(response).await;
    assert!(results.is_empty(), "ping should return empty stream");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_dropped_digest_rejected() {
    telemetry_subscribers::init_for_testing();

    let authority_state = TestAuthorityBuilder::new().build().await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let dropped_digest = TransactionDigest::random();
    let dropped_error = IotaError::TransactionExpired;

    // Simulate white-flag dropping the transaction.
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    epoch_store.insert_dropped_digests_for_testing(&[(dropped_digest, dropped_error.clone())]);

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state,
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(dropped_digest, false)]))
        .await
        .expect("get_tx_status should succeed");

    let results = collect_v2_status_stream(response).await;
    assert_eq!(results.len(), 1);
    let (digest, update) = &results[0];
    assert_eq!(*digest, dropped_digest);
    assert!(
        matches!(update, TxStatusUpdate::Rejected { .. }),
        "Expected Rejected for dropped digest, got {update:?}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_unknown_digest_times_out() {
    telemetry_subscribers::init_for_testing();

    let authority_state = TestAuthorityBuilder::new().build().await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state,
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let unknown_digest = TransactionDigest::random();

    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(unknown_digest, false)]))
        .await
        .expect("get_tx_status should succeed");

    // With paused time, the 30s timeout fires immediately.
    let results = collect_v2_status_stream(response).await;
    assert_eq!(results.len(), 1);
    let (digest, update) = &results[0];
    assert_eq!(*digest, unknown_digest);
    assert!(
        matches!(update, TxStatusUpdate::TimedOut),
        "Expected TimedOut for unknown digest, got {update:?}"
    );
}

/// `TimedOut` is not final: the same digest answers `Executed` once the
/// transaction executed.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_executed_after_a_timed_out_query() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();
    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sender),
        ])
        .build()
        .await;
    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));
    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas = authority_state.get_object(&gas_id).unwrap();
    let tx = to_sender_signed_transaction(
        Transaction::new_transfer(
            dbg_addr(2),
            object.object_ref(),
            sender,
            gas.object_ref(),
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
            rgp,
        ),
        &sender_key,
    );
    let tx_digest = *tx.digest();

    // With paused time, the 30s timeout fires immediately.
    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(tx_digest, false)]))
        .await
        .expect("get_tx_status should succeed");
    let results = collect_v2_status_stream(response).await;
    assert!(
        matches!(results.as_slice(), [(digest, TxStatusUpdate::TimedOut)] if *digest == tx_digest),
        "Expected TimedOut before execution, got {results:?}"
    );

    let cert = init_certified_transaction(tx, &authority_state);
    let (effects, _) = authority_state.execute_for_test(&cert, ExecutionEnv::new());

    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(tx_digest, false)]))
        .await
        .expect("get_tx_status should succeed");
    let results = collect_v2_status_stream(response).await;
    assert!(
        matches!(
            results.as_slice(),
            [(digest, TxStatusUpdate::Executed { effects_digest, .. })]
                if *digest == tx_digest && effects_digest == effects.digest()
        ),
        "Expected Executed after execution, got {results:?}"
    );
}

/// The epoch ending before the transaction is executed or dropped is the
/// only answer that says `Expired`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_get_tx_status_expires_when_the_epoch_ends() {
    telemetry_subscribers::init_for_testing();

    let authority_state = TestAuthorityBuilder::new().build().await;
    let epoch_store = authority_state.epoch_store_for_testing();
    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));
    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state,
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let unknown_digest = TransactionDigest::random();
    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(unknown_digest, false)]))
        .await
        .expect("get_tx_status should succeed");
    // Let the handler start its wait before the epoch ends.
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    assert_eq!(epoch_store.pending_dropped_digest_requests_for_testing(), 1);
    epoch_store.epoch_terminated().await;

    let results = collect_v2_status_stream(response).await;
    assert_eq!(results.len(), 1);
    let (digest, update) = &results[0];
    assert_eq!(*digest, unknown_digest);
    assert!(
        matches!(update, TxStatusUpdate::Expired { epoch } if *epoch == epoch_store.epoch()),
        "Expected Expired for the ended epoch, got {update:?}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn v2_get_tx_status_stops_waiting_when_stream_is_dropped() {
    telemetry_subscribers::init_for_testing();

    let authority_state = TestAuthorityBuilder::new().build().await;
    let epoch_store = authority_state.epoch_store_for_testing();
    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));
    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state,
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let response = validator_service
        .get_tx_status(make_v2_get_tx_status_request(vec![(
            TransactionDigest::random(),
            false,
        )]))
        .await
        .expect("get_tx_status should succeed");

    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    assert_eq!(epoch_store.pending_dropped_digest_requests_for_testing(), 1);

    drop(response);
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    assert_eq!(epoch_store.pending_dropped_digest_requests_for_testing(), 0);
}

// ── ValidatorV2 notify_capabilities tests
// ─────────────────────────────────────

/// Helper: build a proto `NotifyCapabilitiesRequest` from a domain request.
fn make_v2_notify_capabilities_request(
    domain: HandleCapabilityNotificationRequestV1,
) -> tonic::Request<NotifyCapabilitiesRequest> {
    let proto: NotifyCapabilitiesRequest = domain.try_into().unwrap();
    make_tonic_request_for_testing(proto)
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_notify_capabilities_reject_unauthorized() {
    telemetry_subscribers::init_for_testing();

    let (_sender, sender_key): (_, AuthorityKeyPair) = get_authority_key_pair();

    let mut protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
    protocol_config.set_select_committee_from_eligible_validators_for_testing(true);
    protocol_config.set_track_non_committee_eligible_validators_for_testing(true);
    protocol_config.set_select_committee_supporting_next_epoch_version(true);

    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config)
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    // Request from an unknown authority — should be rejected.
    let capabilities = AuthorityCapabilitiesV1::new(
        AuthorityName::new(sender_key.public().pubkey.to_bytes()),
        Chain::Mainnet,
        SupportedProtocolVersions::new_for_testing(1, 10),
        vec![],
    );
    let signature = AuthoritySignature::new_secure(
        &IntentMessage::new(Intent::iota_app(AuthorityCapabilities), &capabilities),
        &authority_state.current_epoch_for_testing(),
        &sender_key,
    );
    let request1 = HandleCapabilityNotificationRequestV1 {
        message: SignedAuthorityCapabilitiesV1::new_from_data_and_sig(capabilities, signature),
    };

    assert!(
        validator_service
            .notify_capabilities(make_v2_notify_capabilities_request(request1))
            .await
            .is_err(),
        "Expected capability notification from unauthorized authority to be rejected"
    );

    // Request from the committee member itself — also rejected.
    let authority_capabilities = AuthorityCapabilitiesV1::new(
        authority_state.name,
        Chain::Mainnet,
        SupportedProtocolVersions::new_for_testing(1, 10),
        vec![],
    );
    let authority_signature = AuthoritySignature::new_secure(
        &IntentMessage::new(
            Intent::iota_app(AuthorityCapabilities),
            &authority_capabilities,
        ),
        &authority_state.current_epoch_for_testing(),
        &*authority_state.secret,
    );
    let request2 = HandleCapabilityNotificationRequestV1 {
        message: SignedAuthorityCapabilitiesV1::new_from_data_and_sig(
            authority_capabilities,
            authority_signature,
        ),
    };

    assert!(
        validator_service
            .notify_capabilities(make_v2_notify_capabilities_request(request2))
            .await
            .is_err(),
        "Expected capability notification from committee member to be rejected"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_notify_capabilities_feature_disabled() {
    telemetry_subscribers::init_for_testing();

    let (_sender, sender_key): (_, AuthorityKeyPair) = get_authority_key_pair();

    let mut protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
    protocol_config.set_select_committee_from_eligible_validators_for_testing(false);
    protocol_config.set_track_non_committee_eligible_validators_for_testing(false);
    protocol_config.set_select_committee_supporting_next_epoch_version(false);

    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config)
        .build()
        .await;

    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));

    let validator_service = Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ));

    let capabilities = AuthorityCapabilitiesV1::new(
        AuthorityName::new(sender_key.public().pubkey.to_bytes()),
        Chain::Mainnet,
        SupportedProtocolVersions::new_for_testing(1, 10),
        vec![],
    );
    let signature = AuthoritySignature::new_secure(
        &IntentMessage::new(Intent::iota_app(AuthorityCapabilities), &capabilities),
        &authority_state.current_epoch_for_testing(),
        &sender_key,
    );
    let request = HandleCapabilityNotificationRequestV1 {
        message: SignedAuthorityCapabilitiesV1::new_from_data_and_sig(capabilities, signature),
    };

    let result = validator_service
        .notify_capabilities(make_v2_notify_capabilities_request(request))
        .await;

    assert!(
        result.is_err(),
        "Expected capability notification to be rejected due to feature being disabled"
    );
    let err_kind = IotaError::from(result.unwrap_err());
    assert!(
        matches!(err_kind, IotaError::UnsupportedFeature { .. }),
        "Expected UnsupportedFeature error, but got {err_kind:?}",
    );
}

/// A validator outside the committee signs a capability notification larger
/// than consensus accepts and sends it to both capability notification
/// endpoints, more times than the receiving validator has submit permits. The
/// endpoints refuse every copy with the size limit, so none is stored or
/// handed to consensus, none takes a submit permit, and the receiving
/// validator's `EndOfPublish` still reaches consensus at once.
#[tokio::test]
async fn oversized_capability_notification_refused_without_holding_submit_permits() {
    use std::{
        sync::{
            Mutex as StdMutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use iota_config::node::ExpensiveSafetyCheckConfig;
    use iota_multiaddr::Multiaddr;
    use iota_types::{
        crypto::NetworkPrivateKey,
        error::IotaResult,
        iota_system_state::epoch_start_iota_system_state::{
            EpochStartSystemState, EpochStartSystemStateTrait, EpochStartValidatorInfoV1,
        },
        messages_checkpoint::CheckpointContentsExt,
        messages_consensus::ConsensusTransactionKey,
    };
    use starfish_core::ClientError;

    use crate::{
        authority::epoch_start_configuration::{EpochFlag, EpochStartConfiguration},
        consensus_adapter::{
            BlockStatusReceiver, ConnectionMonitorStatusForTests, ConsensusAdapterMetrics,
            ConsensusClient,
        },
        global_state_hasher::GlobalStateHasher,
        starfish_adapter::to_iota_error,
    };

    /// Stands in for Starfish: refuses a transaction larger than
    /// `max_transaction_size` once serialized, as the Starfish client reports
    /// it, and otherwise records it and reports it as sequenced.
    struct SizeCheckingClient {
        max_transaction_size: u64,
        accepted: Arc<StdMutex<Vec<ConsensusTransactionKey>>>,
        refused: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ConsensusClient for SizeCheckingClient {
        async fn submit(
            &self,
            transactions: &[ConsensusTransaction],
            _epoch_store: &Arc<AuthorityPerEpochStore>,
        ) -> IotaResult<BlockStatusReceiver> {
            for transaction in transactions {
                let size = bcs::serialized_size(transaction).unwrap() as u64;
                if size > self.max_transaction_size {
                    self.refused.fetch_add(1, Ordering::SeqCst);
                    return Err(to_iota_error(ClientError::OversizedTransaction(
                        size,
                        self.max_transaction_size,
                    )));
                }
            }
            self.accepted
                .lock()
                .unwrap()
                .extend(transactions.iter().map(|transaction| transaction.key()));

            Ok(crate::mock_consensus::with_block_status(
                starfish_core::BlockStatus::Sequenced(starfish_core::TransactionRef::default()),
            ))
        }
    }

    let state = TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    let genesis_store = state.epoch_store_for_testing().clone();
    // The genesis transaction is in the genesis checkpoint; record that, as
    // checkpoint execution does, so that epoch 0 can be closed.
    let checkpoint_store = state.get_checkpoint_store();
    let genesis_checkpoint = checkpoint_store
        .get_checkpoint_by_sequence_number(0)
        .unwrap()
        .unwrap();
    let genesis_contents = checkpoint_store
        .get_checkpoint_contents(&genesis_checkpoint.contents_digest)
        .unwrap()
        .unwrap();
    let genesis_digests: Vec<_> = genesis_contents
        .iter()
        .map(|digests| digests.transaction)
        .collect();
    genesis_store
        .handle_finalized_checkpoint(genesis_checkpoint.data(), &genesis_digests)
        .unwrap();
    assert!(
        genesis_store
            .protocol_config()
            .track_non_committee_eligible_validators()
    );

    // Epoch 1: the same committee, plus one active validator outside it.
    let start = genesis_store.epoch_start_state();
    let committee_validators = start.committee_validators().to_vec();
    let (sender_address, sender_key): (Address, AuthorityKeyPair) = get_authority_key_pair();
    let sender_network_key = NetworkPrivateKey::random();
    let mut active_validators = committee_validators.clone();
    active_validators.push(EpochStartValidatorInfoV1 {
        iota_address: sender_address,
        authority_pubkey: sender_key.public().clone(),
        network_pubkey: sender_network_key.public_key(),
        protocol_pubkey: sender_network_key.public_key(),
        iota_net_address: Multiaddr::empty(),
        p2p_address: Multiaddr::empty(),
        primary_address: Multiaddr::empty(),
        voting_power: 0,
        hostname: "non-committee".to_string(),
    });
    let epoch_1_start = EpochStartSystemState::new_v2(
        1,
        start.protocol_version().as_u64(),
        start.reference_gas_price(),
        false,
        start.epoch_start_timestamp_ms(),
        start.epoch_duration_ms(),
        committee_validators,
        active_validators,
    );
    let epoch_1_committee = epoch_1_start.get_iota_committee();
    let hasher = Arc::new(GlobalStateHasher::new_for_tests(
        state.get_global_state_hash_store().clone(),
    ));
    let epoch_store = state
        .reconfigure(
            &genesis_store,
            SupportedProtocolVersions::SYSTEM_DEFAULT,
            epoch_1_committee,
            EpochStartConfiguration::new(
                epoch_1_start,
                Default::default(),
                state.get_object_store(),
                EpochFlag::default_flags_for_new_epoch(&state.config),
            )
            .unwrap(),
            hasher,
            &ExpensiveSafetyCheckConfig::new_disable_all(),
            0,
            0,
        )
        .await
        .unwrap();
    assert_eq!(epoch_store.epoch(), 1);

    // The ordinary notification holds one permit to the end of the test,
    // because nothing marks it processed, so exactly one stays free.
    const PERMITS: usize = 2;
    let accepted = Arc::new(StdMutex::new(vec![]));
    let refused = Arc::new(AtomicUsize::new(0));
    let adapter = Arc::new(ConsensusAdapter::new(
        Arc::new(SizeCheckingClient {
            max_transaction_size: epoch_store.protocol_config().max_transaction_size_bytes(),
            accepted: accepted.clone(),
            refused: refused.clone(),
        }),
        state.get_checkpoint_store().clone(),
        state.name,
        Arc::new(ConnectionMonitorStatusForTests {}),
        100_000,
        PERMITS,
        None,
        None,
        ConsensusAdapterMetrics::new_test(),
        50,
        100,
        true,
    ));
    let validator_service = ValidatorService::new_for_tests(
        state.clone(),
        adapter.clone(),
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    );

    let sender_name: AuthorityName = sender_key.public().into();
    let sign = |capabilities: AuthorityCapabilitiesV1| {
        let signature = AuthoritySignature::new_secure(
            &IntentMessage::new(Intent::iota_app(AuthorityCapabilities), &capabilities),
            &epoch_store.epoch(),
            &sender_key,
        );

        HandleCapabilityNotificationRequestV1 {
            message: SignedAuthorityCapabilitiesV1::new_from_data_and_sig(capabilities, signature),
        }
    };
    let versions =
        SupportedProtocolVersions::SYSTEM_DEFAULT.truncate_below(epoch_store.protocol_version());
    let wait_until_accepted = |key: ConsensusTransactionKey| {
        let accepted = accepted.clone();

        tokio::time::timeout(Duration::from_secs(10), async move {
            while !accepted.lock().unwrap().contains(&key) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    };

    // An ordinary notification from the sender reaches consensus. This shows
    // that the endpoint accepts notifications from the sender, so the oversized
    // copies are refused for their size alone.
    let ordinary_capabilities = AuthorityCapabilitiesV1::new(
        sender_name,
        Chain::Mainnet,
        versions,
        vec![random_object_ref(); 5],
    );
    let ordinary_generation = ordinary_capabilities.generation;
    let ordinary = sign(ordinary_capabilities);
    let ordinary_key =
        ConsensusTransaction::new_signed_capability_notification_v1(ordinary.message.clone()).key();
    validator_service
        .handle_capability_notification_v1(make_tonic_request_for_testing(ordinary))
        .await
        .expect("an ordinary notification should be accepted");
    wait_until_accepted(ordinary_key)
        .await
        .expect("the ordinary notification should reach consensus");

    // 4,000 object references: under the 4 MiB gRPC limit, but over the size
    // consensus accepts.
    let mut oversized_capabilities = AuthorityCapabilitiesV1::new(
        sender_name,
        Chain::Mainnet,
        versions,
        vec![random_object_ref(); 4_000],
    );
    oversized_capabilities.generation = ordinary_generation + 1;
    let oversized = sign(oversized_capabilities);
    let oversized_key =
        ConsensusTransaction::new_signed_capability_notification_v1(oversized.message.clone())
            .key();
    assert!(bcs::to_bytes(&oversized).unwrap().len() < 4 * 1024 * 1024);

    for _ in 0..=PERMITS {
        let v1 = validator_service
            .handle_capability_notification_v1(make_tonic_request_for_testing(oversized.clone()))
            .await
            .map(drop);
        let v2 = validator_service
            .notify_capabilities(make_v2_notify_capabilities_request(oversized.clone()))
            .await
            .map(drop);
        for (endpoint, result) in [("v1", v1), ("v2", v2)] {
            let Err(status) = result else {
                panic!("{endpoint} should refuse an oversized notification");
            };
            let error = IotaError::from(status);
            assert!(
                matches!(
                    error,
                    IotaError::UserInput {
                        error: UserInputError::SizeLimitExceeded { .. }
                    }
                ),
                "expected the size limit from {endpoint}, got {error:?}",
            );
        }
    }

    assert_eq!(
        refused.load(Ordering::SeqCst),
        0,
        "no oversized copy may reach consensus"
    );
    assert!(
        epoch_store
            .get_all_pending_consensus_transactions()
            .iter()
            .all(|transaction| transaction.key() != oversized_key),
        "no oversized copy may be stored for submission"
    );
    adapter
        .check_consensus_overload()
        .expect("no oversized copy may hold a submit permit");

    let end_of_publish = ConsensusTransaction::new_end_of_publish(state.name);
    let end_of_publish_key = end_of_publish.key();
    adapter
        .submit(end_of_publish, None, &epoch_store)
        .expect("EndOfPublish should be accepted for submission");
    wait_until_accepted(end_of_publish_key)
        .await
        .expect("EndOfPublish should reach consensus at once");
}

// ── submit_tx rejections ─────────────────────────────────────────────────────

fn v2_validator_service(authority_state: &Arc<AuthorityState>) -> Arc<ValidatorService> {
    let consensus_adapter = Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
        authority_state.name,
    ));
    Arc::new(ValidatorService::new_for_tests(
        authority_state.clone(),
        consensus_adapter,
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
    ))
}

async fn submit_one(
    validator_service: &Arc<ValidatorService>,
    tx: TransactionEnvelope,
) -> TxStatusUpdate {
    let response = validator_service
        .submit_tx(make_v2_submit_request(vec![tx]))
        .await
        .expect("submit_tx stream should open successfully");
    let mut results = collect_v2_stream(response).await;
    assert_eq!(results.len(), 1);
    results.remove(0).1
}

/// Submits `tx`, expects the validator to reject it, and returns the error.
/// A rejected transaction must not leave a soft lock behind.
async fn submit_expecting_rejection(
    validator_service: &Arc<ValidatorService>,
    tx: TransactionEnvelope,
) -> IotaError {
    match submit_one(validator_service, tx).await {
        TxStatusUpdate::Rejected { error } => {
            assert_eq!(validator_service.soft_locks.lock_count(), 0);
            error
        }
        other => panic!("Expected Rejected, got {other:?}"),
    }
}

/// Every transaction the certificate-flow tests expect to be rejected with an
/// exact error is rejected by `submit_tx` with the same error.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_rejects_invalid_transactions_with_the_exact_error() {
    telemetry_subscribers::init_for_testing();

    let authority_state = TestAuthorityBuilder::new().build().await;
    let validator_service = v2_validator_service(&authority_state);

    for case in crate::rejection_cases::rejection_cases(&authority_state) {
        eprintln!("case: {}", case.name);
        let error = submit_expecting_rejection(&validator_service, case.tx).await;
        (case.at_submit)(&error);
    }
}

/// A transaction paid for by a sponsor, signed by both, is accepted.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_accepts_a_sponsored_transaction() {
    telemetry_subscribers::init_for_testing();

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
    let (sponsor, sponsor_key): (_, AccountPrivateKey) = get_key_pair();
    let object_id = ObjectId::random();
    let gas_id = ObjectId::random();
    let authority_state = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            Object::with_id_owner_for_testing(object_id, sender),
            Object::with_id_owner_for_testing(gas_id, sponsor),
        ])
        .build()
        .await;
    let validator_service = v2_validator_service(&authority_state);
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();

    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .transfer_object(
                dbg_addr(2),
                authority_state.get_object(&object_id).unwrap().object_ref(),
            )
            .unwrap();
        builder.finish()
    };
    let tx = Transaction::new_with_gas_data(
        TransactionKind::new_programmable(pt),
        sender,
        GasPayment {
            objects: vec![authority_state.get_object(&gas_id).unwrap().object_ref()],
            owner: sponsor,
            price: rgp,
            budget: TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        },
    );
    let tx = to_sender_signed_transaction_with_multi_signers(tx, vec![&sender_key, &sponsor_key]);

    let status = submit_one(&validator_service, tx).await;
    assert!(
        matches!(status, TxStatusUpdate::Submitted),
        "Expected Submitted, got {status:?}"
    );
}

// ── submit_tx and the local deny config ──────────────────────────────────────

/// Builds a validator whose local config is `deny_config`, with `objects` in
/// its genesis state.
async fn deny_config_validator(
    deny_config: TransactionDenyConfig,
    objects: &[Object],
) -> (Arc<AuthorityState>, Arc<ValidatorService>) {
    telemetry_subscribers::init_for_testing();
    let authority_state = TestAuthorityBuilder::new()
        .with_transaction_deny_config(deny_config)
        .with_starting_objects(objects)
        .build()
        .await;
    let validator_service = v2_validator_service(&authority_state);
    (authority_state, validator_service)
}

async fn assert_denied_at_submit(
    validator_service: &Arc<ValidatorService>,
    tx: TransactionEnvelope,
) {
    let error = submit_expecting_rejection(validator_service, tx).await;
    assert!(
        matches!(
            error,
            IotaError::UserInput {
                error: UserInputError::TransactionDenied { .. }
            }
        ),
        "Expected TransactionDenied, got {error:?}"
    );
}

/// A transfer of the gas coin to the sender, paid for by `sponsor` if given.
fn transfer_iota_tx(
    authority_state: &AuthorityState,
    sender: (Address, &AccountPrivateKey),
    gas: ObjectReference,
    sponsor: Option<(Address, &AccountPrivateKey)>,
) -> TransactionEnvelope {
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let tx = Transaction::new_transfer_iota_allow_sponsor(
        sender.0,
        sender.0,
        None,
        gas,
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        rgp,
        sponsor.map_or(sender.0, |(address, _)| address),
    );
    match sponsor {
        Some((_, sponsor_key)) => {
            to_sender_signed_transaction_with_multi_signers(tx, vec![sender.1, sponsor_key])
        }
        None => to_sender_signed_transaction(tx, sender.1),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_denied_user_transactions_disabled() {
    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas = Object::with_id_owner_for_testing(ObjectId::random(), sender);
    let (state, service) = deny_config_validator(
        TransactionDenyConfigBuilder::new()
            .disable_user_transaction()
            .build(),
        std::slice::from_ref(&gas),
    )
    .await;

    let tx = transfer_iota_tx(&state, (sender, &key), gas.object_ref(), None);
    assert_denied_at_submit(&service, tx).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_denied_object() {
    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas = Object::with_id_owner_for_testing(ObjectId::random(), sender);
    let (state, service) = deny_config_validator(
        TransactionDenyConfigBuilder::new()
            .add_denied_object(gas.id())
            .build(),
        std::slice::from_ref(&gas),
    )
    .await;

    let tx = transfer_iota_tx(&state, (sender, &key), gas.object_ref(), None);
    assert_denied_at_submit(&service, tx).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_denied_sender_and_sponsor() {
    let (denied_sender, denied_sender_key): (_, AccountPrivateKey) = get_key_pair();
    let (denied_sponsor, denied_sponsor_key): (_, AccountPrivateKey) = get_key_pair();
    let (other, other_key): (_, AccountPrivateKey) = get_key_pair();
    let objects: Vec<_> = [denied_sender, denied_sponsor, other]
        .into_iter()
        .map(|owner| Object::with_id_owner_for_testing(ObjectId::random(), owner))
        .collect();
    let (state, service) = deny_config_validator(
        TransactionDenyConfigBuilder::new()
            .add_denied_address(denied_sender)
            .add_denied_address(denied_sponsor)
            .build(),
        &objects,
    )
    .await;

    let tx = transfer_iota_tx(
        &state,
        (denied_sender, &denied_sender_key),
        objects[0].object_ref(),
        None,
    );
    assert_denied_at_submit(&service, tx).await;

    let tx = transfer_iota_tx(
        &state,
        (other, &other_key),
        objects[1].object_ref(),
        Some((denied_sponsor, &denied_sponsor_key)),
    );
    assert_denied_at_submit(&service, tx).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_denied_shared_object_transactions_disabled() {
    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas = Object::with_id_owner_for_testing(ObjectId::random(), sender);
    let (state, service) = deny_config_validator(
        TransactionDenyConfigBuilder::new()
            .disable_shared_object_transaction()
            .build(),
        std::slice::from_ref(&gas),
    )
    .await;

    let rgp = state.reference_gas_price_for_testing().unwrap();
    let tx = Transaction::new_move_call(
        sender,
        ObjectId::SYSTEM,
        Identifier::IOTA_SYSTEM_MODULE,
        Identifier::from_static("request_add_validator"),
        vec![],
        gas.object_ref(),
        vec![CallArg::IOTA_SYSTEM_MUTABLE],
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        rgp,
    )
    .unwrap();
    assert_denied_at_submit(&service, to_sender_signed_transaction(tx, &key)).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_denied_package_publish_disabled() {
    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let gas = Object::with_id_owner_for_testing(ObjectId::random(), sender);
    let (state, service) = deny_config_validator(
        TransactionDenyConfigBuilder::new()
            .disable_package_publish()
            .build(),
        std::slice::from_ref(&gas),
    )
    .await;

    let rgp = state.reference_gas_price_for_testing().unwrap();
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("src/unit_tests/data/object_basics");
    let tx = TestTransactionBuilder::new(sender, gas.object_ref(), rgp)
        .publish(path)
        .build_and_sign(&key);
    assert_denied_at_submit(&service, tx).await;
}

/// A call into the `object_basics` package, which is in the genesis state of
/// the validator, and depends on the framework.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_denied_package_and_its_dependents() {
    let (sender, key): (_, AccountPrivateKey) = get_key_pair();
    let modules: Vec<_> = iota_move_build::test_utils::compile_basics_package()
        .get_modules()
        .cloned()
        .collect();
    let package = Object::new_package_for_testing(
        &modules,
        TransactionDigest::GENESIS_MARKER,
        iota_framework::BuiltInFramework::genesis_move_packages(),
    )
    .unwrap();
    let package_id = package.id();
    let gas = Object::with_id_owner_for_testing(ObjectId::random(), sender);
    let objects = [package, gas.clone()];

    let call_package = |state: &AuthorityState| {
        let rgp = state.reference_gas_price_for_testing().unwrap();
        let tx = Transaction::new_move_call(
            sender,
            package_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("use_clock"),
            vec![],
            gas.object_ref(),
            vec![CallArg::CLOCK_IMMUTABLE],
            TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
            rgp,
        )
        .unwrap();
        to_sender_signed_transaction(tx, &key)
    };

    for denied in [package_id, ObjectId::FRAMEWORK] {
        let (state, service) = deny_config_validator(
            TransactionDenyConfigBuilder::new()
                .add_denied_package(denied)
                .build(),
            &objects,
        )
        .await;
        assert_denied_at_submit(&service, call_package(&state)).await;
    }

    let (state, service) = deny_config_validator(
        TransactionDenyConfigBuilder::new()
            .add_denied_package(ObjectId::random())
            .build(),
        &objects,
    )
    .await;
    let status = submit_one(&service, call_package(&state)).await;
    assert!(
        matches!(status, TxStatusUpdate::Submitted),
        "Expected Submitted, got {status:?}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_v2_submit_tx_denied_move_authenticator() {
    let account = Address::random();
    let tx = || iota_types::utils::make_move_authenticator_tx(account);

    let (_, service) = deny_config_validator(
        TransactionDenyConfigBuilder::new()
            .disable_move_authenticator()
            .build(),
        &[],
    )
    .await;
    assert_denied_at_submit(&service, tx()).await;

    let (_, service) = deny_config_validator(
        TransactionDenyConfigBuilder::new()
            .add_denied_address(account)
            .build(),
        &[],
    )
    .await;
    assert_denied_at_submit(&service, tx()).await;

    let (_, service) = deny_config_validator(
        TransactionDenyConfigBuilder::new()
            .add_denied_object(account.into())
            .build(),
        &[],
    )
    .await;
    assert_denied_at_submit(&service, tx()).await;
}
