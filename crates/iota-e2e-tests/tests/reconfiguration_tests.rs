// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};

use fastcrypto::traits::KeyPair;
use futures::future::join_all;
use iota_core::{
    authority_aggregator::AggregatorSendCapabilityNotificationError,
    consensus_adapter::position_submit_certificate,
};
use iota_json_rpc_types::EventFilter;
use iota_macros::sim_test;
use iota_node::IotaNodeHandle;
use iota_protocol_config::{Chain, ProtocolConfig};
use iota_sdk_types::{
    Address, GasCostSummary, Identifier, ObjectId, TransactionExpiration,
    crypto::{Intent, IntentMessage, IntentScope},
};
use iota_swarm_config::genesis_config::{ValidatorGenesisConfig, ValidatorGenesisConfigBuilder};
use iota_test_transaction_builder::{TestTransactionBuilder, make_transfer_iota_transaction};
use iota_types::{
    base_types::{AuthorityName, ConciseableName, EpochId},
    crypto::{
        AuthorityKeyPair, AuthorityPublicKeyBytes, AuthoritySignature, IotaAuthoritySignature,
        get_key_pair_from_rng,
    },
    effects::TransactionEffectsAPI,
    error::IotaError,
    iota_system_state::{
        IotaSystemStateTrait,
        epoch_start_iota_system_state::EpochStartSystemStateTrait,
        get_validator_from_table,
        iota_system_state_summary::{IotaSystemStateSummary, get_validator_by_pool_id},
    },
    messages_consensus::{
        AuthorityCapabilitiesV1, MisbehaviorObservationsV1, MisbehaviorObservationsV2,
        SignedAuthorityCapabilitiesV1, VersionedMisbehaviorReport,
    },
    messages_grpc::{HandleCapabilityNotificationRequestV1, HandleCertificateRequestV1},
    supported_protocol_versions::SupportedProtocolVersions,
    transaction::{CallArg, TransactionAPI, VerifiedTransaction},
};
use rand::{rand_core::UnwrapErr, rngs::SysRng};
use rand08::{SeedableRng, rngs::StdRng};
use test_cluster::{TestCluster, TestClusterBuilder, override_pcool_flow};
use tokio::time::{sleep, timeout};

#[sim_test]
async fn advance_epoch_tx_test() {
    let test_cluster = TestClusterBuilder::new().build().await;
    let states = test_cluster
        .swarm
        .validator_node_handles()
        .into_iter()
        .map(|handle| handle.with(|node| node.state()))
        .collect::<Vec<_>>();
    let tasks: Vec<_> = states
        .iter()
        .map(|state| async {
            let epoch_store = state.epoch_store_for_testing();
            // The same full scores on every validator: their scoreboards can
            // be at different consensus commits here, and the test needs
            // identical transactions.
            let scores = vec![u16::MAX as u64 + 1; epoch_store.committee().num_members()];
            let (_system_state, _system_epoch_info_event, effects) = state
                .create_and_execute_advance_epoch_tx(
                    &epoch_store,
                    &GasCostSummary::new(0, 0, 0, 0, 0),
                    0, // checkpoint
                    0, // epoch_start_timestamp_ms
                    scores,
                )
                .await
                .unwrap();
            // Check that the validator didn't commit the transaction yet.
            assert!(
                state
                    .get_signed_effects_and_maybe_resign(
                        effects.transaction_digest(),
                        &state.epoch_store_for_testing()
                    )
                    .unwrap()
                    .is_none()
            );
            effects
        })
        .collect();
    let results: HashSet<_> = join_all(tasks)
        .await
        .into_iter()
        .map(|result| result.digest())
        .collect();
    // Check that all validators have the same result.
    assert_eq!(results.len(), 1);
}

#[sim_test]
async fn basic_reconfig_end_to_end_test() {
    // TODO remove this sleep when this test passes consistently
    sleep(Duration::from_secs(1)).await;
    let test_cluster = TestClusterBuilder::new().build().await;
    test_cluster.force_new_epoch().await;
}

// Every other reconfiguration test here runs on the default scheduler. With the
// ExecutionScheduler, the change-epoch transaction goes through a detached
// per-transaction task, where a panic or a cancellation would stall
// reconfiguration silently. `force_new_epoch` waiting for every node is the
// assertion.
#[sim_test]
async fn test_reconfig_with_execution_scheduler() {
    // Selected at node construction; set before the cluster is built. The
    // opt-out variable is cleared too since it takes precedence.
    // Process-per-test isolation keeps this from leaking to other tests.
    std::env::set_var("ENABLE_EXECUTION_SCHEDULER", "1");
    std::env::remove_var("ENABLE_TRANSACTION_MANAGER");
    let test_cluster = TestClusterBuilder::new().build().await;
    for handle in test_cluster.all_node_handles() {
        handle.with(|node| {
            assert!(
                node.state().uses_execution_scheduler(),
                "every node must run the ExecutionScheduler for this test to exercise the \
                 epoch boundary under it"
            );
        });
    }

    test_cluster.force_new_epoch().await;
}

#[sim_test]
async fn test_transaction_expiration() {
    let test_cluster = TestClusterBuilder::new().build().await;
    test_cluster.force_new_epoch().await;

    let (sender, gas) = test_cluster
        .wallet
        .get_one_gas_object()
        .await
        .unwrap()
        .unwrap();
    let rgp = test_cluster.get_reference_gas_price().await;
    let mut data = TestTransactionBuilder::new(sender, gas, rgp)
        .transfer_iota(Some(1), sender)
        .build();
    // Expired transaction returns an error
    let mut expired_data = data.clone();
    *expired_data.expiration_mut_for_testing() = TransactionExpiration::Epoch(0);
    let expired_transaction = test_cluster.wallet.sign_transaction(&expired_data);
    let result = test_cluster
        .wallet
        .execute_transaction_may_fail(expired_transaction)
        .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains(&IotaError::TransactionExpired.to_string())
    );

    // Non expired transaction signed without issue
    *data.expiration_mut_for_testing() = TransactionExpiration::Epoch(10);
    let transaction = test_cluster.wallet.sign_transaction(&data);
    test_cluster
        .wallet
        .execute_transaction_may_fail(transaction)
        .await
        .unwrap();
}

// TODO: This test does not guarantee that tx would be reverted, and hence the
// code path may not always be tested.
#[sim_test]
async fn reconfig_with_revert_end_to_end_test() {
    let _pcool_guard = override_pcool_flow(false);
    let test_cluster = TestClusterBuilder::new().build().await;
    let authorities = test_cluster.swarm.validator_node_handles();
    let rgp = test_cluster.get_reference_gas_price().await;
    let (sender, mut gas_objects) = test_cluster.wallet.get_one_account().await.unwrap();

    // gas1 transaction is committed
    let gas1 = gas_objects.pop().unwrap();
    let tx = test_cluster.wallet.sign_transaction(
        &TestTransactionBuilder::new(sender, gas1, rgp)
            .transfer_iota(None, sender)
            .build(),
    );
    let effects1 = test_cluster.execute_transaction(tx).await;
    assert_eq!(0, effects1.epoch());

    // gas2 transaction is (most likely) reverted
    let gas2 = gas_objects.pop().unwrap();
    let tx = test_cluster.wallet.sign_transaction(
        &TestTransactionBuilder::new(sender, gas2, rgp)
            .transfer_iota(None, sender)
            .build(),
    );
    let net = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.clone_authority_aggregator().unwrap());
    let cert = net
        .process_transaction(tx.clone(), None)
        .await
        .unwrap()
        .into_cert_for_testing();

    // Close epoch on 3 (2f+1) validators.
    let mut reverting_authority_idx = None;
    for (i, handle) in authorities.iter().enumerate() {
        handle
            .with_async(|node| async {
                if position_submit_certificate(&net.committee, &node.state().name, tx.digest())
                    < (authorities.len() - 1)
                {
                    node.close_epoch_for_testing().await.unwrap();
                } else {
                    // remember the authority that wouild submit it to consensus last.
                    reverting_authority_idx = Some(i);
                }
            })
            .await;
    }

    let reverting_authority_idx = reverting_authority_idx.unwrap();
    let client = net
        .get_client(&authorities[reverting_authority_idx].with(|node| node.state().name))
        .unwrap();
    client
        .handle_certificate_v1(
            HandleCertificateRequestV1::new(cert.clone()).with_events(),
            None,
        )
        .await
        .unwrap();

    authorities[reverting_authority_idx].with(|node| {
        let object = node
            .state()
            .get_objects(&[gas2.object_id])
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
        // verify that authority 0 advanced object version
        assert_eq!(2, object.version());
    });

    // Wait for all nodes to reach the next epoch.
    let handles: Vec<_> = authorities
        .iter()
        .map(|handle| {
            handle.with_async(|node| async {
                loop {
                    if node.state().current_epoch_for_testing() == 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            })
        })
        .collect();
    join_all(handles).await;

    let mut epoch = None;
    for handle in authorities.iter() {
        handle.with(|node| {
            let object = node
                .state()
                .get_objects(&[gas1.object_id])
                .into_iter()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(2, object.version());
            // Due to race conditions, it's possible that tx2 went in
            // before 2f+1 validators sent EndOfPublish messages and close
            // the curtain of epoch 0. So, we are asserting that
            // the object version is either 1 or 2, but needs to be
            // consistent in all validators.
            // Note that previously test checked that object version == 2 on authority 0
            let object = node
                .state()
                .get_objects(&[gas2.object_id])
                .into_iter()
                .next()
                .unwrap()
                .unwrap();
            let object_version = object.version();
            if epoch.is_none() {
                assert!(object_version == 1 || object_version == 2);
                epoch.replace(object_version);
            } else {
                assert_eq!(epoch, Some(object_version));
            }
        });
    }
}

