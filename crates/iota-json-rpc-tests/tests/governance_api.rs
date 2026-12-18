// Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;

use iota_json_rpc_api::{
    CoinReadApiClient, GovernanceReadApiClient, IndexerApiClient, TransactionBuilderClient,
    WriteApiClient,
};
use iota_json_rpc_types::{
    CoinPage, DelegatedStake, DelegatedTimelockedStake, IotaObjectDataOptions,
    IotaObjectResponseQuery, IotaTransactionBlockResponseOptions, ObjectsPage, StakeStatus,
    TransactionBlockBytes,
};
use iota_macros::sim_test;
use iota_protocol_config::ProtocolConfig;
use iota_sdk_move_types::{
    iota_framework::{object::UID, timelock::TimeLock},
    move_stdlib::string,
};
use iota_sdk_types::{MoveStruct, ObjectData, ObjectId, Owner, StructTag, TransactionDigest};
use iota_swarm_config::genesis_config::{
    AccountConfig, ValidatorGenesisConfig, ValidatorGenesisConfigBuilder,
};
use iota_test_transaction_builder::TestTransactionBuilder;
use iota_types::{
    crypto::deterministic_random_account_private_key,
    iota_system_state::{IotaSystemStateTrait, iota_system_state_summary::IotaSystemStateSummary},
    object::{MoveStructExt, OBJECT_START_VERSION, ObjectInner},
    quorum_driver_types::ExecuteTransactionRequestType,
    timelock::{
        label::label_struct_tag_to_string, stardust_upgrade_label::stardust_upgrade_label_type,
    },
    utils::to_sender_signed_transaction,
};
use rand::{rand_core::UnwrapErr, rngs::SysRng};
use test_cluster::{TestCluster, TestClusterBuilder};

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

    let cur_validator_candidate_count = test_cluster.fullnode_handle.iota_node.with(|node| {
        let system_state = node
            .state()
            .get_iota_system_state_object_for_testing()
            .unwrap()
            .into_iota_system_state_summary();
        match system_state {
            IotaSystemStateSummary::V1(inner) => inner.validator_candidates_size,
            IotaSystemStateSummary::V2(inner) => inner.validator_candidates_size,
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
            .unwrap()
            .into_iota_system_state_summary();
        let validator_candidates_size = match system_state {
            IotaSystemStateSummary::V1(inner) => inner.validator_candidates_size,
            IotaSystemStateSummary::V2(inner) => inner.validator_candidates_size,
            _ => unimplemented!(
                "a new IotaSystemStateSummary enum variant was added and needs to be handled"
            ),
        };
        assert_eq!(validator_candidates_size, cur_validator_candidate_count + 1);
    });

    let address = new_validator.account_key_pair.public_key().derive_address();
    let min_validator_joining_stake = test_cluster.protocol_config().min_validator_joining_stake();
    let stake_coin = test_cluster
        .wallet
        .gas_for_owner_budget(address, min_validator_joining_stake, Default::default())
        .await
        .unwrap()
        .1
        .object_ref();
    let gas = test_cluster
        .wallet
        .gas_for_owner_budget(address, 0, BTreeSet::from([stake_coin.object_id]))
        .await
        .unwrap()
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

#[sim_test]
async fn get_stakes_of_genesis_validator() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;
    let validator_address = test_cluster
        .swarm
        .active_validators()
        .next()
        .unwrap()
        .config()
        .iota_address();

    let stakes = test_cluster
        .rpc_client()
        .get_stakes(validator_address)
        .await
        .unwrap();

    let [delegated_stake] = stakes.as_slice() else {
        panic!("expected one delegated stake, got {stakes:?}");
    };
    assert_eq!(delegated_stake.validator_address, validator_address);
    let [stake] = delegated_stake.stakes.as_slice() else {
        panic!("expected one stake, got {:?}", delegated_stake.stakes);
    };
    assert_eq!(stake.stake_request_epoch, 0);
    assert_eq!(stake.stake_active_epoch, 0);
    assert!(matches!(
        stake.status,
        StakeStatus::Active {
            estimated_reward: 0
        }
    ));
}

