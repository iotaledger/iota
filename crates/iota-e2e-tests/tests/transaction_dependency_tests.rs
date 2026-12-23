// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! A transaction with a transaction dependency input runs its commands only if
//! the transaction it names succeeded in the current epoch. Every transaction
//! here goes through the fullnode's transaction orchestrator, the path a
//! client's request takes.

use std::{net::SocketAddr, time::Duration};

use iota_core::authority_client::validator::ValidatorAPI;
use iota_macros::sim_test;
use iota_sdk_types::{
    Address, ExecutionError, ExecutionStatus, Input, InputSharedObject, TransactionDigest,
    TransactionEffects, TransactionKind,
};
use iota_test_transaction_builder::{
    TestTransactionBuilder, publish_basics_package_and_make_counter,
};
use iota_types::{
    effects::TransactionEffectsAPI,
    error::{IotaError, UserInputError},
    transaction::{TransactionAPI, TransactionEnvelope},
};
use test_cluster::{TestCluster, TestClusterBuilder, override_pcool_flow};

/// How long a submission may take before the test counts it as never
/// executing.
const SUBMISSION_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the test waits for a submission that must not execute. Shorter
/// than the drivers' own timeout, so they are still retrying it when the test
/// stops waiting.
const NOT_EXECUTED_TIMEOUT: Duration = Duration::from_secs(10);

/// The balance of each fresh gas coin, in NANOS.
const GAS_COIN_AMOUNT: u64 = 10_000_000_000;

fn current_epoch(cluster: &TestCluster) -> u64 {
    cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.state().epoch_store_for_testing().epoch())
}

/// Signs a transfer of `amount` to a fresh address, paid with a fresh gas
/// coin, depending on `dependency` when given. `u64::MAX` fails at execution
/// for an insufficient balance.
async fn signed(
    cluster: &TestCluster,
    amount: u64,
    dependency: Option<TransactionDigest>,
) -> TransactionEnvelope {
    let sender = cluster.get_address_0();
    let rgp = cluster.get_reference_gas_price().await;
    let gas = cluster
        .fund_address_and_return_gas(rgp, Some(GAS_COIN_AMOUNT), sender)
        .await;
    let mut builder = TestTransactionBuilder::new(sender, gas, rgp)
        .transfer_iota(Some(amount), Address::random());
    if let Some(dependency) = dependency {
        builder = builder.with_transaction_dependency(dependency, current_epoch(cluster));
    }
    cluster.sign_transaction(&builder.build())
}

/// What became of a submitted transaction.
#[derive(Debug)]
enum Outcome {
    Executed(TransactionEffects),
    Rejected(String),
    TimedOut,
}

async fn submit(cluster: &TestCluster, transaction: TransactionEnvelope) -> Outcome {
    submit_with_timeout(cluster, transaction, SUBMISSION_TIMEOUT).await
}

async fn submit_with_timeout(
    cluster: &TestCluster,
    transaction: TransactionEnvelope,
    timeout: Duration,
) -> Outcome {
    match tokio::time::timeout(
        timeout,
        cluster.execute_transaction_via_orchestrator(transaction),
    )
    .await
    {
        Ok(Ok((effects, _))) => Outcome::Executed(effects),
        Ok(Err(error)) => Outcome::Rejected(format!("{error:#}")),
        Err(_) => Outcome::TimedOut,
    }
}

/// Whether `error` reports `expected`: the drivers render the error either
/// with its message or with its variant name.
fn is_user_input_error(error: &str, expected: UserInputError) -> bool {
    error.contains(&expected.to_string()) || error.contains(&format!("{expected:?}"))
}

fn is_dependency_failed_error(error: &str, dependency: TransactionDigest) -> bool {
    is_user_input_error(
        error,
        UserInputError::TransactionDependencyFailed { digest: dependency },
    )
}

fn assert_executed_successfully(outcome: &Outcome) -> &TransactionEffects {
    let Outcome::Executed(effects) = outcome else {
        panic!("the transaction did not execute: {outcome:?}");
    };
    assert!(effects.status().is_success(), "{effects:?}");
    effects
}