// This test just starts up a cluster that reconfigures itself under 0 load.
#[sim_test]
async fn test_passive_reconfig() {
    do_test_passive_reconfig(None).await;
}

#[sim_test]
async fn test_passive_reconfig_mainnet_smoke_test() {
    do_test_passive_reconfig(Some(Chain::Mainnet)).await;
}

#[sim_test]
async fn test_passive_reconfig_testnet_smoke_test() {
    do_test_passive_reconfig(Some(Chain::Testnet)).await;
}

#[sim_test(check_determinism)]
async fn test_passive_reconfig_determinism() {
    do_test_passive_reconfig(None).await;
}

async fn do_test_passive_reconfig(chain: Option<Chain>) {
    telemetry_subscribers::init_for_testing();
    ProtocolConfig::poison_get_for_min_version();

    let mut builder = TestClusterBuilder::new().with_epoch_duration_ms(1000);

    if let Some(chain) = chain {
        builder = builder.with_chain_override(chain);
    }

    let test_cluster = builder.build().await;

    let target_epoch: u64 = std::env::var("RECONFIG_TARGET_EPOCH")
        .ok()
        .map(|v| v.parse().unwrap())
        .unwrap_or(4);

    test_cluster.wait_for_epoch(Some(target_epoch)).await;

    test_cluster
        .swarm
        .validator_nodes()
        .next()
        .unwrap()
        .get_node_handle()
        .unwrap()
        .with(|node| {
            let commitments = node
                .state()
                .get_epoch_state_commitments(0)
                .unwrap()
                .unwrap();
            assert_eq!(commitments.len(), 1);
        });
}

// Test that transaction locks from previously epochs could be overridden.
#[sim_test]
async fn test_expired_locks() {
    let _pcool_guard = override_pcool_flow(false);
    let test_cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(10000)
        .build()
        .await;

    let gas_price = test_cluster.wallet.get_reference_gas_price().await.unwrap();
    let accounts_and_objs = test_cluster
        .wallet
        .get_all_accounts_and_gas_objects()
        .await
        .unwrap();
    let sender = accounts_and_objs[0].0;
    let receiver = accounts_and_objs[1].0;
    let gas_object = accounts_and_objs[0].1[0];

    let transfer_iota = |amount| {
        test_cluster.wallet.sign_transaction(
            &TestTransactionBuilder::new(sender, gas_object, gas_price)
                .transfer_iota(Some(amount), receiver)
                .build(),
        )
    };

    let t1 = transfer_iota(1);
    // attempt to equivocate
    let t2 = transfer_iota(2);

    for (idx, validator) in test_cluster.all_validator_handles().into_iter().enumerate() {
        let state = validator.state();
        let epoch_store = state.epoch_store_for_testing();
        let t = if idx % 2 == 0 { t1.clone() } else { t2.clone() };
        validator
            .state()
            .handle_transaction(&epoch_store, VerifiedTransaction::new_unchecked(t))
            .await
            .unwrap();
    }
    test_cluster
        .create_certificate(t1.clone(), None)
        .await
        .unwrap_err();

    test_cluster
        .create_certificate(t2.clone(), None)
        .await
        .unwrap_err();

    test_cluster.wait_for_epoch_all_nodes(1).await;

    // old locks can be overridden in new epoch
    test_cluster
        .create_certificate(t2.clone(), None)
        .await
        .unwrap();

    // attempt to equivocate
    test_cluster
        .create_certificate(t1.clone(), None)
        .await
        .unwrap_err();
}

// This test just starts up a cluster that reconfigures itself under 0 load.
#[cfg(msim)]
#[sim_test]
async fn test_create_advance_epoch_tx_race() {
    use std::sync::Arc;

    use iota_macros::{register_fail_point, register_fail_point_async};
    use tokio::sync::broadcast;
    use tracing::info;

    telemetry_subscribers::init_for_testing();
    iota_protocol_config::ProtocolConfig::poison_get_for_min_version();

    // panic if we enter safe mode. If you remove the check for
    // `is_tx_already_executed` in
    // AuthorityState::create_and_execute_advance_epoch_tx, this test should fail.
    register_fail_point("record_checkpoint_builder_is_safe_mode_metric", || {
        panic!("safe mode recorded");
    });

    // Intercept the specified async wait point on a given node, and wait there
    // until a message is sent from the given tx.
    let register_wait = |failpoint, node_id, tx: Arc<broadcast::Sender<()>>| {
        let node = iota_simulator::task::NodeId(node_id);
        register_fail_point_async(failpoint, move || {
            let cur_node = iota_simulator::current_simnode_id();
            let tx = tx.clone();
            async move {
                if cur_node == node {
                    let mut rx = tx.subscribe();

                    info!(
                        "waiting for test to send continuation signal for {}",
                        failpoint
                    );
                    rx.recv().await.unwrap();
                    info!("continuing {}", failpoint);
                }
            }
        });
    };

    // Set up wait points.
    let (change_epoch_delay_tx, _change_epoch_delay_rx) = broadcast::channel(1);
    let change_epoch_delay_tx = Arc::new(change_epoch_delay_tx);
    let (reconfig_delay_tx, _reconfig_delay_rx) = broadcast::channel(1);
    let reconfig_delay_tx = Arc::new(reconfig_delay_tx);

    // Test code runs in node 1 - node 2 is always a validator.
    let target_node = 2;
    register_wait(
        "change_epoch_tx_delay",
        target_node,
        change_epoch_delay_tx.clone(),
    );
    register_wait("reconfig_delay", target_node, reconfig_delay_tx.clone());

    let test_cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(1000)
        .build()
        .await;

    test_cluster.wait_for_epoch(None).await;

    // Allow time for paused node to execute change epoch tx via state sync.
    sleep(Duration::from_secs(5)).await;

    // now release the pause, node will find that change epoch tx has already been
    // executed.
    info!("releasing change epoch delay tx");
    change_epoch_delay_tx.send(()).unwrap();

    // proceeded with reconfiguration.
    sleep(Duration::from_secs(1)).await;
    reconfig_delay_tx.send(()).unwrap();

    // wait for reconfiguration to complete
    test_cluster.wait_for_epoch(None).await;
}