#[sim_test]
async fn get_stakes_with_new_validator() {
    // Create the keypair for the new validator candidate
    let new_validator = ValidatorGenesisConfigBuilder::new().build(&mut UnwrapErr(SysRng));
    let address = new_validator.account_key_pair.public_key().derive_address();

    let mut test_cluster = TestClusterBuilder::new()
        .with_validator_candidates([address])
        .with_num_validators(4)
        .build()
        .await;

    let client = test_cluster.rpc_client().clone();

    assert_eq!(test_cluster.committee().epoch, 0);

    let stakes = client.get_stakes(address).await.unwrap();
    assert!(stakes.is_empty());

    // 1. Add validator as candidate
    // 2. Stake the required tokens
    // 3. Submit staking transaction
    // 4. Request to join validator set
    execute_add_validator_transactions(&test_cluster, &new_validator).await;

    // We just added the validator, it's not active yet, it will be on epoch change.
    let stakes = test_cluster.rpc_client().get_stakes(address).await.unwrap();
    // Find the initial stake request, which should be pending now
    let stake = stakes[0]
        .stakes
        .iter()
        .find(|s| s.stake_request_epoch == 0)
        .unwrap();
    assert!(matches!(stake.status, StakeStatus::Pending));

    test_cluster.force_new_epoch().await;

    assert_eq!(test_cluster.committee().epoch, 1);

    // Starts the validator node process
    let new_validator_handle = test_cluster.spawn_new_validator(new_validator).await;
    test_cluster.wait_for_epoch_all_nodes(1).await;

    // Check that a new validator has not yet joined the committee (needs to spend 1
    // epoch as active validator before joining committee).
    test_cluster.fullnode_handle.iota_node.with(|node| {
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .num_members(),
            4
        );
    });
    new_validator_handle.with(|node| {
        assert!(
            !node
                .state()
                .is_committee_validator(&node.state().epoch_store_for_testing())
        );
    });

    // after epoch change the new validator is active but not part of the committee
    // however, stake is marked as active
    let stakes = client.get_stakes(address).await.unwrap();
    // Find the initial stake request, which should be active now
    let stake = stakes[0]
        .stakes
        .iter()
        .find(|s| s.stake_request_epoch == 0)
        .unwrap();
    assert!(matches!(
        stake.status,
        StakeStatus::Active {
            estimated_reward: 0
        }
    ));

    test_cluster.force_new_epoch().await;

    assert_eq!(test_cluster.committee().epoch, 2);
    test_cluster.wait_for_epoch_all_nodes(2).await;

    // Check that a new validator has joined the committee.
    test_cluster.fullnode_handle.iota_node.with(|node| {
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .num_members(),
            5
        );
    });
    new_validator_handle.with(|node| {
        assert!(
            node.state()
                .is_committee_validator(&node.state().epoch_store_for_testing())
        );
    });
    // after epoch change the new validator is active and part of the committee
    // estimated reward is zero, as the validator just entered committee
    let stakes = client.get_stakes(address).await.unwrap();
    // Find the initial stake request, which be active but with zero estimated
    // reward as the validator just entered committee
    let stake = stakes[0]
        .stakes
        .iter()
        .find(|s| s.stake_request_epoch == 0)
        .unwrap();
    assert!(matches!(
        stake.status,
        StakeStatus::Active {
            estimated_reward: 0
        }
    ));

    // A validator without a committed header in the epoch can score 0 and earn
    // no reward.
    test_cluster
        .wait_for_committed_header_of_each_committee_member(2)
        .await;
    test_cluster.force_new_epoch().await;

    let stakes = client.get_stakes(address).await.unwrap();
    // Find the initial stake request, which should be active now with non-zero
    // estimated reward after one epoch in committee
    let stake = stakes[0]
        .stakes
        .iter()
        .find(|s| s.stake_request_epoch == 0)
        .unwrap();
    assert!(matches!(stake.status, StakeStatus::Active {
        estimated_reward
    } if estimated_reward > 0));
}