/// The dependent of a failed transaction is rejected before execution or
/// fails at execution, depending on how far it got before the failure was
/// known; it never succeeds.
fn assert_dependency_failed(outcome: &Outcome, dependency: TransactionDigest) {
    match outcome {
        Outcome::Executed(effects) => {
            let ExecutionStatus::Failure { error, command } = effects.status() else {
                panic!("the dependent executed successfully: {effects:?}");
            };
            assert_eq!(
                *error,
                ExecutionError::TransactionDependencyFailed { dependency }
            );
            assert_eq!(*command, None);
            assert!(effects.dependencies().contains(&dependency));
        }
        Outcome::Rejected(error) => {
            assert!(
                is_dependency_failed_error(error, dependency),
                "unexpected rejection of the dependent: {error}"
            );
        }
        Outcome::TimedOut => panic!("the dependent of a failed transaction got no answer"),
    }
}

/// Submits `transaction`, whose dependency no validator knows, and checks
/// that it does not execute: validators reject it with the retriable
/// `TransactionDependencyNotFound`, so the drivers are still retrying it when
/// the test stops waiting. The drivers report no error while they retry, so
/// the error is read from one validator directly.
async fn assert_dependency_not_found(
    cluster: &TestCluster,
    pcool: bool,
    transaction: TransactionEnvelope,
    dependency: TransactionDigest,
) {
    let outcome = submit_with_timeout(cluster, transaction.clone(), NOT_EXECUTED_TIMEOUT).await;
    assert!(
        matches!(outcome, Outcome::TimedOut),
        "the drivers stopped retrying the transaction: {outcome:?}"
    );

    let validator = cluster.get_validator_pubkeys()[0];
    let error = if pcool {
        cluster
            .submit_tx_expecting_rejection(&validator, transaction)
            .await
    } else {
        cluster.authority_aggregator().authority_clients[&validator]
            .authority_client()
            .handle_transaction(transaction, Some(SocketAddr::new([127, 0, 0, 1].into(), 0)))
            .await
            .unwrap_err()
    };
    assert_eq!(
        error,
        IotaError::from(UserInputError::TransactionDependencyNotFound { digest: dependency })
    );
}

async fn dependent_executes_after_its_dependency_succeeds(pcool: bool) {
    let _pcool_guard = override_pcool_flow(pcool);
    let cluster = TestClusterBuilder::new().build().await;

    let dependency = signed(&cluster, 1_000, None).await;
    let dependency_digest = *dependency.digest();
    assert_executed_successfully(&submit(&cluster, dependency).await);

    let dependent = signed(&cluster, 1_000, Some(dependency_digest)).await;
    let outcome = submit(&cluster, dependent).await;
    let effects = assert_executed_successfully(&outcome);
    assert!(effects.dependencies().contains(&dependency_digest));
}

#[sim_test]
async fn dependent_executes_after_its_dependency_succeeds_certificate_flow() {
    dependent_executes_after_its_dependency_succeeds(false).await;
}

#[sim_test]
async fn dependent_executes_after_its_dependency_succeeds_pcool_flow() {
    dependent_executes_after_its_dependency_succeeds(true).await;
}

async fn dependent_of_a_failed_transaction_is_rejected(pcool: bool) {
    let _pcool_guard = override_pcool_flow(pcool);
    let cluster = TestClusterBuilder::new().build().await;

    let failing = signed(&cluster, u64::MAX, None).await;
    let failing_digest = *failing.digest();
    let Outcome::Executed(effects) = submit(&cluster, failing).await else {
        panic!("the failing transaction was rejected instead of executed");
    };
    assert!(!effects.status().is_success());

    // The failure is known before the dependent is submitted, so it is
    // rejected before execution.
    let second = signed(&cluster, 1_000, Some(failing_digest)).await;
    let second_digest = *second.digest();
    let second_outcome = submit(&cluster, second).await;
    let Outcome::Rejected(error) = &second_outcome else {
        panic!("the dependent of a failed transaction was not rejected: {second_outcome:?}");
    };
    assert!(is_dependency_failed_error(error, failing_digest), "{error}");

    // The rejected transaction never executes, so neither does a transaction
    // that depends on it.
    let third = signed(&cluster, 1_000, Some(second_digest)).await;
    assert_dependency_not_found(&cluster, pcool, third, second_digest).await;
}

#[sim_test]
async fn dependent_of_a_failed_transaction_is_rejected_certificate_flow() {
    dependent_of_a_failed_transaction_is_rejected(false).await;
}

#[sim_test]
async fn dependent_of_a_failed_transaction_is_rejected_pcool_flow() {
    dependent_of_a_failed_transaction_is_rejected(true).await;
}