/// A transaction a validator accepts for the new epoch while the consensus of
/// the ended epoch is still running executes from that one submission.
#[cfg(msim)]
#[sim_test]
async fn transaction_accepted_before_old_consensus_stops_is_executed() {
    use std::{
        net::SocketAddr,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use iota_core::authority_client::validator_v2::ValidatorV2API;
    use iota_macros::register_fail_point_async;
    use iota_types::messages_grpc::TxStatusUpdate;
    use tokio::sync::watch;

    // Every validator stops between the new epoch store going live and the
    // shutdown of its consensus, so the old consensus keeps its quorum.
    let waiting = Arc::new(AtomicUsize::new(0));
    let (release, _) = watch::channel(false);
    let release = Arc::new(release);
    {
        let waiting = waiting.clone();
        let release = release.clone();
        register_fail_point_async("reconfig_before_consensus_shutdown", move || {
            waiting.fetch_add(1, Ordering::SeqCst);
            let mut released = release.subscribe();
            async move {
                released.wait_for(|released| *released).await.unwrap();
            }
        });
    }

    // `submit_tx` needs the P-COOL flow.
    let _pcool_guard = override_pcool_flow(true);

    let test_cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(30_000)
        .build()
        .await;
    let validators = test_cluster.get_validator_pubkeys();

    let transaction = test_cluster
        .test_transaction_builder()
        .await
        .transfer_iota(None, Address::random())
        .build();
    let transaction = test_cluster.wallet.sign_transaction(&transaction);
    let digest = *transaction.digest();

    tokio::time::timeout(Duration::from_secs(120), async {
        while waiting.load(Ordering::SeqCst) < validators.len() {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("every validator should reach the epoch change");

    let submitted = test_cluster.authority_aggregator().authority_clients[&validators[0]]
        .authority_client()
        .submit_tx(
            vec![transaction],
            Some(SocketAddr::new([127, 0, 0, 1].into(), 0)),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            submitted.as_slice(),
            [(submitted_digest, TxStatusUpdate::Submitted)] if *submitted_digest == digest
        ),
        "the validator should accept the transaction for the new epoch, got {submitted:?}"
    );

    // Time for the old consensus to sequence a block.
    sleep(Duration::from_secs(5)).await;
    release.send(true).unwrap();

    let node = test_cluster
        .swarm
        .validator_node_handles()
        .into_iter()
        .find(|node| node.with(|node| node.state().name) == validators[0])
        .unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        while node.with(|node| {
            node.state()
                .get_transaction_cache_reader()
                .try_get_executed_effects(&digest)
                .unwrap()
                .is_none()
        }) {
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("the transaction should execute without being submitted again");
}

#[sim_test]
async fn test_reconfig_with_failing_validator() {
    iota_protocol_config::ProtocolConfig::poison_get_for_min_version();

    let test_cluster = Arc::new(
        TestClusterBuilder::new()
            .with_epoch_duration_ms(5000)
            .build()
            .await,
    );

    test_cluster
        .random_node_restarter()
        .with_kill_interval_secs(2, 4)
        .with_restart_delay_secs(2, 4)
        .run();

    let target_epoch: u64 = std::env::var("RECONFIG_TARGET_EPOCH")
        .ok()
        .map(|v| v.parse().unwrap())
        .unwrap_or(4);

    // A longer timeout is required, as restarts can cause reconfiguration to take
    // longer.
    test_cluster
        .wait_for_epoch_with_timeout(Some(target_epoch), Duration::from_secs(90))
        .await;
}

#[sim_test]
async fn test_validator_resign_effects() {
    let _pcool_guard = override_pcool_flow(false);
    // This test checks that validators are able to re-sign transaction effects that
    // were finalized in previous epochs. This allows authority aggregator to
    // form a new effects certificate in the new epoch.
    let test_cluster = TestClusterBuilder::new().build().await;
    let tx = make_transfer_iota_transaction(&test_cluster.wallet, None, None).await;
    let effects0 = test_cluster.execute_transaction(tx.clone()).await;
    assert_eq!(effects0.epoch(), 0);
    test_cluster.force_new_epoch().await;

    let net = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.clone_authority_aggregator().unwrap());
    let effects1 = net
        .process_transaction(tx, None)
        .await
        .unwrap()
        .into_effects_for_testing();
    // Ensure that we are able to form a new effects cert in the new epoch.
    assert_eq!(effects1.epoch(), 1);
    assert_eq!(effects1.data().epoch(), 0);
}

#[sim_test]
async fn test_validator_candidate_pool_read() {
    let new_validator = ValidatorGenesisConfigBuilder::new().build(&mut UnwrapErr(SysRng));
    let address: Address = new_validator.account_key_pair.public_key().derive_address();
    let test_cluster = TestClusterBuilder::new()
        .with_validator_candidates([address])
        .build()
        .await;
    add_validator_candidate(&test_cluster, &new_validator).await;
    test_cluster.fullnode_handle.iota_node.with(|node| {
        let system_state = node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap();
        let system_state_summary = system_state.clone().into_iota_system_state_summary();
        let staking_pool_id = get_validator_from_table(
            node.state().get_object_store().as_ref(),
            match &system_state_summary {
                IotaSystemStateSummary::V1(v1) => v1.validator_candidates_id,
                IotaSystemStateSummary::V2(v2) => v2.validator_candidates_id,
                _ => unimplemented!(
                    "a new IotaSystemStateSummary enum variant was added and needs to be handled"
                ),
            },
            &address,
            Some(system_state.protocol_version()),
        )
        .unwrap()
        .staking_pool_id;
        let validator = get_validator_by_pool_id(
            node.state().get_object_store().as_ref(),
            &system_state,
            &system_state_summary,
            staking_pool_id,
        )
        .unwrap();
        assert_eq!(validator.iota_address, address);
    });
}

#[sim_test]
async fn test_inactive_validator_pool_read() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(5)
        .build()
        .await;
    // Pick the first validator.
    let validator = test_cluster.swarm.validator_node_handles().pop().unwrap();
    let address = validator.with(|node| node.get_config().iota_address());

    // Here we fetch the staking pool id of the committee members from the system
    // state.
    let staking_pool_id = test_cluster.fullnode_handle.iota_node.with(|node| {
        node.state()
            .get_iota_system_state_object_for_testing()
            .unwrap()
            .into_iota_system_state_summary()
            .iter_committee_members()
            .find(|v| v.iota_address == address)
            .unwrap()
            .staking_pool_id
    });
    test_cluster.fullnode_handle.iota_node.with(|node| {
        let system_state = node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap();
        let system_state_summary = system_state.clone().into_iota_system_state_summary();
        // Validator is active. Check that we can find its summary by staking pool id.
        let validator = get_validator_by_pool_id(
            node.state().get_object_store().as_ref(),
            &system_state,
            &system_state_summary,
            staking_pool_id,
        )
        .unwrap();
        assert_eq!(validator.iota_address, address);
    });
    execute_remove_validator_tx(&test_cluster, &validator).await;

    test_cluster.force_new_epoch().await;

    // Check that this node is no longer a validator.
    validator.with(|node| {
        assert!(
            node.state()
                .is_fullnode(&node.state().epoch_store_for_testing())
        );
    });

    // Check that the validator that just left now shows up in the
    // inactive_validators, and we can still deserialize it and get the inactive
    // staking pool.
    test_cluster.fullnode_handle.iota_node.with(|node| {
        let system_state = node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap();
        assert_eq!(
            system_state
                .get_current_epoch_committee()
                .committee()
                .num_members(),
            4
        );
        let system_state_summary = system_state.clone().into_iota_system_state_summary();
        let validator = get_validator_by_pool_id(
            node.state().get_object_store().as_ref(),
            &system_state,
            &system_state_summary,
            staking_pool_id,
        )
        .unwrap();
        assert_eq!(validator.iota_address, address);
        assert!(validator.staking_pool_deactivation_epoch.is_some());
    })
}

/// A validator joins the committee, catches up and leaves it, without the
/// P-COOL flow, as on Mainnet and Testnet.
#[sim_test]
async fn test_reconfig_with_committee_change_basic() {
    let _pcool_guard = override_pcool_flow(false);
    run_reconfig_with_committee_change_basic().await;
}

/// The committee change of `test_reconfig_with_committee_change_basic` with
/// the P-COOL flow: the joining validator waits for its own checkpoints once in
/// the committee, and executes synced checkpoints again after leaving it.
#[sim_test]
async fn test_reconfig_with_committee_change_basic_skipping_synced_checkpoint_execution() {
    run_reconfig_with_committee_change_basic().await;
}

async fn run_reconfig_with_committee_change_basic() {
    // This test exercise the full flow of a validator joining the network, catch up
    // and then leave.

    let new_validator = ValidatorGenesisConfigBuilder::new().build(&mut UnwrapErr(SysRng));
    let new_authority_name = new_validator.authority_key_pair.public().into();
    let address = new_validator.account_key_pair.public_key().derive_address();
    let mut test_cluster = TestClusterBuilder::new()
        .with_validator_candidates([address])
        .build()
        .await;

    execute_add_validator_transactions(&test_cluster, &new_validator).await;

    // Spawn a new validator immediately so that it can issue AuthorityCapabilities
    // when a new epoch starts.
    let new_validator_handle = test_cluster.spawn_new_validator(new_validator).await;
    new_validator_handle.with(|node| {
        assert!(
            !node
                .state()
                .is_active_validator(&node.state().epoch_store_for_testing())
        );
    });
    test_cluster.force_new_epoch().await;

    test_cluster.fullnode_handle.iota_node.with(|node| {
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .active_validators()
                .len(),
            5
        );
        assert!(
            node.state()
                .epoch_store_for_testing()
                .active_validators()
                .iter()
                .any(|pubkey| AuthorityName::from(pubkey) == new_authority_name)
        );
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .num_members(),
            4
        );
        assert!(
            !node
                .state()
                .epoch_store_for_testing()
                .committee()
                .authority_exists(&new_authority_name)
        );
    });
    test_cluster.wait_for_epoch_all_nodes(1).await;

    new_validator_handle.with(|node| {
        assert!(
            node.state()
                .is_active_validator(&node.state().epoch_store_for_testing())
        );
        assert!(
            !node
                .state()
                .is_committee_validator(&node.state().epoch_store_for_testing())
        );
    });
    test_cluster.force_new_epoch().await;

    // Check that a new validator has joined the committee after two epochs.
    test_cluster.fullnode_handle.iota_node.with(|node| {
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .active_validators()
                .len(),
            5
        );
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .num_members(),
            5
        );

        assert!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .authority_exists(&new_authority_name)
        );
    });

    test_cluster.wait_for_epoch_all_nodes(2).await;

    new_validator_handle.with(|node| {
        assert!(
            node.state()
                .is_committee_validator(&node.state().epoch_store_for_testing())
        );
    });

    execute_remove_validator_tx(&test_cluster, &new_validator_handle).await;
    test_cluster.force_new_epoch().await;
    test_cluster.fullnode_handle.iota_node.with(|node| {
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .active_validators()
                .len(),
            4
        );

        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .num_members(),
            4
        );

        assert!(
            !node
                .state()
                .epoch_store_for_testing()
                .committee()
                .authority_exists(&new_authority_name)
        );
    });
}