#[sim_test]
async fn test_staking() -> Result<(), anyhow::Error> {
    let cluster = TestClusterBuilder::new().build().await;

    let http_client = cluster.rpc_client();
    let address = cluster.get_address_0();

    let objects: ObjectsPage = http_client
        .get_owned_objects(
            address,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::new()
                    .with_type()
                    .with_owner()
                    .with_previous_transaction(),
            )),
            None,
            None,
        )
        .await?;
    assert_eq!(5, objects.data.len());

    let iota_system_state = http_client
        .get_latest_iota_system_state_v2()
        .await
        .map(Into::into)?;
    let validator = match iota_system_state {
        IotaSystemStateSummary::V1(v1) => v1.active_validators[0].iota_address,
        IotaSystemStateSummary::V2(v2) => v2.active_validators[0].iota_address,
        _ => unimplemented!(
            "a new IotaSystemStateSummary enum variant was added and needs to be handled"
        ),
    };

    let coin = objects.data[0].object()?.object_id;
    // Delegate some IOTA
    let transaction_bytes: TransactionBlockBytes = http_client
        .request_add_stake(
            address,
            vec![coin],
            Some(1000000000.into()),
            validator,
            None,
            100_000_000.into(),
        )
        .await?;
    let tx = cluster
        .wallet
        .sign_transaction(&transaction_bytes.to_data()?);

    let (tx_bytes, signatures) = tx.to_tx_bytes_and_signatures();

    http_client
        .execute_transaction_block(
            tx_bytes,
            signatures,
            Some(IotaTransactionBlockResponseOptions::new()),
            Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
        )
        .await?;

    // Check DelegatedStake object
    let staked_iota: Vec<DelegatedStake> = http_client.get_stakes(address).await?;
    assert_eq!(1, staked_iota.len());
    assert_eq!(1000000000, staked_iota[0].stakes[0].principal);
    assert!(matches!(
        staked_iota[0].stakes[0].status,
        StakeStatus::Pending
    ));
    let staked_iota_copy = http_client
        .get_stakes_by_ids(vec![staked_iota[0].stakes[0].staked_iota_id])
        .await?;
    assert_eq!(
        staked_iota[0].stakes[0].staked_iota_id,
        staked_iota_copy[0].stakes[0].staked_iota_id
    );

    cluster.force_new_epoch().await;

    // Check DelegatedStake object after epoch transition
    let staked_iota: Vec<DelegatedStake> = http_client.get_stakes(address).await?;
    assert_eq!(1, staked_iota.len());
    assert_eq!(1000000000, staked_iota[0].stakes[0].principal);
    assert!(matches!(
        staked_iota[0].stakes[0].status,
        StakeStatus::Active {
            estimated_reward: _
        }
    ));

    Ok(())
}