async fn pipelined_chain_executes_in_order(pcool: bool) {
    let _pcool_guard = override_pcool_flow(pcool);
    let cluster = TestClusterBuilder::new().build().await;

    let first = signed(&cluster, 1_000, None).await;
    let first_digest = *first.digest();
    let second = signed(&cluster, 1_000, Some(first_digest)).await;
    let second_digest = *second.digest();
    let third = signed(&cluster, 1_000, Some(second_digest)).await;

    let (first_outcome, second_outcome, third_outcome) = futures::join!(
        submit(&cluster, first),
        submit(&cluster, second),
        submit(&cluster, third)
    );
    assert_executed_successfully(&first_outcome);
    assert!(
        assert_executed_successfully(&second_outcome)
            .dependencies()
            .contains(&first_digest)
    );
    assert!(
        assert_executed_successfully(&third_outcome)
            .dependencies()
            .contains(&second_digest)
    );
}

#[sim_test]
async fn pipelined_chain_executes_in_order_certificate_flow() {
    pipelined_chain_executes_in_order(false).await;
}

#[sim_test]
async fn pipelined_chain_executes_in_order_pcool_flow() {
    pipelined_chain_executes_in_order(true).await;
}

async fn pipelined_chain_on_a_shared_object_executes_in_order(pcool: bool) {
    let _pcool_guard = override_pcool_flow(pcool);
    let cluster = TestClusterBuilder::new().build().await;
    let (package, counter) = publish_basics_package_and_make_counter(&cluster.wallet).await;
    let sender = cluster.get_address_0();
    let rgp = cluster.get_reference_gas_price().await;
    let increment = async |dependency: Option<TransactionDigest>| {
        let gas = cluster
            .fund_address_and_return_gas(rgp, Some(GAS_COIN_AMOUNT), sender)
            .await;
        let mut builder = TestTransactionBuilder::new(sender, gas, rgp).call_counter_increment(
            package.object_id,
            counter.object_id,
            counter.version,
        );
        if let Some(dependency) = dependency {
            builder = builder.with_transaction_dependency(dependency, current_epoch(&cluster));
        }
        cluster.sign_transaction(&builder.build())
    };

    let first = increment(None).await;
    let first_digest = *first.digest();
    let second = increment(Some(first_digest)).await;
    let second_digest = *second.digest();
    let third = increment(Some(second_digest)).await;

    let (first_outcome, second_outcome, third_outcome) = futures::join!(
        submit(&cluster, first),
        submit(&cluster, second),
        submit(&cluster, third)
    );
    let first_effects = assert_executed_successfully(&first_outcome);
    let second_effects = assert_executed_successfully(&second_outcome);
    let third_effects = assert_executed_successfully(&third_outcome);
    for (dependency, dependent) in [
        (first_effects, second_effects),
        (second_effects, third_effects),
    ] {
        assert!(
            dependent
                .dependencies()
                .contains(dependency.transaction_digest())
        );
        let counter_version = dependent
            .input_shared_objects()
            .into_iter()
            .find_map(|object| match object {
                InputSharedObject::Mutate(object) if object.object_id == counter.object_id => {
                    Some(object.version)
                }
                _ => None,
            });
        assert_eq!(
            counter_version,
            Some(dependency.lamport_version()),
            "the dependent must read the counter its dependency wrote: {dependent:?}"
        );
    }
}

#[sim_test]
async fn pipelined_chain_on_a_shared_object_executes_in_order_certificate_flow() {
    pipelined_chain_on_a_shared_object_executes_in_order(false).await;
}

#[sim_test]
async fn pipelined_chain_on_a_shared_object_executes_in_order_pcool_flow() {
    pipelined_chain_on_a_shared_object_executes_in_order(true).await;
}