#[sim_test]
async fn test_reconfig_with_same_validator() {
    use iota_swarm_config::genesis_config::{AccountConfig, DEFAULT_GAS_AMOUNT, GenesisConfig};
    use iota_types::crypto::{AuthorityPublicKeyBytes, KeypairTraits};
    use rand::{SeedableRng, rngs::StdRng};

    // ValidatorGenesisConfig doesn't impl Clone
    // generate the same config with the same rng seed
    let node_ip = iota_config::local_ip_utils::get_new_ip();
    let build_node_config = || {
        ValidatorGenesisConfigBuilder::new()
            // the node_ip should always be the same value, otherwise the test will fail
            .with_ip(node_ip.clone())
            .build(&mut StdRng::seed_from_u64(0))
    };

    // the node that will re-join committee
    let node_config = build_node_config();
    let node_name: AuthorityPublicKeyBytes = node_config.authority_key_pair.public().into();
    let node_address = node_config.account_key_pair.public_key().derive_address();
    let mut node_handle = None;

    // add coins to the node at the genesis to avoid dealing with faucet
    let mut genesis_config = GenesisConfig::default();
    let min_validator_joining_stake = genesis_config
        .protocol_config()
        .min_validator_joining_stake();
    genesis_config
        .accounts
        .extend(std::iter::once(AccountConfig {
            address: Some(node_address),
            gas_amounts: vec![
                DEFAULT_GAS_AMOUNT,
                min_validator_joining_stake,
                DEFAULT_GAS_AMOUNT,
                min_validator_joining_stake,
            ],
        }));

    // create test cluster with 4 default validators
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .set_genesis_config(genesis_config)
        .build()
        .await;

    // Whether a node is active in a corresponding epoch.
    // Test a few join/leave/join cases.
    // This translates to the following schedule of node being in the committee.
    // due to the required 1 epoch delay is_committee = [false, true, true,
    // false, false, true, false]
    let node_schedule = [true, true, false, false, true, false, true];
    // the node initially is not active
    let mut was_active = false;

    let mut epoch = 0;
    for is_active in node_schedule {
        let is_in_committee = is_active && was_active;
        if !was_active && is_active {
            // add node to active validators
            execute_add_validator_transactions(&test_cluster, &build_node_config()).await;
        }
        if was_active && !is_active {
            // remove node from active validators
            execute_remove_validator_tx(&test_cluster, node_handle.as_ref().unwrap()).await;
        }

        // reconfiguration
        test_cluster.force_new_epoch().await;
        epoch += 1;

        // check that the node has joined or left the active validator set
        test_cluster.fullnode_handle.iota_node.with(|node| {
            assert_eq!(
                is_active,
                node.state()
                    .epoch_store_for_testing()
                    .active_validators()
                    .iter()
                    .any(|pubkey| AuthorityName::from(pubkey) == node_name)
            );
        });

        if node_handle.is_none() {
            // spawn node if not already
            node_handle = Some(test_cluster.spawn_new_validator(build_node_config()).await);
        }

        // sync nodes
        test_cluster.wait_for_epoch_all_nodes(epoch).await;

        // the running node acknowledges being or not being an active validator and a
        // committee member
        node_handle.as_ref().unwrap().with(|node| {
            assert_eq!(
                is_active,
                node.state()
                    .is_active_validator(&node.state().epoch_store_for_testing())
            );
            assert_eq!(
                is_in_committee,
                node.state()
                    .is_committee_validator(&node.state().epoch_store_for_testing())
            );
        });

        was_active = is_active;
    }
}

#[sim_test]
async fn test_reconfig_with_committee_change_stress() {
    do_test_reconfig_with_committee_change_stress().await;
}

#[sim_test(check_determinism)]
async fn test_reconfig_with_committee_change_stress_determinism() {
    do_test_reconfig_with_committee_change_stress().await;
}

async fn do_test_reconfig_with_committee_change_stress() {
    let mut candidates = (0..6)
        .map(|_| ValidatorGenesisConfigBuilder::new().build(&mut UnwrapErr(SysRng)))
        .collect::<Vec<_>>();
    let addresses = candidates
        .iter()
        .map(|c| c.account_key_pair.public_key().derive_address())
        .collect::<Vec<Address>>();
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(7)
        .with_validator_candidates(addresses)
        .with_num_unpruned_validators(2)
        .build()
        .await;

    let mut cur_epoch = 0;

    while let Some(v1) = candidates.pop() {
        let v2 = candidates.pop().unwrap();
        execute_add_validator_transactions(&test_cluster, &v1).await;
        execute_add_validator_transactions(&test_cluster, &v2).await;
        let mut removed_validators = vec![];
        for v in test_cluster
            .swarm
            .active_validators()
            // Skip removal of any non-pruning validators from the committee.
            // Until we have archival solution, we need to have some validators that do not prune,
            // otherwise new validators to the committee will not be able to catch up to the network
            // TODO: remove and replace with usage of archival solution
            .filter(|node| {
                node.config()
                    .authority_store_pruning_config
                    .num_epochs_to_retain_for_checkpoints()
                    .is_some()
            })
            .take(2)
        {
            let h = v.get_node_handle().unwrap();
            removed_validators.push(h.state().name);
            execute_remove_validator_tx(&test_cluster, &h).await;
        }
        let handle1 = test_cluster.spawn_new_validator(v1).await;
        let handle2 = test_cluster.spawn_new_validator(v2).await;

        tokio::join!(
            test_cluster.wait_for_epoch_on_node(
                &handle1,
                Some(cur_epoch),
                Duration::from_secs(300)
            ),
            test_cluster.wait_for_epoch_on_node(
                &handle2,
                Some(cur_epoch),
                Duration::from_secs(300)
            )
        );

        test_cluster.force_new_epoch().await;
        let committee = test_cluster
            .fullnode_handle
            .iota_node
            .with(|node| node.state().epoch_store_for_testing().committee().clone());
        cur_epoch = committee.epoch();
        // check that the newly added active validators are not yet in the committee
        // and the removed validators are no longer in the committee
        assert_eq!(committee.num_members(), 5);
        assert!(!committee.authority_exists(&handle1.state().name));
        assert!(!committee.authority_exists(&handle2.state().name));
        removed_validators
            .iter()
            .all(|v| !committee.authority_exists(v));

        tokio::join!(
            test_cluster.wait_for_epoch_on_node(
                &handle1,
                Some(cur_epoch),
                Duration::from_secs(300)
            ),
            test_cluster.wait_for_epoch_on_node(
                &handle2,
                Some(cur_epoch),
                Duration::from_secs(300)
            )
        );
        // wait for next epoch to ensure that new validators have joined the committee
        test_cluster.force_new_epoch().await;
        let committee = test_cluster
            .fullnode_handle
            .iota_node
            .with(|node| node.state().epoch_store_for_testing().committee().clone());
        cur_epoch = committee.epoch();

        assert_eq!(committee.num_members(), 7);
        assert!(committee.authority_exists(&handle1.state().name));
        assert!(committee.authority_exists(&handle2.state().name));
    }
}