#[sim_test]
async fn test_unstaking() -> Result<(), anyhow::Error> {
    // disable pruning so that we can query the unstaked object after it is deleted
    let cluster = TestClusterBuilder::new()
        .disable_fullnode_pruning()
        .build()
        .await;

    let http_client = cluster.rpc_client();
    let address = cluster.get_address_0();

    let coins: CoinPage = http_client.get_coins(address, None, None, None).await?;
    assert_eq!(5, coins.data.len());

    // Check StakedIota object before test
    let staked_iota: Vec<DelegatedStake> = http_client.get_stakes(address).await?;
    assert!(staked_iota.is_empty());

    let iota_system_state = http_client
        .get_latest_iota_system_state_v2()
        .await
        .map(Into::into)?;
    let validator = match iota_system_state {
        IotaSystemStateSummary::V1(v1) => v1.active_validators[0].iota_address,
        IotaSystemStateSummary::V2(v2) => v2.active_validators[0].iota_address,
        _ => unimplemented!(
            "a new IotaSystemStateSummary enum variant was added and needs to be handled"
        ),
    };

    // Delegate some IOTA
    for coin in coins.data.iter().take(3) {
        let transaction_bytes: TransactionBlockBytes = http_client
            .request_add_stake(
                address,
                vec![coin.coin_object_id],
                Some(1000000000.into()),
                validator,
                None,
                100_000_000.into(),
            )
            .await?;
        let tx = cluster
            .wallet
            .sign_transaction(&transaction_bytes.to_data()?);

        let (tx_bytes, signatures) = tx.to_tx_bytes_and_signatures();

        http_client
            .execute_transaction_block(
                tx_bytes,
                signatures,
                Some(IotaTransactionBlockResponseOptions::new()),
                Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
            )
            .await?;
    }

    cluster.force_new_epoch().await;

    // Check DelegatedStake object
    let staked_iota: Vec<DelegatedStake> = http_client.get_stakes(address).await?;
    assert_eq!(1, staked_iota.len());
    assert_eq!(1000000000, staked_iota[0].stakes[0].principal);
    assert!(matches!(
        staked_iota[0].stakes[0].status,
        StakeStatus::Active {
            estimated_reward: _
        }
    ));

    assert!(matches!(
        staked_iota[0].stakes[1].status,
        StakeStatus::Active {
            estimated_reward: _
        }
    ));

    assert!(matches!(
        staked_iota[0].stakes[2].status,
        StakeStatus::Active {
            estimated_reward: _
        }
    ));

    let transaction_bytes: TransactionBlockBytes = http_client
        .request_withdraw_stake(
            address,
            staked_iota[0].stakes[2].staked_iota_id,
            None,
            100_000_000.into(),
        )
        .await?;
    let tx = cluster
        .wallet
        .sign_transaction(&transaction_bytes.to_data()?);

    let _ = cluster.wallet.execute_transaction_must_succeed(tx).await;

    cluster.force_new_epoch().await;

    let staked_iota_copy: Vec<DelegatedStake> = http_client.get_stakes(address).await?;
    assert_eq!(1, staked_iota_copy.len());
    assert_eq!(2, staked_iota_copy[0].stakes.len());

    assert!(matches!(
        staked_iota_copy[0].stakes[0].status,
        StakeStatus::Active {
            estimated_reward: _
        }
    ));

    assert!(matches!(
        staked_iota_copy[0].stakes[1].status,
        StakeStatus::Active {
            estimated_reward: _
        }
    ));

    let unstake = http_client
        .get_stakes_by_ids(vec![staked_iota[0].stakes[2].staked_iota_id])
        .await?;

    assert_eq!(1, unstake.len());

    assert!(matches!(unstake[0].stakes[0].status, StakeStatus::Unstaked));

    Ok(())
}