async fn pipelined_dependent_of_a_failed_transaction_never_succeeds(pcool: bool) {
    let _pcool_guard = override_pcool_flow(pcool);
    let mut cluster = TestClusterBuilder::new().build().await;

    let failing = signed(&cluster, u64::MAX, None).await;
    let failing_digest = *failing.digest();
    let dependent = signed(&cluster, 1_000, Some(failing_digest)).await;
    let dependent_gas = dependent.data().transaction().gas()[0];

    let (failing_outcome, dependent_outcome) =
        futures::join!(submit(&cluster, failing), submit(&cluster, dependent));
    let Outcome::Executed(failing_effects) = failing_outcome else {
        panic!("the failing transaction was rejected instead of executed");
    };
    assert!(!failing_effects.status().is_success());
    assert_dependency_failed(&dependent_outcome, failing_digest);

    let mut executed = vec![failing_effects];
    if let Outcome::Executed(effects) = dependent_outcome {
        // Failed with effects: the gas coin moves on, so the sender can reuse
        // it.
        assert!(effects.gas_object().reference().version > dependent_gas.version);
        executed.push(effects);
    }

    // A fullnode that only replays checkpoints reaches the same effects.
    let fullnode = cluster.spawn_new_fullnode().await.iota_node;
    let digests: Vec<_> = executed
        .iter()
        .map(|effects| *effects.transaction_digest())
        .collect();
    let replayed = tokio::time::timeout(
        SUBMISSION_TIMEOUT,
        fullnode
            .state()
            .get_transaction_cache_reader()
            .notify_read_executed_effects_for_testing("", &digests),
    )
    .await
    .expect("the new fullnode must execute the transactions");
    assert_eq!(replayed, executed);
}

#[sim_test]
async fn pipelined_dependent_of_a_failed_transaction_never_succeeds_certificate_flow() {
    pipelined_dependent_of_a_failed_transaction_never_succeeds(false).await;
}

#[sim_test]
async fn pipelined_dependent_of_a_failed_transaction_never_succeeds_pcool_flow() {
    pipelined_dependent_of_a_failed_transaction_never_succeeds(true).await;
}

/// Waits until every node of `validators` has sequenced the user transaction
/// `digest`, scheduled or deferred.
#[cfg(msim)]
async fn wait_until_sequenced(validators: &[iota_node::IotaNodeHandle], digest: TransactionDigest) {
    use iota_core::consensus_handler::SequencedConsensusTransactionKey;
    use iota_types::messages_consensus::ConsensusTransactionKey;

    let key = SequencedConsensusTransactionKey::External(ConsensusTransactionKey::UserTransaction(
        digest,
    ));
    for validator in validators {
        let key = key.clone();
        validator
            .with_async(|node| async move {
                node.state()
                    .epoch_store_for_testing()
                    .consensus_messages_processed_notify(vec![key])
                    .await
            })
            .await
            .unwrap();
    }
}