#[cfg(msim)]
#[sim_test]
async fn test_epoch_flag_upgrade() {
    use std::sync::Mutex;

    use iota_core::authority::epoch_start_configuration::{EpochFlag, EpochStartConfigTrait};
    use iota_macros::register_fail_point_arg;

    let initial_flags_nodes = Arc::new(Mutex::new(HashSet::new()));
    // Register a fail_point_arg, for which the handler is also placed in the
    // authority_store's open() function. When we start the first epoch, the
    // following code will inject the new empty flags to the selected nodes once, so
    // that we can later assert that the flags have changed.
    register_fail_point_arg("initial_epoch_flags", move || {
        // only alter flags on each node once
        let current_node = iota_simulator::current_simnode_id();

        // override flags on up to 2 nodes.
        let mut initial_flags_nodes = initial_flags_nodes.lock().unwrap();
        if initial_flags_nodes.len() >= 2 || !initial_flags_nodes.insert(current_node) {
            return None;
        }

        Some(EpochFlag::mandatory_flags())
    });

    // Start the cluster with 2 nodes with mandatory epoch flag set and the rest
    // with non-empty.
    let test_cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(30000)
        .build()
        .await;

    let mut all_flags = vec![];
    for node in test_cluster.all_node_handles() {
        all_flags.push(node.with(|node| {
            node.state()
                .epoch_store_for_testing()
                .epoch_start_config()
                .flags()
                .to_vec()
        }));
    }
    all_flags.iter_mut().for_each(|flags| flags.sort());
    all_flags.sort();
    all_flags.dedup();
    assert_eq!(
        all_flags.len(),
        2,
        "expected 2 different sets of flags: {all_flags:?}"
    );

    // When the epoch changes, flags on some nodes should be re-initialized to be
    // non-empty.

    test_cluster.wait_for_epoch_all_nodes(1).await;

    // Make sure that all nodes have non-empty flags.
    let all_non_empty = test_cluster.all_node_handles().iter().all(|node| {
        node.with(|node| {
            !node
                .state()
                .epoch_store_for_testing()
                .epoch_start_config()
                .flags()
                .is_empty()
        })
    });
    assert!(all_non_empty);

    sleep(Duration::from_secs(15)).await;

    test_cluster.stop_all_validators().await;
    test_cluster.start_all_validators().await;

    test_cluster.wait_for_epoch_all_nodes(2).await;
}

#[cfg(msim)]
#[sim_test]
async fn safe_mode_reconfig_test() {
    use iota_grpc_client::read_mask_fields::EpochField;
    use iota_test_transaction_builder::make_staking_transaction;
    use iota_types::iota_system_state::{IotaSystemState, advance_epoch_result_injection};

    const EPOCH_DURATION: u64 = 10000;

    // Inject failure at epoch change 1 -> 2.
    advance_epoch_result_injection::set_override(Some((2, 3)));

    let test_cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(EPOCH_DURATION)
        .build()
        .await;

    let system_state = test_cluster
        .grpc_client()
        .epoch()
        .read_mask(EpochField::BCS_SYSTEM_STATE)
        .await
        .unwrap()
        .into_inner()
        .bcs_system_state
        .unwrap()
        .deserialize::<IotaSystemState>()
        .unwrap();

    // On startup, we should be at V1.
    assert_eq!(system_state.system_state_version(), 1);
    assert_eq!(system_state.epoch(), 0);

    // Wait for regular epoch change to happen once.
    let system_state = test_cluster.wait_for_epoch(Some(1)).await;
    assert!(!system_state.safe_mode());
    assert_eq!(system_state.epoch(), 1);
    assert_eq!(system_state.system_state_version(), 2);

    let prev_epoch_start_timestamp = system_state.epoch_start_timestamp_ms();

    // We are going to enter safe mode so set the expectation right.
    test_cluster.set_safe_mode_expected(true);

    // Reconfig again and check that we are in safe mode now.
    let system_state = test_cluster.wait_for_epoch(Some(2)).await;
    assert!(system_state.safe_mode());
    assert_eq!(system_state.epoch(), 2);
    // Check that time is properly set even in safe mode.
    assert!(system_state.epoch_start_timestamp_ms() >= prev_epoch_start_timestamp + EPOCH_DURATION);

    // Try a staking transaction to a committee member.
    let committee_member_address = system_state
        .into_iota_system_state_summary()
        .iter_committee_members()
        .next()
        .unwrap()
        .iota_address;
    let txn = make_staking_transaction(&test_cluster.wallet, committee_member_address).await;
    test_cluster.execute_transaction(txn).await;

    // Now remove the override and check that in the next epoch we are no longer in
    // safe mode.
    test_cluster.set_safe_mode_expected(false);

    let system_state = test_cluster.wait_for_epoch(Some(3)).await;
    assert!(!system_state.safe_mode());
    assert_eq!(system_state.epoch(), 3);
    assert_eq!(system_state.system_state_version(), 2);
}

/// A stake whose activation epoch change ran in safe mode is still in the
/// pool's pending stake when the epoch number says it is active. Withdrawing it
/// must take it out of the pending stake instead of recording a withdrawal
/// against a pool balance that never received it.
#[cfg(msim)]
#[sim_test]
async fn safe_mode_pending_stake_withdraw_test() {
    use iota_test_transaction_builder::make_staking_transaction;
    use iota_types::{
        governance::StakedIota,
        iota_system_state::{IotaSystemState, advance_epoch_result_injection},
    };

    // Epoch changes are forced below, so the epoch timer must not fire on its own.
    const EPOCH_DURATION: u64 = 600_000;

    // Inject failure at epoch change 1 -> 2.
    advance_epoch_result_injection::set_override(Some((2, 3)));

    let test_cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(EPOCH_DURATION)
        // The epoch conservation check compares the storage fund with the live
        // objects' storage rebates, but a safe-mode epoch change parks the
        // epoch's storage charges in the system state's safe-mode fields
        // instead of the fund, so the staking transaction below would trip it.
        .with_node_config_overrides(vec![
            "all:expensive-safety-check-config.force-disable-epoch-iota-conservation-check=true"
                .parse()
                .unwrap(),
        ])
        .build()
        .await;
    let state = test_cluster.fullnode_handle.iota_node.state();

    // A regular epoch change first; it also migrates the system state to V2.
    test_cluster.force_new_epoch().await;
    let system_state = test_cluster.wait_for_epoch(Some(1)).await;
    assert!(!system_state.safe_mode());
    let validator_address = system_state
        .into_iota_system_state_summary()
        .iter_committee_members()
        .next()
        .unwrap()
        .iota_address;
    let pending_amounts = |system_state: IotaSystemState| {
        let summary = system_state.into_iota_system_state_summary();
        let validator = summary
            .iter_active_validators()
            .find(|validator| validator.iota_address == validator_address)
            .unwrap();
        (
            validator.pending_stake,
            validator.pending_total_iota_withdraw,
        )
    };

    // Stake during epoch 1, so the receipt records activation epoch 2.
    let sender = test_cluster
        .wallet
        .get_all_accounts_and_gas_objects()
        .await
        .unwrap()[0]
        .0;
    let staking_tx = make_staking_transaction(&test_cluster.wallet, validator_address).await;
    let effects = test_cluster.execute_transaction(staking_tx).await;
    assert_eq!(effects.created().len(), 1);
    let staked_iota = *effects.created()[0].reference();
    let principal = StakedIota::try_from(&state.get_object(&staked_iota.object_id).unwrap())
        .unwrap()
        .principal();
    assert!(principal > 0);

    // The 1 -> 2 epoch change runs in safe mode: the epoch number advances but
    // the stake is not processed into the pool.
    test_cluster.set_safe_mode_expected(true);
    test_cluster.force_new_epoch().await;
    let system_state = test_cluster.wait_for_epoch(Some(2)).await;
    assert!(system_state.safe_mode());
    assert_eq!(pending_amounts(system_state), (principal, 0));

    // Withdraw the receipt during the safe-mode epoch.
    let gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(sender)
        .await
        .unwrap()
        .unwrap();
    let gas_price = test_cluster.wallet.get_reference_gas_price().await.unwrap();
    let unstaking_tx = test_cluster.wallet.sign_transaction(
        &TestTransactionBuilder::new(sender, gas, gas_price)
            .call_unstaking(staked_iota)
            .build(),
    );
    let effects = test_cluster.execute_transaction(unstaking_tx).await;

    // Only the principal comes back, and the stake leaves the pending stake
    // instead of being recorded as a withdrawal from the pool.
    assert_eq!(effects.created().len(), 1);
    let returned_coin = effects.created()[0].reference().object_id;
    let returned_amount = state
        .get_object(&returned_coin)
        .unwrap()
        .as_coin_maybe()
        .unwrap()
        .value();
    assert_eq!(returned_amount, principal);
    let system_state = state.get_iota_system_state_object_for_testing().unwrap();
    assert_eq!(pending_amounts(system_state), (0, 0));

    // The next epoch change completes normally with the pool unchanged.
    test_cluster.set_safe_mode_expected(false);
    test_cluster.force_new_epoch().await;
    let system_state = test_cluster.wait_for_epoch(Some(3)).await;
    assert!(!system_state.safe_mode());
    assert_eq!(pending_amounts(system_state), (0, 0));
}