#[sim_test]
async fn test_timelocked_staking() -> Result<(), anyhow::Error> {
    // Create a cluster
    let (address, key) = deterministic_random_account_private_key();

    let principal = 100_000_000_000;
    let expiration_timestamp_ms = u64::MAX;
    let label = Option::Some(label_struct_tag_to_string(stardust_upgrade_label_type()));

    let timelock_iota = {
        MoveStruct::new_from_execution(
            StructTag::new_timelocked_gas_balance(),
            OBJECT_START_VERSION,
            bcs::to_bytes(&TimeLock::<iota_types::balance::Balance>::new(
                UID::new(ObjectId::random()),
                iota_types::balance::Balance::new(principal),
                expiration_timestamp_ms,
                label.clone().map(|s| string::String::new(s.into_bytes())),
            ))
            .unwrap(),
            &ProtocolConfig::get_for_min_version(),
            // system_mutation
            false,
        )
        .unwrap()
    };
    let timelock_iota = ObjectInner {
        owner: Owner::Address(address),
        data: ObjectData::Struct(timelock_iota),
        previous_transaction: TransactionDigest::GENESIS_MARKER,
        storage_rebate: 0,
    };

    let cluster = TestClusterBuilder::new()
        .with_accounts(
            [AccountConfig {
                address: Some(address),
                gas_amounts: [100_000_000].into(),
            }]
            .into(),
        )
        .with_objects([timelock_iota.into()])
        .build()
        .await;

    // Check owned objects
    let http_client = cluster.rpc_client();

    let objects: ObjectsPage = http_client
        .get_owned_objects(
            address,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::new()
                    .with_type()
                    .with_owner()
                    .with_previous_transaction(),
            )),
            None,
            None,
        )
        .await?;
    assert_eq!(2, objects.data.len());

    let (coin, timelock): (Vec<_>, Vec<_>) = objects
        .data
        .into_iter()
        .partition(|o| o.data.as_ref().unwrap().is_gas_coin());
    let coin = coin[0].object()?.object_id;
    let timelocked_balance = timelock[0].object()?.object_id;

    // Check TimelockedStakedIota object before test
    let staked_iota: Vec<DelegatedTimelockedStake> =
        http_client.get_timelocked_stakes(address).await?;
    assert!(staked_iota.is_empty());

    // Delegate some timelocked IOTA
    let iota_system_state = http_client
        .get_latest_iota_system_state_v2()
        .await
        .map(Into::into)?;
    let validator = match iota_system_state {
        IotaSystemStateSummary::V1(v1) => v1.active_validators[0].iota_address,
        IotaSystemStateSummary::V2(v2) => v2.active_validators[0].iota_address,
        _ => unimplemented!(
            "a new IotaSystemStateSummary enum variant was added and needs to be handled"
        ),
    };

    let transaction_bytes: TransactionBlockBytes = http_client
        .request_add_timelocked_stake(
            address,
            timelocked_balance,
            validator,
            coin,
            100_000_000.into(),
        )
        .await?;

    let signed_transaction = to_sender_signed_transaction(transaction_bytes.to_data()?, &key);

    let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();

    http_client
        .execute_transaction_block(
            tx_bytes,
            signatures,
            Some(IotaTransactionBlockResponseOptions::new()),
            Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
        )
        .await?;

    // Check DelegatedTimelockedStake object
    let staked_iota: Vec<DelegatedTimelockedStake> =
        http_client.get_timelocked_stakes(address).await?;

    assert_eq!(1, staked_iota.len());
    let staked_iota = &staked_iota[0];
    assert_eq!(1, staked_iota.stakes.len());
    let stake = &staked_iota.stakes[0];

    assert_eq!(validator, staked_iota.validator_address);
    assert_eq!(principal, stake.principal);
    assert!(matches!(stake.status, StakeStatus::Pending));
    assert_eq!(expiration_timestamp_ms, stake.expiration_timestamp_ms);
    assert_eq!(label, stake.label);

    // Request the DelegatedTimelockedStake one more time
    let staked_iota_copy = http_client
        .get_timelocked_stakes_by_ids(vec![stake.timelocked_staked_iota_id])
        .await?;

    assert_eq!(1, staked_iota_copy.len());
    let staked_iota_copy = &staked_iota_copy[0];
    assert_eq!(1, staked_iota_copy.stakes.len());
    let stake_copy = &staked_iota_copy.stakes[0];

    // Check both of objects
    assert_eq!(
        staked_iota.validator_address,
        staked_iota_copy.validator_address
    );
    assert_eq!(staked_iota.staking_pool, staked_iota_copy.staking_pool);
    assert_eq!(
        stake.timelocked_staked_iota_id,
        stake_copy.timelocked_staked_iota_id
    );
    assert_eq!(stake.stake_request_epoch, stake_copy.stake_request_epoch);
    assert_eq!(stake.stake_active_epoch, stake_copy.stake_active_epoch);
    assert_eq!(stake.principal, stake_copy.principal);
    assert!(matches!(stake_copy.status, StakeStatus::Pending));
    assert_eq!(
        stake.expiration_timestamp_ms,
        stake_copy.expiration_timestamp_ms
    );
    assert_eq!(stake.label, stake_copy.label);

    Ok(())
}

