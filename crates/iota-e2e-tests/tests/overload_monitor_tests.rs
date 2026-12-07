// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

// Tests that overload monitor only starts on validators.
#[cfg(msim)]
mod simtests {
    use std::{
        num::NonZeroUsize,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use iota_config::node::AuthorityOverloadConfig;
    use iota_core::{
        authority::AuthorityState, authority_client::NetworkAuthorityClient,
        consensus_handler::SequencedConsensusTransactionKey,
        transaction_orchestrator::TransactionOrchestrator,
    };
    use iota_macros::{register_fail_point, sim_test};
    use iota_protocol_config::ProtocolConfig;
    use iota_sdk_types::{Address, ExecutionStatus};
    use iota_swarm_config::{genesis_config::AccountConfig, network_config_builder::ConfigBuilder};
    use iota_test_transaction_builder::{TestTransactionBuilder, make_transfer_iota_transaction};
    use iota_types::{
        base_types::AuthorityName,
        effects::TransactionEffectsAPI,
        messages_consensus::{ConsensusTransaction, ConsensusTransactionKey},
        quorum_driver_types::{
            ExecuteTransactionRequestType, ExecuteTransactionRequestV1, QuorumDriverError,
        },
        transaction::TransactionEnvelope,
    };
    use test_cluster::{TestCluster, TestClusterBuilder};

    fn make_socket_addr() -> std::net::SocketAddr {
        std::net::SocketAddr::new([127, 0, 0, 1].into(), 0)
    }

    fn fullnode_orchestrator(
        test_cluster: &TestCluster,
    ) -> Arc<TransactionOrchestrator<NetworkAuthorityClient>> {
        test_cluster
            .fullnode_handle
            .iota_node
            .with(|node| node.transaction_orchestrator())
            .expect("the fullnode runs a transaction orchestrator")
    }

    async fn execute(
        orchestrator: &TransactionOrchestrator<NetworkAuthorityClient>,
        transaction: TransactionEnvelope,
        request_type: ExecuteTransactionRequestType,
    ) -> Result<(), QuorumDriverError> {
        orchestrator
            .execute_transaction_block(
                ExecuteTransactionRequestV1::new(transaction),
                request_type,
                Some(make_socket_addr()),
            )
            .await
            .map(|_| ())
    }

    /// Waits until every validator has recorded `percentage` as the last
    /// overload notification of `authority`.
    async fn wait_for_overload_notification(
        states: &[Arc<AuthorityState>],
        authority: AuthorityName,
        percentage: u8,
    ) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !states.iter().all(|state| {
                state
                    .epoch_store_for_testing()
                    .load_overload_notification(&authority)
                    .unwrap()
                    == percentage
            }) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("validators did not record the overload notification {percentage} in time")
        });
    }

    fn quorum_load_shedding_percentages(states: &[Arc<AuthorityState>]) -> Vec<u8> {
        states
            .iter()
            .map(|state| {
                state
                    .epoch_store_for_testing()
                    .get_quorum_load_shedding_percentage()
                    .unwrap()
            })
            .collect()
    }

    /// A validator's local overload is broadcast through consensus. Once a
    /// quorum reports full overload, every user transaction is dropped after
    /// consensus, and the fullnode reports the overload to the client with a
    /// retry hint. A retry of the same transaction succeeds once the
    /// overload clears.
    #[sim_test]
    async fn local_overload_is_broadcast_and_shed_after_consensus() {
        telemetry_subscribers::init_for_testing();

        let test_cluster = TestClusterBuilder::new()
            .with_authority_overload_config(AuthorityOverloadConfig {
                // Keeps the overload monitor from replacing the overload this
                // test sets.
                max_load_shedding_percentage: 0,
                overload_monitor_interval: Duration::from_secs(1),
                // Keeps admission from shedding the local overload, so the
                // transactions reach consensus and are shed there.
                check_system_overload_at_signing: false,
                ..Default::default()
            })
            .build()
            .await;
        let orchestrator = fullnode_orchestrator(&test_cluster);
        let states: Vec<_> = test_cluster
            .swarm
            .validator_node_handles()
            .iter()
            .map(|handle| handle.with(|node| node.state()))
            .collect();

        states[0].overload_info.set_overload(40);
        wait_for_overload_notification(&states, states[0].name, 40).await;
        assert_eq!(
            quorum_load_shedding_percentages(&states),
            vec![0; states.len()]
        );
        let transaction = make_transfer_iota_transaction(&test_cluster.wallet, None, None).await;
        execute(
            &orchestrator,
            transaction,
            ExecuteTransactionRequestType::WaitForLocalExecution,
        )
        .await
        .expect("one overloaded validator is below the quorum, so nothing is shed");

        for state in &states {
            state.overload_info.set_overload(100);
        }
        for state in &states {
            wait_for_overload_notification(&states, state.name, 100).await;
        }
        assert_eq!(
            quorum_load_shedding_percentages(&states),
            vec![100; states.len()]
        );
        let transaction = make_transfer_iota_transaction(&test_cluster.wallet, None, None).await;
        let error = execute(
            &orchestrator,
            transaction.clone(),
            ExecuteTransactionRequestType::WaitForEffectsCert,
        )
        .await
        .expect_err("every user transaction is shed at a quorum percentage of 100");
        assert!(
            matches!(error, QuorumDriverError::SystemOverloadRetryAfter { .. }),
            "expected SystemOverloadRetryAfter, got {error:?}"
        );
        for state in &states {
            assert!(
                state
                    .metrics
                    .consensus_handler_load_shedding_dropped_transactions
                    .get()
                    > 0
            );
        }

        for state in &states {
            state.overload_info.clear_overload();
        }
        for state in &states {
            wait_for_overload_notification(&states, state.name, 0).await;
        }
        execute(
            &orchestrator,
            transaction,
            ExecuteTransactionRequestType::WaitForLocalExecution,
        )
        .await
        .expect("the shed transaction succeeds on retry once the overload clears");
    }

    /// Execution-worker congestion control schedules one transfer per commit,
    /// so most of a batch of transfers waits deferred when every validator
    /// starts to report full overload. A transaction that is new in a commit
    /// is then dropped after consensus, while every deferred transfer is
    /// still executed: load shedding does not reach deferred transactions.
    #[sim_test]
    async fn deferred_transactions_are_not_shed() {
        const TRANSFERS: usize = 60;
        const GAS_COIN_BALANCE: u64 = 1_000_000_000;

        telemetry_subscribers::init_for_testing();
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_max_concurrent_execution_workers_for_testing(1);
            config.set_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing(1);
            config.set_max_congestion_limit_overshoot_per_commit_for_testing(0);
            // No transfer waits long enough to be cancelled.
            config
                .set_max_deferral_rounds_for_congestion_control_for_testing(10 * TRANSFERS as u64);
            config
        });
        let test_cluster = TestClusterBuilder::new()
            .with_accounts(vec![AccountConfig {
                address: None,
                gas_amounts: vec![GAS_COIN_BALANCE; TRANSFERS + 1],
            }])
            .with_authority_overload_config(AuthorityOverloadConfig {
                // Keeps the overload monitor from replacing the overload this
                // test sets.
                max_load_shedding_percentage: 0,
                overload_monitor_interval: Duration::from_secs(1),
                // Keeps admission from shedding the local overload, so the
                // late transfer reaches consensus and is shed there.
                check_system_overload_at_signing: false,
                ..Default::default()
            })
            .build()
            .await;
        let orchestrator = fullnode_orchestrator(&test_cluster);
        let states: Vec<_> = test_cluster
            .swarm
            .validator_node_handles()
            .iter()
            .map(|handle| handle.with(|node| node.state()))
            .collect();

        // One transfer per gas coin, so that no transfer waits for another.
        let sender = test_cluster.get_address_0();
        let gas_price = test_cluster.get_reference_gas_price().await;
        let mut gas_coins = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let gas_coins = test_cluster.wallet.gas_objects(sender).await.unwrap();
                if gas_coins.len() > TRANSFERS {
                    return gas_coins;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("the fullnode must list the gas coins of the genesis account")
        .into_iter()
        .map(|(_, gas_coin)| {
            test_cluster.sign_transaction(
                &TestTransactionBuilder::new(sender, gas_coin.object_ref(), gas_price)
                    .transfer_iota(Some(1), Address::random())
                    .build(),
            )
        });
        let late_transfer = gas_coins.next().unwrap();
        let transfers: Vec<_> = gas_coins.collect();
        let digests: Vec<_> = transfers
            .iter()
            .map(|transfer| *transfer.digest())
            .collect();
        let executions: Vec<_> = transfers
            .into_iter()
            .map(|transfer| {
                let orchestrator = orchestrator.clone();
                tokio::spawn(async move {
                    execute(
                        &orchestrator,
                        transfer,
                        ExecuteTransactionRequestType::WaitForEffectsCert,
                    )
                    .await
                })
            })
            .collect();
        // Every transfer is sequenced, scheduled or deferred, before the
        // validators start to shed: a transfer sequenced later would be new
        // in its commit and shed.
        let sequenced: Vec<_> = digests
            .iter()
            .map(|digest| {
                SequencedConsensusTransactionKey::External(
                    ConsensusTransactionKey::UserTransaction(*digest),
                )
            })
            .collect();
        tokio::time::timeout(Duration::from_secs(60), async {
            for state in &states {
                state
                    .epoch_store_for_testing()
                    .consensus_messages_processed_notify(sequenced.clone())
                    .await
                    .unwrap();
            }
        })
        .await
        .expect("the validators must sequence every transfer");
        let holds_deferred_transactions = |state: &Arc<AuthorityState>| {
            !state
                .epoch_store_for_testing()
                .deferred_transactions_empty()
        };

        for state in &states {
            state.overload_info.set_overload(100);
        }
        for state in &states {
            wait_for_overload_notification(&states, state.name, 100).await;
        }
        assert_eq!(
            quorum_load_shedding_percentages(&states),
            vec![100; states.len()]
        );
        assert!(
            states.iter().all(holds_deferred_transactions),
            "transfers must still wait deferred when the validators start to shed"
        );
        let error = execute(
            &orchestrator,
            late_transfer.clone(),
            ExecuteTransactionRequestType::WaitForEffectsCert,
        )
        .await
        .expect_err("a transaction new in a commit is shed at a quorum percentage of 100");
        assert!(
            matches!(error, QuorumDriverError::SystemOverloadRetryAfter { .. }),
            "expected SystemOverloadRetryAfter, got {error:?}"
        );

        for (digest, execution) in digests.iter().zip(executions) {
            execution.await.unwrap().unwrap_or_else(|error| {
                panic!("the deferred transfer {digest} was not executed: {error:?}")
            });
        }
        assert_eq!(
            quorum_load_shedding_percentages(&states),
            vec![100; states.len()],
            "the validators must shed for as long as the deferred transfers take"
        );
        tokio::time::timeout(Duration::from_secs(60), async {
            while !states.iter().all(|state| {
                digests
                    .iter()
                    .all(|digest| state.is_tx_already_executed(digest))
            }) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("every validator must execute every deferred transfer");
        for state in &states {
            for digest in &digests {
                let effects = state
                    .get_transaction_cache_reader()
                    .get_executed_effects(digest)
                    .unwrap();
                assert!(
                    matches!(effects.status(), ExecutionStatus::Success),
                    "the deferred transfer {digest} failed: {:?}",
                    effects.status()
                );
            }
            assert!(
                state
                    .metrics
                    .consensus_handler_congested_transactions
                    .with_label_values(&["execution_worker_congestion"])
                    .get()
                    > 0,
                "the transfers must have been deferred for execution-worker congestion"
            );
            assert!(
                state
                    .metrics
                    .consensus_handler_load_shedding_dropped_transactions
                    .get()
                    > 0
            );
        }

        for state in &states {
            state.overload_info.clear_overload();
        }
        for state in &states {
            wait_for_overload_notification(&states, state.name, 0).await;
        }
        execute(
            &orchestrator,
            late_transfer,
            ExecuteTransactionRequestType::WaitForLocalExecution,
        )
        .await
        .expect("the shed transaction succeeds on retry once the overload clears");
    }

    /// A validator stops with an overload notification still to be sequenced
    /// and restarts without overload. The notification is sequenced after the
    /// restart, and the validator replaces it with its local percentage.
    #[sim_test]
    async fn overload_notification_pending_at_a_restart_is_replaced() {
        telemetry_subscribers::init_for_testing();

        let test_cluster = TestClusterBuilder::new()
            .with_authority_overload_config(AuthorityOverloadConfig {
                // Keeps the overload monitor from setting an overload.
                max_load_shedding_percentage: 0,
                // Leaves the pending notification recorded for long enough
                // after the restart to be observed.
                overload_monitor_interval: Duration::from_secs(30),
                ..Default::default()
            })
            .build()
            .await;
        let restarted = test_cluster.swarm.validator_node_handles()[0].with(|node| {
            let state = node.state();
            state
                .epoch_store_for_testing()
                .insert_pending_consensus_transactions(
                    &[ConsensusTransaction::new_overload_notification_v1(
                        state.name, 70,
                    )],
                    None,
                )
                .unwrap();
            state.name
        });

        test_cluster.stop_node(&restarted);
        // The stopped node releases its store asynchronously; reopening too
        // early trips the RocksDB lock.
        tokio::time::sleep(Duration::from_secs(10)).await;
        test_cluster.start_node(&restarted).await;
        let states: Vec<_> = test_cluster
            .swarm
            .validator_node_handles()
            .iter()
            .map(|handle| handle.with(|node| node.state()))
            .collect();

        wait_for_overload_notification(&states, restarted, 70).await;
        wait_for_overload_notification(&states, restarted, 0).await;
    }

    /// With the consensus queue of every validator at its limit, admission
    /// rejects every submission, and the fullnode keeps retrying until it
    /// reports the overload to the client.
    #[sim_test]
    async fn full_consensus_queue_is_reported_to_the_client_as_overload() {
        telemetry_subscribers::init_for_testing();

        let mut network_config = ConfigBuilder::new_with_temp_dir()
            .committee_size(NonZeroUsize::new(4).unwrap())
            .build();
        for config in &mut network_config.validator_configs {
            config
                .consensus_config
                .as_mut()
                .expect("validators have a consensus config")
                .max_pending_transactions = Some(0);
        }
        let test_cluster = TestClusterBuilder::new()
            .set_network_config(network_config)
            .build()
            .await;
        let orchestrator = fullnode_orchestrator(&test_cluster);
        let total_stake = test_cluster
            .swarm
            .validator_node_handles()
            .first()
            .expect("the cluster has validators")
            .with(|node| node.state().clone_committee_for_testing().total_votes());

        let transaction = make_transfer_iota_transaction(&test_cluster.wallet, None, None).await;
        let error = execute(
            &orchestrator,
            transaction,
            ExecuteTransactionRequestType::WaitForEffectsCert,
        )
        .await
        .expect_err("every validator rejects the transaction at admission");
        assert!(
            matches!(
                &error,
                QuorumDriverError::SystemOverload { overloaded_stake, errors }
                    if *overloaded_stake == total_stake
                        && errors.iter().all(|(error, _, _)| error
                            .to_string()
                            .contains("too many transactions pending in consensus"))
            ),
            "expected SystemOverload from the full stake, got {error:?}"
        );
        // The driver counts every failed attempt, so more than one means the
        // fullnode retried.
        let failed_attempts: f64 = test_cluster
            .fullnode_handle
            .iota_node
            .with(|node| node.gather_metrics())
            .iter()
            .filter(|family| family.name() == "transaction_driver_drive_transaction_errors")
            .flat_map(|family| family.get_metric())
            .map(|metric| metric.get_counter().value())
            .sum();
        assert!(
            failed_attempts >= 2.0,
            "the fullnode returned after {failed_attempts} attempts without retrying"
        );
    }

    #[sim_test]
    async fn overload_monitor_in_different_nodes() {
        telemetry_subscribers::init_for_testing();

        // Uses a fail point to count the number of nodes that start overload monitor.
        let counter: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();
        register_fail_point("starting_overload_monitor", move || {
            counter_clone.fetch_add(1, Ordering::SeqCst);
        });

        // Creates a cluster, and tests that number of nodes with overload monitor is
        // equal to the number of validators.
        let test_cluster = TestClusterBuilder::new().build().await;
        let nodes_with_overload_monitor = counter.load(Ordering::SeqCst);
        assert_eq!(
            nodes_with_overload_monitor,
            test_cluster.swarm.validator_node_handles().len()
        );

        // Tests (indirectly) that fullnodes don't run overload monitor.
        assert!(
            test_cluster.swarm.all_nodes().collect::<Vec<_>>().len() > nodes_with_overload_monitor
        );
    }
}

// TODO: move other overload relate tests from execution_driver_tests.rs to
// here.