#[sim_test]
async fn test_authority_capabilities_invalid_signature_rejection() {
    // Test that AuthorityCapabilities signed by a random node (not a validator)
    // is rejected with a non-retryable error
    let test_cluster = TestClusterBuilder::new().build().await;

    // Create a random authority key pair that's not a validator
    let mut rng = StdRng::from_seed([0; 32]);

    let random_authority_key_pair = AuthorityKeyPair::generate(&mut rng);
    let random_authority_name: AuthorityName = random_authority_key_pair.public().into();

    // Get the current epoch store
    let epoch_store = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.state().epoch_store_for_testing());

    let config = epoch_store.protocol_config();

    // Create the capability notification
    let available_system_packages = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| {
            let state = node.state();
            async move { state.get_available_system_packages(config).await }
        })
        .await;
    let capabilities = AuthorityCapabilitiesV1::new(
        random_authority_name,
        epoch_store.get_chain_identifier().chain(),
        SupportedProtocolVersions::SYSTEM_DEFAULT.truncate_below(config.version),
        available_system_packages,
    );

    // Sign with the random key pair (not a validator)
    let signature = AuthoritySignature::new_secure(
        &IntentMessage::new(
            Intent::iota_app(IntentScope::AuthorityCapabilities),
            &capabilities,
        ),
        &epoch_store.epoch(),
        &random_authority_key_pair,
    );

    let signed_capabilities =
        SignedAuthorityCapabilitiesV1::new_from_data_and_sig(capabilities, signature);

    let request = HandleCapabilityNotificationRequestV1 {
        message: signed_capabilities,
    };

    // Try to send the capability notification
    let auth_agg = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.clone_authority_aggregator().unwrap());

    let result = auth_agg
        .send_capability_notification_to_quorum(request)
        .await;

    // Should fail with non-retryable error
    assert!(matches!(
        result,
        Err(AggregatorSendCapabilityNotificationError::NonRetryableNotification { .. })
    ));
}

#[sim_test]
async fn test_authority_capabilities_incorrect_epoch_rejection() {
    // Test that SignedAuthorityCapabilities signed with an incorrect epoch
    // is rejected by the committee
    let new_validator = ValidatorGenesisConfigBuilder::new().build(&mut UnwrapErr(SysRng));
    let new_authority_name = new_validator.authority_key_pair.public().into();
    let address = new_validator.account_key_pair.public_key().derive_address();
    let test_cluster = TestClusterBuilder::new()
        .with_validator_candidates([address])
        .build()
        .await;

    execute_add_validator_transactions(&test_cluster, &new_validator).await;
    test_cluster.force_new_epoch().await;

    // Get the current epoch store
    let epoch_store = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.state().epoch_store_for_testing());

    let config = epoch_store.protocol_config();
    let available_system_packages = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| {
            let state = node.state();
            async move { state.get_available_system_packages(config).await }
        })
        .await;
    // Create the capability notification
    let capabilities = AuthorityCapabilitiesV1::new(
        new_authority_name,
        epoch_store.get_chain_identifier().chain(),
        SupportedProtocolVersions::SYSTEM_DEFAULT.truncate_below(config.version),
        available_system_packages,
    );

    // Sign with INCORRECT epoch (use epoch 0 when we're in epoch 1)
    let wrong_epoch: EpochId = 0;
    let signature = AuthoritySignature::new_secure(
        &IntentMessage::new(
            Intent::iota_app(IntentScope::AuthorityCapabilities),
            &capabilities,
        ),
        &wrong_epoch, // Wrong epoch!
        &new_validator.authority_key_pair,
    );

    let signed_capabilities =
        SignedAuthorityCapabilitiesV1::new_from_data_and_sig(capabilities, signature);

    let request = HandleCapabilityNotificationRequestV1 {
        message: signed_capabilities,
    };

    // Try to send the capability notification
    let auth_agg = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.clone_authority_aggregator().unwrap());

    let result = auth_agg
        .send_capability_notification_to_quorum(request)
        .await;

    // Should fail with signature error due to an incorrect epoch
    assert!(matches!(
        result,
        Err(err) if matches!(&err, AggregatorSendCapabilityNotificationError::NonRetryableNotification { errors }
            if errors.iter().any(|(e, _, _)| matches!(e, IotaError::InvalidSignature { .. })))
    ));
}

async fn add_validator_candidate(
    test_cluster: &TestCluster,
    new_validator: &ValidatorGenesisConfig,
) {
    let cur_validator_candidate_count = test_cluster.fullnode_handle.iota_node.with(|node| {
        match node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap()
            .into_iota_system_state_summary()
        {
            IotaSystemStateSummary::V1(v1) => v1.validator_candidates_size,
            IotaSystemStateSummary::V2(v2) => v2.validator_candidates_size,
            _ => unimplemented!(
                "a new IotaSystemStateSummary enum variant was added and needs to be handled"
            ),
        }
    });
    let address = new_validator.account_key_pair.public_key().derive_address();
    let gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(address)
        .await
        .unwrap()
        .unwrap();

    let tx =
        TestTransactionBuilder::new(address, gas, test_cluster.get_reference_gas_price().await)
            .call_request_add_validator_candidate(
                &new_validator.to_validator_info_with_random_name().into(),
            )
            .build_and_sign(&new_validator.account_key_pair);
    test_cluster.execute_transaction(tx).await;

    // Check that the candidate can be found in the candidate table now.
    test_cluster.fullnode_handle.iota_node.with(|node| {
        let system_state = node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap();
        let system_state_summary = system_state.into_iota_system_state_summary();
        let validator_candidates_size = match system_state_summary {
            IotaSystemStateSummary::V1(v1) => v1.validator_candidates_size,
            IotaSystemStateSummary::V2(v2) => v2.validator_candidates_size,
            _ => unimplemented!(
                "a new IotaSystemStateSummary enum variant was added and needs to be handled"
            ),
        };
        assert_eq!(validator_candidates_size, cur_validator_candidate_count + 1);
    });
}

async fn execute_remove_validator_tx(test_cluster: &TestCluster, handle: &IotaNodeHandle) {
    let cur_pending_removals = test_cluster.fullnode_handle.iota_node.with(|node| {
        match node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap()
            .into_iota_system_state_summary()
        {
            IotaSystemStateSummary::V1(v1) => v1.pending_removals,
            IotaSystemStateSummary::V2(v2) => v2.pending_removals,
            _ => unimplemented!(
                "a new IotaSystemStateSummary enum variant was added and needs to be handled"
            ),
        }
        .len()
    });

    let address = handle.with(|node| node.get_config().iota_address());
    let gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(address)
        .await
        .unwrap()
        .unwrap();

    let rgp = test_cluster.get_reference_gas_price().await;
    let tx = handle.with(|node| {
        TestTransactionBuilder::new(address, gas, rgp)
            .call_request_remove_validator()
            .build_and_sign(node.get_config().account_key_pair.keypair())
    });
    test_cluster.execute_transaction(tx).await;

    // Check that the validator can be found in the removal list now.
    test_cluster.fullnode_handle.iota_node.with(|node| {
        let system_state = node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap();
        let pending_removals = match system_state.into_iota_system_state_summary() {
            IotaSystemStateSummary::V1(v1) => v1.pending_removals,
            IotaSystemStateSummary::V2(v2) => v2.pending_removals,
            _ => unimplemented!(
                "a new IotaSystemStateSummary enum variant was added and needs to be handled"
            ),
        };
        assert_eq!(pending_removals.len(), cur_pending_removals + 1);
    });
}

/// Execute a sequence of transactions to add a validator, including adding
/// candidate, adding stake and activate the validator.
/// It does not however trigger reconfiguration yet.
async fn execute_add_validator_transactions(
    test_cluster: &TestCluster,
    new_validator: &ValidatorGenesisConfig,
) {
    let pending_active_count = test_cluster.fullnode_handle.iota_node.with(|node| {
        let system_state = node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap();
        system_state
            .get_pending_active_validators(node.state().get_object_store().as_ref())
            .unwrap()
            .len()
    });
    add_validator_candidate(test_cluster, new_validator).await;

    let address = new_validator.account_key_pair.public_key().derive_address();
    let min_validator_joining_stake = test_cluster.protocol_config().min_validator_joining_stake();
    // Pick coins by balance, not page order, so the coins a later join needs
    // to stake are neither staked early nor spent on gas.
    let coins = test_cluster.wallet.gas_objects(address).await.unwrap();
    let stake_coin = coins
        .iter()
        .filter(|(balance, _)| *balance >= min_validator_joining_stake)
        .min_by_key(|(balance, _)| *balance)
        .expect("the validator address must own a coin covering the joining stake")
        .1
        .object_ref();
    let gas = coins
        .iter()
        .filter(|(_, coin)| coin.object_id != stake_coin.object_id)
        .max_by_key(|(balance, _)| *balance)
        .expect("the validator address must own a coin to pay for gas")
        .1
        .object_ref();

    let rgp = test_cluster.get_reference_gas_price().await;
    let stake_tx = TestTransactionBuilder::new(address, gas, rgp)
        .call_staking(stake_coin, address)
        .build_and_sign(&new_validator.account_key_pair);
    test_cluster.execute_transaction(stake_tx).await;

    let gas = test_cluster
        .wallet
        .get_object_ref(gas.object_id)
        .await
        .unwrap();
    let tx = TestTransactionBuilder::new(address, gas, rgp)
        .call_request_add_validator()
        .build_and_sign(&new_validator.account_key_pair);
    test_cluster.execute_transaction(tx).await;

    // Check that we can get the pending validator from 0x5.
    test_cluster.fullnode_handle.iota_node.with(|node| {
        let system_state = node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap();
        let pending_active_validators = system_state
            .get_pending_active_validators(node.state().get_object_store().as_ref())
            .unwrap();
        assert_eq!(pending_active_validators.len(), pending_active_count + 1);
        assert_eq!(
            pending_active_validators[pending_active_validators.len() - 1].iota_address,
            address
        );
    });
}