#[sim_test]
async fn test_timelocked_unstaking() -> Result<(), anyhow::Error> {
    // Create a cluster
    let (address, key) = deterministic_random_account_private_key();

    let principal = 100_000_000_000;
    let expiration_timestamp_ms = u64::MAX;
    let label = Option::Some(label_struct_tag_to_string(stardust_upgrade_label_type()));

    let timelock_iota = {
        MoveStruct::new_from_execution(
            StructTag::new_timelocked_gas_balance(),
            OBJECT_START_VERSION,
            bcs::to_bytes(&TimeLock::<iota_types::balance::Balance>::new(
                UID::new(ObjectId::random()),
                iota_types::balance::Balance::new(principal),
                expiration_timestamp_ms,
                label.map(|s| string::String::new(s.into_bytes())),
            ))
            .unwrap(),
            &ProtocolConfig::get_for_min_version(),
            // system_mutation
            false,
        )
        .unwrap()
    };
    let timelock_iota = ObjectInner {
        owner: Owner::Address(address),
        data: ObjectData::Struct(timelock_iota),
        previous_transaction: TransactionDigest::GENESIS_MARKER,
        storage_rebate: 0,
    };

    // disable pruning so that we can query the unstaked object after it is deleted
    let cluster = TestClusterBuilder::new()
        .disable_fullnode_pruning()
        .with_accounts(
            [AccountConfig {
                address: Some(address),
                gas_amounts: [500_000_000].into(),
            }]
            .into(),
        )
        .with_objects([timelock_iota.into()])
        .build()
        .await;

    // Check owned objects
    let http_client = cluster.rpc_client();

    let objects: ObjectsPage = http_client
        .get_owned_objects(
            address,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::new()
                    .with_type()
                    .with_owner()
                    .with_previous_transaction(),
            )),
            None,
            None,
        )
        .await?;
    assert_eq!(2, objects.data.len());

    let (coin, timelock): (Vec<_>, Vec<_>) = objects
        .data
        .into_iter()
        .partition(|o| o.data.as_ref().unwrap().is_gas_coin());
    let coin = coin[0].object()?.object_id;
    let timelocked_balance = timelock[0].object()?.object_id;

    // Check TimelockedStakedIota object before test
    let staked_iota: Vec<DelegatedTimelockedStake> =
        http_client.get_timelocked_stakes(address).await?;
    assert!(staked_iota.is_empty());

    // Delegate some timelocked IOTA
    let iota_system_state = http_client
        .get_latest_iota_system_state_v2()
        .await
        .map(Into::into)?;
    let validator = match iota_system_state {
        IotaSystemStateSummary::V1(v1) => v1.active_validators[0].iota_address,
        IotaSystemStateSummary::V2(v2) => v2.active_validators[0].iota_address,
        _ => unimplemented!(
            "a new IotaSystemStateSummary enum variant was added and needs to be handled"
        ),
    };

    let transaction_bytes: TransactionBlockBytes = http_client
        .request_add_timelocked_stake(
            address,
            timelocked_balance,
            validator,
            coin,
            100_000_000.into(),
        )
        .await?;

    let signed_transaction = to_sender_signed_transaction(transaction_bytes.to_data()?, &key);

    let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();

    http_client
        .execute_transaction_block(
            tx_bytes,
            signatures,
            Some(IotaTransactionBlockResponseOptions::full_content()),
            Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
        )
        .await?;

    cluster.force_new_epoch().await;

    let staked_iota: Vec<DelegatedTimelockedStake> =
        http_client.get_timelocked_stakes(address).await?;

    assert_eq!(1, staked_iota.len());
    let staked_iota = &staked_iota[0];
    assert_eq!(1, staked_iota.stakes.len());
    let stake = &staked_iota.stakes[0];

    assert_eq!(principal, stake.principal);
    assert!(matches!(&stake.status, StakeStatus::Active { .. }));

    // Request withdraw timelocked stake
    let transaction_bytes: TransactionBlockBytes = http_client
        .request_withdraw_timelocked_stake(
            address,
            stake.timelocked_staked_iota_id,
            coin,
            100_000_000.into(),
        )
        .await?;
    let signed_transaction = to_sender_signed_transaction(transaction_bytes.to_data()?, &key);

    let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();

    http_client
        .execute_transaction_block(
            tx_bytes,
            signatures,
            Some(IotaTransactionBlockResponseOptions::new()),
            Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
        )
        .await?;

    cluster.force_new_epoch().await;

    let staked_iota: Vec<DelegatedTimelockedStake> =
        http_client.get_timelocked_stakes(address).await?;
    assert_eq!(0, staked_iota.len());

    let timed_out_stake = http_client
        .get_timelocked_stakes_by_ids(vec![stake.timelocked_staked_iota_id])
        .await?;

    assert_eq!(1, timed_out_stake.len());

    assert!(matches!(
        timed_out_stake[0].stakes[0].status,
        StakeStatus::Unstaked
    ));

    Ok(())
}