/// A dependent sequenced while the transaction it depends on is still pending
/// runs once that transaction has failed: it fails with
/// `TransactionDependencyFailed` without running its commands, its gas coin
/// moves on, and a fullnode that only replays checkpoints reaches the same
/// effects. Execution is paused on every node until both transactions are
/// sequenced, so the dependency fails only after its dependent is sequenced.
///
/// Simulator only, because the pause is a fail point and the protocol config
/// override reaches the validators only there.
#[cfg(msim)]
#[sim_test]
async fn dependent_sequenced_before_its_dependency_fails_then_fails_at_execution() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use iota_macros::{clear_fail_point, register_fail_point_async};
    use iota_protocol_config::ProtocolConfig;

    // Commits keep being sequenced for this many commits while execution is
    // paused, since a commit is validated once every root of the commit this
    // many below it has executed. Inputs must be older than the same
    // distance, or post-consensus validation does not see them.
    const HORIZON_DISTANCE: u64 = 50;

    let _horizon_guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_pcool_deterministic_validation_horizon_distance_for_testing(HORIZON_DISTANCE);
        config
    });
    let _pcool_guard = override_pcool_flow(true);
    let mut cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(600_000)
        .build()
        .await;

    let failing = signed(&cluster, u64::MAX, None).await;
    let failing_digest = *failing.digest();
    let dependent = signed(&cluster, 1_000, Some(failing_digest)).await;
    let dependent_digest = *dependent.digest();
    let dependent_gas = dependent.data().transaction().gas()[0];

    let validators = cluster.swarm.validator_node_handles();
    let flushed_commit = || {
        validators[0].with(|node| {
            node.state()
                .epoch_store_for_testing()
                .tables()
                .unwrap()
                .get_last_consensus_index()
                .unwrap()
                .map(|indices| indices.sub_dag_index)
                .unwrap_or_default()
        })
    };
    let past_the_gas_coins = flushed_commit() + HORIZON_DISTANCE + 5;
    tokio::time::timeout(SUBMISSION_TIMEOUT, async {
        while flushed_commit() < past_the_gas_coins {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("the commits must advance past the gas coins' creation");

    let paused = Arc::new(AtomicBool::new(true));
    {
        let paused = paused.clone();
        register_fail_point_async("transaction_execution_delay", move || {
            let paused = paused.clone();
            async move {
                while paused.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        });
    }

    // The dependent is submitted once its dependency is sequenced, so
    // post-consensus validation keeps it, and execution resumes once it is
    // sequenced too.
    let (failing_outcome, dependent_outcome, sequenced) = futures::join!(
        submit(&cluster, failing),
        async {
            match tokio::time::timeout(
                SUBMISSION_TIMEOUT,
                wait_until_sequenced(&validators, failing_digest),
            )
            .await
            {
                Ok(()) => submit(&cluster, dependent).await,
                Err(_) => Outcome::TimedOut,
            }
        },
        async {
            let sequenced = tokio::time::timeout(SUBMISSION_TIMEOUT, async {
                wait_until_sequenced(&validators, failing_digest).await;
                wait_until_sequenced(&validators, dependent_digest).await;
            })
            .await;
            paused.store(false, Ordering::SeqCst);
            sequenced
        },
    );
    clear_fail_point("transaction_execution_delay");
    sequenced.expect("both transactions must be sequenced while execution is paused");

    let Outcome::Executed(failing_effects) = failing_outcome else {
        panic!("the dependency did not execute: {failing_outcome:?}");
    };
    assert!(
        !failing_effects.status().is_success(),
        "{failing_effects:?}"
    );
    let Outcome::Executed(dependent_effects) = dependent_outcome else {
        panic!("the dependent did not execute: {dependent_outcome:?}");
    };
    assert_eq!(
        dependent_effects.status(),
        &ExecutionStatus::Failure {
            error: ExecutionError::TransactionDependencyFailed {
                dependency: failing_digest
            },
            command: None,
        }
    );
    // No command ran: the transfer created no coin.
    assert!(
        dependent_effects.created().is_empty(),
        "{dependent_effects:?}"
    );
    assert!(dependent_effects.dependencies().contains(&failing_digest));
    assert!(dependent_effects.gas_object().reference().version > dependent_gas.version);

    // A fullnode that only replays checkpoints reaches the same effects.
    let fullnode = cluster.spawn_new_fullnode().await.iota_node;
    let replayed = tokio::time::timeout(
        SUBMISSION_TIMEOUT,
        fullnode
            .state()
            .get_transaction_cache_reader()
            .notify_read_executed_effects_for_testing("", &[failing_digest, dependent_digest]),
    )
    .await
    .expect("the new fullnode must execute the transactions");
    assert_eq!(replayed, [failing_effects, dependent_effects]);
}

/// A dependency deferred for congestion, with its dependent waiting for it,
/// holds back the end of the epoch once the epoch closes, and does not strand:
/// when the congestion clears, both execute successfully in the closing epoch,
/// the epoch changes within a bounded time, and their gas coins are usable in
/// the next epoch. The congestion is a debt on a shared object, left by a
/// transaction that runs past the per-object budget, which delays the
/// dependency for about `DEBT_ROUNDS` rounds.
///
/// Simulator only, because the protocol config overrides reach the validators
/// only there.
#[cfg(msim)]
#[sim_test]
async fn deferred_dependency_chain_finishes_before_the_epoch_changes() {
    use iota_protocol_config::{PerObjectCongestionControlMode, ProtocolConfig};

    // The per-object budget of a commit, counted in gas budget. The overshoot
    // lets one transaction run `DEBT_ROUNDS` budgets past it.
    const BUDGET_PER_COMMIT: u64 = 10_000_000;
    const DEBT_ROUNDS: u64 = 100;
    // A transaction with this gas budget fits a commit only when the shared
    // object carries no debt, and leaves `DEBT_ROUNDS` budgets of debt.
    const LONG_GAS_BUDGET: u64 = BUDGET_PER_COMMIT * (DEBT_ROUNDS + 1);
    const EPOCH_CHANGE_DEADLINE: Duration = Duration::from_secs(120);

    let _congestion_guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_per_object_congestion_control_mode_for_testing(
            PerObjectCongestionControlMode::TotalGasBudget,
        );
        config.set_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing(
            BUDGET_PER_COMMIT,
        );
        config.set_max_congestion_limit_overshoot_per_commit_for_testing(
            BUDGET_PER_COMMIT * DEBT_ROUNDS,
        );
        // The debt clears before the dependency would be cancelled.
        config.set_max_deferral_rounds_for_congestion_control_for_testing(10 * DEBT_ROUNDS);
        // The execution workers share this budget and its overshoot, and the
        // default gas budget of the publish and of the counter's creation is
        // above both, so the workers would never schedule them.
        config.disable_max_concurrent_execution_workers_for_testing();
        config
    });
    let _pcool_guard = override_pcool_flow(true);
    let cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(600_000)
        .build()
        .await;
    let (package, counter) = publish_basics_package_and_make_counter(&cluster.wallet).await;
    let sender = cluster.get_address_0();
    let rgp = cluster.get_reference_gas_price().await;
    let increment = || async {
        let gas = cluster
            .fund_address_and_return_gas(rgp, Some(GAS_COIN_AMOUNT), sender)
            .await;
        cluster.sign_transaction(
            &TestTransactionBuilder::new(sender, gas, rgp)
                .call_counter_increment(package.object_id, counter.object_id, counter.version)
                .with_gas_budget(LONG_GAS_BUDGET)
                .build(),
        )
    };

    // All gas coins are funded before the first increment leaves its debt,
    // which shrinks with every commit.
    let first_increment = increment().await;
    let dependency = increment().await;
    let dependency_digest = *dependency.digest();
    let dependent = signed(&cluster, 1_000, Some(dependency_digest)).await;
    let dependent_digest = *dependent.digest();
    assert_executed_successfully(&submit(&cluster, first_increment).await);
    let epoch = current_epoch(&cluster);
    let validators = cluster.swarm.validator_node_handles();

    // The dependent is submitted once its dependency is sequenced, so
    // post-consensus validation keeps it. The epoch closes once both are
    // sequenced, while the dependency is still deferred.
    let (dependency_outcome, dependent_outcome, epoch_changed) = futures::join!(
        submit(&cluster, dependency),
        async {
            match tokio::time::timeout(
                SUBMISSION_TIMEOUT,
                wait_until_sequenced(&validators, dependency_digest),
            )
            .await
            {
                Ok(()) => submit(&cluster, dependent).await,
                Err(_) => Outcome::TimedOut,
            }
        },
        async {
            tokio::time::timeout(SUBMISSION_TIMEOUT, async {
                wait_until_sequenced(&validators, dependency_digest).await;
                wait_until_sequenced(&validators, dependent_digest).await;
            })
            .await
            .expect("both transactions must be sequenced");
            for validator in &validators {
                validator.with(|node| {
                    assert!(
                        node.state()
                            .metrics
                            .consensus_handler_dependency_deferred_transactions
                            .get()
                            > 0,
                        "the dependent must wait for its dependency"
                    );
                });
                validator
                    .with_async(|node| async move { node.close_epoch_for_testing().await })
                    .await
                    .unwrap();
            }

            // Every validator has seen 2f+1 end-of-publish messages, so only
            // the deferred transactions keep the epoch from ending.
            let past_end_of_publish = |validator: &iota_node::IotaNodeHandle| {
                validator.with(|node| {
                    !node
                        .state()
                        .epoch_store_for_testing()
                        .get_reconfig_state_read_lock_guard()
                        .should_accept_consensus_certs()
                })
            };
            tokio::time::timeout(SUBMISSION_TIMEOUT, async {
                while !validators.iter().all(past_end_of_publish) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("the validators must receive 2f+1 end-of-publish messages");
            for validator in &validators {
                validator.with(|node| {
                    let state = node.state();
                    assert!(
                        state
                            .epoch_store_for_testing()
                            .get_reconfig_state_read_lock_guard()
                            .is_reject_all_certs()
                            && !state.is_tx_already_executed(&dependency_digest),
                        "the epoch must wait for the deferred dependency"
                    );
                });
            }

            tokio::time::timeout(EPOCH_CHANGE_DEADLINE, async {
                cluster
                    .wait_for_epoch_with_timeout(Some(epoch + 1), EPOCH_CHANGE_DEADLINE)
                    .await;
                cluster.wait_for_epoch_all_nodes(epoch + 1).await;
            })
            .await
        },
    );
    epoch_changed.expect("the epoch must change once the dependency chain finishes");
    let dependency_effects = assert_executed_successfully(&dependency_outcome);
    let dependent_effects = assert_executed_successfully(&dependent_outcome);
    assert_eq!(dependency_effects.epoch(), epoch, "{dependency_effects:?}");
    assert_eq!(dependent_effects.epoch(), epoch, "{dependent_effects:?}");
    assert!(
        dependent_effects
            .dependencies()
            .contains(&dependency_digest)
    );

    // Both gas coins pay for a transfer in the next epoch.
    let rgp = cluster.get_reference_gas_price().await;
    for effects in [dependency_effects, dependent_effects] {
        let next = TestTransactionBuilder::new(sender, *effects.gas_object().reference(), rgp)
            .transfer_iota(Some(1_000), Address::random())
            .build();
        assert_executed_successfully(&submit(&cluster, cluster.sign_transaction(&next)).await);
    }
}

async fn dependency_on_an_unknown_transaction_never_executes(pcool: bool) {
    let _pcool_guard = override_pcool_flow(pcool);
    let cluster = TestClusterBuilder::new().build().await;

    let dependency = TransactionDigest::random();
    let dependent = signed(&cluster, 1_000, Some(dependency)).await;
    assert_dependency_not_found(&cluster, pcool, dependent, dependency).await;
}

#[sim_test]
async fn dependency_on_an_unknown_transaction_never_executes_certificate_flow() {
    dependency_on_an_unknown_transaction_never_executes(false).await;
}

#[sim_test]
async fn dependency_on_an_unknown_transaction_never_executes_pcool_flow() {
    dependency_on_an_unknown_transaction_never_executes(true).await;
}

async fn dependency_from_an_earlier_epoch_is_rejected(pcool: bool) {
    let _pcool_guard = override_pcool_flow(pcool);
    let cluster = TestClusterBuilder::new().build().await;

    let dependency = signed(&cluster, 1_000, None).await;
    let dependency_digest = *dependency.digest();
    let executed_epoch = assert_executed_successfully(&submit(&cluster, dependency).await).epoch();

    cluster.force_new_epoch().await;

    let dependent = signed(&cluster, 1_000, Some(dependency_digest)).await;
    let outcome = submit(&cluster, dependent).await;
    let Outcome::Rejected(error) = &outcome else {
        panic!("a dependent of an earlier-epoch transaction was not rejected: {outcome:?}");
    };
    assert!(
        is_user_input_error(
            error,
            UserInputError::TransactionDependencyNotInCurrentEpoch {
                digest: dependency_digest,
                executed_epoch,
            }
        ),
        "{error}"
    );
}

#[sim_test]
async fn dependency_from_an_earlier_epoch_is_rejected_certificate_flow() {
    dependency_from_an_earlier_epoch_is_rejected(false).await;
}

#[sim_test]
async fn dependency_from_an_earlier_epoch_is_rejected_pcool_flow() {
    dependency_from_an_earlier_epoch_is_rejected(true).await;
}

/// A dependency input without an epoch expiration is invalid in either flow.
async fn dependent_without_epoch_expiration_is_invalid(pcool: bool) {
    let _pcool_guard = override_pcool_flow(pcool);
    let cluster = TestClusterBuilder::new().build().await;
    let sender = cluster.get_address_0();
    let rgp = cluster.get_reference_gas_price().await;
    let gas = cluster
        .fund_address_and_return_gas(rgp, Some(GAS_COIN_AMOUNT), sender)
        .await;

    let mut transaction = TestTransactionBuilder::new(sender, gas, rgp)
        .transfer_iota(Some(1_000), Address::random())
        .build();
    let TransactionKind::Programmable(pt) = transaction.kind_mut() else {
        unreachable!()
    };
    pt.inputs
        .push(Input::TransactionDependency(TransactionDigest::random()));

    let outcome = submit(&cluster, cluster.sign_transaction(&transaction)).await;
    let Outcome::Rejected(error) = &outcome else {
        panic!("a dependent without an epoch expiration was not rejected: {outcome:?}");
    };
    assert!(
        error.contains("epoch expiration") || error.contains("RequiresExpiration"),
        "{error}"
    );
}

#[sim_test]
async fn dependent_without_epoch_expiration_is_invalid_certificate_flow() {
    dependent_without_epoch_expiration_is_invalid(false).await;
}

#[sim_test]
async fn dependent_without_epoch_expiration_is_invalid_pcool_flow() {
    dependent_without_epoch_expiration_is_invalid(true).await;
}