/// With `enable_pcool_flow`, a validator that is down while its
/// epoch ends, and restarts with the end of
/// that epoch more than `max_checkpoints_ahead_of_execution` checkpoints
/// ahead, still reaches the network's epoch. Its own consensus can no longer
/// build the rest of the epoch, so it needs the summary that ends the epoch
/// to fall back to executing synced checkpoints.
#[sim_test]
async fn validator_far_behind_catches_up_across_epoch_end() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(15_000)
        .build()
        .await;
    let lagging = test_cluster.get_validator_pubkeys()[0];

    test_cluster.stop_node(&lagging);
    let target_epoch = test_cluster.wait_for_epoch(Some(2)).await.epoch();

    test_cluster
        .swarm
        .node(&lagging)
        .unwrap()
        .config()
        .p2p_config
        .state_sync
        .get_or_insert_with(Default::default)
        .max_checkpoints_ahead_of_execution = std::num::NonZeroU64::new(2);
    test_cluster.start_node(&lagging).await;

    let handle = test_cluster
        .swarm
        .node(&lagging)
        .unwrap()
        .get_node_handle()
        .unwrap();
    test_cluster
        .wait_for_epoch_on_node(&handle, Some(target_epoch), Duration::from_secs(120))
        .await;
}

/// With `enable_pcool_flow`, a validator killed after it certified its epoch's
/// last checkpoint and marked it synced, but before it executed it, recovers
/// on restart and reaches the next epochs. The transactions of its unexecuted
/// checkpoints exist only in memory, so it has to replay its consensus commits
/// and rebuild those checkpoints.
///
/// The test kills whichever validator marks the first epoch's last checkpoint
/// synced before any other. Peers report only checkpoints they have marked
/// synced, so that validator must have built and certified it itself.
#[cfg(msim)]
#[sim_test]
async fn validator_restarted_after_certifying_epoch_end_reaches_next_epoch() {
    use std::sync::OnceLock;

    use iota_macros::register_fail_point;

    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(10_000)
        .build()
        .await;
    // Each validator as its simulator node id, its name, and a weak reference
    // to its state that does not keep its store alive.
    let validators: Vec<_> = test_cluster
        .get_validator_pubkeys()
        .into_iter()
        .map(|name| {
            test_cluster
                .swarm
                .node(&name)
                .unwrap()
                .get_node_handle()
                .unwrap()
                .with(|node| {
                    (
                        iota_simulator::current_simnode_id(),
                        name,
                        Arc::downgrade(&node.state()),
                    )
                })
        })
        .collect();
    // The validator killed, and whether it had built the checkpoint.
    let killed: Arc<OnceLock<(AuthorityName, bool)>> = Default::default();
    {
        let killed = killed.clone();
        register_fail_point("synced-end-of-epoch-checkpoint", move || {
            if killed.get().is_some() {
                return;
            }
            let sim_id = iota_simulator::current_simnode_id();
            let Some((_, name, state)) = validators.iter().find(|(id, ..)| *id == sim_id) else {
                return;
            };
            let built = state.upgrade().is_some_and(|state| {
                let store = state.get_checkpoint_store();
                store
                    .get_epoch_last_checkpoint_seq_number(0)
                    .unwrap()
                    .is_some_and(|last| {
                        store
                            .get_locally_computed_checkpoint(last)
                            .unwrap()
                            .is_some()
                    })
            });
            if killed.set((*name, built)).is_ok() {
                iota_simulator::task::kill_current_node(None);
            }
        });
    }
    let (crashed, built) = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(&killed) = killed.get() {
                return killed;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("a validator should mark the first epoch's last checkpoint synced");
    assert!(
        built,
        "the validator killed should have built the checkpoint"
    );

    // The simulator restarts a killed node on its own; stop and start it
    // explicitly to get a handle to the new instance.
    test_cluster.stop_node(&crashed);
    test_cluster.start_node(&crashed).await;
    let handle = test_cluster
        .swarm
        .node(&crashed)
        .unwrap()
        .get_node_handle()
        .unwrap();
    test_cluster
        .wait_for_epoch_on_node(&handle, Some(2), Duration::from_secs(120))
        .await;
}

/// Every validator's `tallying_rule_global_score` in the epoch-end
/// `ValidatorEpochInfoEventV1` must be the score the scoreboard holds for that
/// validator. The scoreboard is indexed by consensus authority index
/// (authority-name order) while Move reads the change-epoch `scores` vector by
/// `committee_members` position. The two orders agree for a genesis committee
/// but not after a join, unless the new key sorts last: Move appends the new
/// validator last, while its consensus index follows its authority key. The
/// test gives the new validator a key that sorts first, so its consensus index
/// and its `committee_members` position differ, and asserts that before it
/// injects the misbehavior reports. After the next epoch change, the published
/// scores must match the scoreboard validator by validator. If the node builds
/// the vector in consensus order instead, the new validator's zero score is
/// published for the genesis validator at `committee_members` position 0.
#[sim_test]
async fn test_validator_scores_reach_their_validator_after_join() {
    let mut rng = UnwrapErr(SysRng);
    let new_validator = ValidatorGenesisConfigBuilder::new()
        .with_authority_key_pair(authority_key_pair_sorting_first(&mut rng))
        .build(&mut rng);
    let new_authority_name: AuthorityName = new_validator.authority_key_pair.public().into();
    let new_validator_address = new_validator.account_key_pair.public_key().derive_address();

    let mut test_cluster = TestClusterBuilder::new()
        .with_validator_candidates([new_validator_address])
        .enable_fullnode_events()
        .build()
        .await;
    assert!(
        test_cluster
            .protocol_config()
            .pass_calculated_validator_scores_to_advance_epoch(),
        "the change-epoch transaction must carry the scoreboard's scores"
    );

    execute_add_validator_transactions(&test_cluster, &new_validator).await;
    let new_validator_handle = test_cluster.spawn_new_validator(new_validator).await;

    // Joining takes two epochs: activation first, committee membership once
    // the new validator has announced its capabilities.
    test_cluster.force_new_epoch().await;
    test_cluster.force_new_epoch().await;

    let (consensus_order, move_order) = new_validator_handle.with(|node| {
        let epoch_store = node.state().epoch_store_for_testing();
        assert!(node.state().is_committee_validator(&epoch_store));
        let consensus_order: Vec<AuthorityName> =
            epoch_store.committee().names().copied().collect();
        let move_order: Vec<(AuthorityName, Address)> = epoch_store
            .epoch_start_state()
            .committee_validators()
            .iter()
            .map(|validator| (validator.authority_name(), validator.iota_address))
            .collect();
        (consensus_order, move_order)
    });
    let committee_size = consensus_order.len();
    let newcomer_index = consensus_order
        .iter()
        .position(|name| *name == new_authority_name)
        .unwrap();
    let newcomer_position = move_order
        .iter()
        .position(|(name, _)| *name == new_authority_name)
        .unwrap();
    assert_eq!(
        newcomer_position,
        committee_size - 1,
        "a validator that joins after genesis is appended to active_validators"
    );
    assert_ne!(
        newcomer_index, newcomer_position,
        "the newcomer's key must not sort last, or both orders coincide"
    );

    let handles = test_cluster.swarm.validator_node_handles();
    assert_eq!(handles.len(), committee_size);

    // A second zero would hide the newcomer's.
    test_cluster
        .wait_for_committed_header_of_each_committee_member(2)
        .await;

    // Give the newcomer a zero score on every validator the way real reports
    // would: each committee member reports three equivocations at the
    // newcomer's consensus index, more than any scorer version lets through.
    let epoch_stores: Vec<_> = handles
        .iter()
        .map(|handle| {
            handle.with(|node| {
                let epoch_store = node.state().epoch_store_for_testing().clone();
                assert_eq!(epoch_store.epoch(), 2);
                let committee = epoch_store.committee().clone();
                let scorer_version = epoch_store.protocol_config().scorer_version_as_option();
                for reporter in committee.names() {
                    let report = equivocation_report(
                        *reporter,
                        committee_size,
                        newcomer_index,
                        scorer_version,
                    );
                    epoch_store.process_misbehavior_report_for_testing(
                        committee.authority_index(reporter).unwrap(),
                        &report,
                    );
                }
                epoch_store
            })
        })
        .collect();

    test_cluster.force_new_epoch().await;

    // Scorer 3 fixes the scores only when EndOfPublish reaches a quorum, so
    // read them once the epoch has ended, from the validators that built its
    // last checkpoint: building it needs those scores. A validator that synced
    // it instead may never have reached that commit.
    let mut scoreboard: Option<Vec<u64>> = None;
    for (handle, epoch_store) in handles.iter().zip(&epoch_stores) {
        let built_last_checkpoint = handle.with(|node| {
            let state = node.state();
            let store = state.get_checkpoint_store();
            store
                .get_epoch_last_checkpoint_seq_number(2)
                .unwrap()
                .is_some_and(|last| {
                    store
                        .get_locally_computed_checkpoint(last)
                        .unwrap()
                        .is_some()
                })
        });
        if !built_last_checkpoint {
            continue;
        }
        let scores = epoch_store.current_scores_for_testing();
        match &scoreboard {
            None => scoreboard = Some(scores),
            Some(previous) => assert_eq!(previous, &scores, "validators disagree on scores"),
        }
    }
    let scoreboard = scoreboard.expect("a validator must have built the epoch's last checkpoint");
    for (index, score) in scoreboard.iter().enumerate() {
        assert_eq!(
            *score == 0,
            index == newcomer_index,
            "scoreboard {scoreboard:?} must be zero only at the newcomer's index {newcomer_index}"
        );
    }

    let published = validator_epoch_scores(&test_cluster, 3).await;
    assert_eq!(
        published.len(),
        committee_size,
        "one event per committee member"
    );
    let mut rows = vec![format!(
        "{:<13}  {:<15}  {:<13}  {:>10}  {:>9}",
        "Move position", "consensus index", "validator", "scoreboard", "published"
    )];
    let mut wrong = 0;
    for (position, (name, address)) in move_order.iter().enumerate() {
        let index = consensus_order.iter().position(|n| n == name).unwrap();
        let expected = scoreboard[index];
        let score = published.get(address).copied();
        if score != Some(expected) {
            wrong += 1;
        }
        rows.push(format!(
            "{position:<13}  {index:<15}  {:<13}  {expected:>10}  {:>9}",
            name.concise().to_string(),
            score.map_or("missing".to_string(), |score| score.to_string()),
        ));
    }
    assert!(
        wrong == 0,
        "{wrong} of {committee_size} published scores differ from the scoreboard; \
         the newcomer {} has consensus index {newcomer_index} and Move position \
         {newcomer_position}\n{}",
        new_authority_name.concise(),
        rows.join("\n"),
    );
}

/// The other validators keep closing epochs after a validator sets an IPv6
/// address as its next-epoch primary address.
#[sim_test]
async fn epochs_close_with_an_ipv6_primary_address() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;
    let ipv6_validator = test_cluster
        .swarm
        .validator_node_handles()
        .into_iter()
        .next()
        .unwrap();
    let validator_address = ipv6_validator.with(|node| node.get_config().iota_address());
    let gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(validator_address)
        .await
        .unwrap()
        .unwrap();
    let rgp = test_cluster.get_reference_gas_price().await;
    let ipv6_address = "/ip6/::1/udp/8081";
    let tx = ipv6_validator.with(|node| {
        TestTransactionBuilder::new(validator_address, gas, rgp)
            .move_call(
                ObjectId::SYSTEM,
                Identifier::IOTA_SYSTEM_MODULE.as_str(),
                "update_validator_next_epoch_primary_address",
                vec![
                    CallArg::IOTA_SYSTEM_MUTABLE,
                    CallArg::Pure(bcs::to_bytes(ipv6_address.as_bytes()).unwrap()),
                ],
            )
            .build_and_sign(node.get_config().account_key_pair.keypair())
    });
    test_cluster.execute_transaction(tx).await;

    // The simulator has no IPv6 sockets, so this validator cannot bind its
    // consensus server at the new address. The other three hold a quorum.
    let name = ipv6_validator.with(|node| node.state().name);
    test_cluster.stop_node(&name);
    let running: Vec<_> = test_cluster
        .swarm
        .validator_nodes()
        .filter(|node| node.name() != name)
        .map(|node| node.get_node_handle().unwrap())
        .collect();

    for epoch in 1..=2 {
        for handle in &running {
            handle
                .with_async(|node| async move { node.close_epoch_for_testing().await.unwrap() })
                .await;
        }
        // `close_epoch_for_testing` closes the epoch of the current epoch store,
        // so wait for every validator to swap in the new one.
        for handle in &running {
            timeout(Duration::from_secs(60), async {
                while handle.with(|node| node.state().epoch_store_for_testing().epoch()) < epoch {
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
        }
        if epoch == 1 {
            let primary_address = running[0].with(|node| {
                node.state()
                    .get_iota_system_state_object_for_testing()
                    .unwrap()
                    .into_iota_system_state_summary()
                    .iter_committee_members()
                    .find(|validator| validator.iota_address == validator_address)
                    .unwrap()
                    .primary_address
                    .clone()
            });
            assert_eq!(primary_address, ipv6_address);
        }
    }
}

/// Generates an authority key pair whose public key sorts below almost every
/// other one: the first byte of a compressed BLS12-381 public key is `0x80`
/// only for about the lowest two percent of the key space.
fn authority_key_pair_sorting_first<R: rand::CryptoRng>(rng: &mut R) -> AuthorityKeyPair {
    loop {
        let (_, key_pair): (_, AuthorityKeyPair) = get_key_pair_from_rng(rng);
        let name = AuthorityPublicKeyBytes::from(key_pair.public());
        let bytes: &[u8] = name.as_ref();
        if bytes[0] == 0x80 && bytes[1] < 0x40 {
            return key_pair;
        }
    }
}

/// A report from `reporter` that observes three equivocations by the authority
/// at consensus index `offender` and nothing else, in the wire format of
/// `scorer_version`.
fn equivocation_report(
    reporter: AuthorityName,
    committee_size: usize,
    offender: usize,
    scorer_version: Option<u16>,
) -> VersionedMisbehaviorReport {
    let zeros = || vec![0; committee_size];
    let mut equivocations = zeros();
    equivocations[offender] = 3;
    match scorer_version {
        Some(2) | Some(3) => VersionedMisbehaviorReport::new_v2(
            reporter,
            0,
            MisbehaviorObservationsV2 {
                faulty_blocks_provable: zeros(),
                faulty_blocks_unprovable: zeros(),
                missing_proposals: zeros(),
                equivocations,
                invalid_bundle_parts: zeros(),
            },
        ),
        _ => VersionedMisbehaviorReport::new_v1(
            reporter,
            0,
            MisbehaviorObservationsV1 {
                faulty_blocks_provable: zeros(),
                faulty_blocks_unprovable: zeros(),
                missing_proposals: zeros(),
                equivocations,
            },
        ),
    }
}

/// The `tallying_rule_global_score` of every `ValidatorEpochInfoEventV1`
/// emitted for `epoch`, by validator address, as the fullnode serves them.
async fn validator_epoch_scores(
    test_cluster: &TestCluster,
    epoch: EpochId,
) -> BTreeMap<Address, u64> {
    let events = test_cluster
        .iota_client()
        .event_api()
        .query_events(
            EventFilter::MoveEventType(
                "0x3::validator_set::ValidatorEpochInfoEventV1"
                    .parse()
                    .unwrap(),
            ),
            None,
            Some(50),
            true,
        )
        .await
        .unwrap();
    events
        .data
        .iter()
        .filter(|event| json_u64(&event.parsed_json["epoch"]) == epoch)
        .map(|event| {
            let address = event.parsed_json["validator_address"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            (
                address,
                json_u64(&event.parsed_json["tallying_rule_global_score"]),
            )
        })
        .collect()
}

/// A Move `u64` in event JSON, which the RPC renders as a string.
fn json_u64(value: &serde_json::Value) -> u64 {
    match value {
        serde_json::Value::String(number) => number.parse().unwrap(),
        other => other.as_u64().unwrap(),
    }
}