#[sim_test]
async fn get_committee_info() {
    let cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(2000)
        .build()
        .await;

    let client = cluster.rpc_client();

    // Test with no specified epoch
    let response = client.get_committee_info(None).await.unwrap();

    let (epoch_id, validators) = (response.epoch, response.validators);

    assert!(epoch_id == 0);
    assert_eq!(validators.len(), 4);

    // Test with specified epoch 0
    let response = client.get_committee_info(Some(0.into())).await.unwrap();

    let (epoch_id, validators) = (response.epoch, response.validators);

    assert!(epoch_id == 0);
    assert_eq!(validators.len(), 4);

    // Test with non-existent epoch
    let response = client.get_committee_info(Some(1.into())).await;

    assert!(response.is_err());

    cluster.force_new_epoch().await;

    // Test with specified epoch 1
    let response = client.get_committee_info(Some(1.into())).await.unwrap();

    let (epoch_id, validators) = (response.epoch, response.validators);

    assert!(epoch_id == 1);
    assert_eq!(validators.len(), 4);
}

#[sim_test]
async fn get_reference_gas_price() {
    let cluster = TestClusterBuilder::new().build().await;

    let client = cluster.rpc_client();

    let response = client.get_reference_gas_price().await.unwrap();
    assert_eq!(response, 1000.into());
}

#[sim_test]
async fn get_validators_apy() {
    let cluster = TestClusterBuilder::new().build().await;

    let client = cluster.rpc_client();

    let response = client.get_validators_apy().await.unwrap();
    let (apys, epoch) = (response.apys, response.epoch);

    assert_eq!(epoch, 0);
    assert_eq!(apys.len(), 4);
    assert!(apys.iter().any(|apy| apy.apy == 0.0));
}

#[sim_test]
async fn get_latest_iota_system_state_reports_protocol_config_validator_parameters() {
    let cluster = TestClusterBuilder::new().build().await;
    let config = cluster.protocol_config();
    let client = cluster.rpc_client();

    let summary: IotaSystemStateSummary = client
        .get_latest_iota_system_state_v2()
        .await
        .unwrap()
        .into();
    assert_eq!(summary.min_validator_count(), config.min_validator_count());
    assert_eq!(summary.max_validator_count(), config.max_validator_count());
    assert_eq!(
        summary.min_validator_joining_stake(),
        config.min_validator_joining_stake()
    );
    assert_eq!(
        summary.validator_low_stake_threshold(),
        config.validator_low_stake_threshold()
    );
    assert_eq!(
        summary.validator_very_low_stake_threshold(),
        config.validator_very_low_stake_threshold()
    );
    assert_eq!(
        summary.validator_low_stake_grace_period(),
        config.validator_low_stake_grace_period()
    );
}
