// Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

use diesel::{BoolExpressionMethods, ExpressionMethods, QueryDsl, RunQueryDsl};
use fastcrypto::encoding::Base64;
use futures::{StreamExt, TryStreamExt, stream::FuturesUnordered};
use iota_indexer::{
    config::RetentionConfig,
    errors::IndexerError,
    read_only_blocking,
    schema::objects,
    store::{diesel_macro::spawn_blocking_task, indexer_store::IndexerStore},
    types::IndexerResult,
};
use iota_json::{call_arg, call_args, type_args};
use iota_json_rpc_api::{
    CoinReadApiClient, GovernanceReadApiClient, IndexerApiClient, ReadApiClient,
    TransactionBuilderClient, WriteApiClient,
};
use iota_json_rpc_types::{
    IotaData, IotaExecutionStatus, IotaMoveStruct, IotaMoveValue, IotaObjectDataOptions,
    IotaSystemStateSummary, IotaTransactionBlockDataAPI, IotaTransactionBlockEffectsAPI,
    IotaTransactionBlockResponse, IotaTransactionBlockResponseOptions, ObjectChange,
    TransactionBlockBytes,
};
use iota_move_build::BuildConfig;
use iota_sdk_crypto::simple::SimpleKeypair;
use iota_sdk_types::{
    Address, GasPayment, Identifier, ObjectId, ObjectReference, Owner, StructTag, Transaction,
    TransactionExpiration, TransactionKind, TransactionV1, TypeTag,
};
use iota_test_transaction_builder::TestTransactionBuilder;
use iota_types::{
    crypto::{AccountPrivateKey, get_key_pair},
    gas_coin::NANOS_PER_IOTA,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    quorum_driver_types::ExecuteTransactionRequestType,
    utils::to_sender_signed_transaction,
};
use itertools::Itertools;
use jsonrpsee::http_client::HttpClient;

use crate::{
    coin_api::execute_move_call,
    common::{
        ApiTestSetup, force_new_epoch_and_wait, indexer_wait_for_checkpoint,
        indexer_wait_for_object, indexer_wait_for_optimistic_transactions_count,
        node_wait_for_object, publish_test_move_package,
        start_test_cluster_with_read_write_indexer,
    },
};

type TxBytes = Base64;
type Signatures = Vec<Base64>;

// Specifies the number of attempts for test cases that may fail
// nondeterministically, such as those affected by race conditions. Increasing
// this value improves the likelihood of catching errors but also increases test
// execution time.
const NON_DETERMINISTIC_TESTS_REPETITIONS: usize = 20;

async fn prepare_and_sign_object_transfer_tx(
    sender: Address,
    sender_key: AccountPrivateKey,
    receiver: Address,
    object_to_transfer: ObjectReference,
    gas: ObjectReference,
) -> (TxBytes, Signatures) {
    let tx_builder = TestTransactionBuilder::new(sender, gas, 1000);
    let tx_data = tx_builder.transfer(object_to_transfer, receiver).build();
    let signed_transaction = to_sender_signed_transaction(tx_data, &sender_key);
    signed_transaction.to_tx_bytes_and_signatures()
}

fn assert_transaction_success(res: &IotaTransactionBlockResponse) {
    assert_eq!(
        res.status_ok(),
        Some(true),
        "Transaction failed with status: {:?}, errors: {:?}",
        res.effects.as_ref().map(|e| e.status()),
        res.errors
    );
}

async fn get_counter_value(counter_obj_id: ObjectId, client: &HttpClient) -> u64 {
    let counter_content = client
        .get_object(
            counter_obj_id,
            Some(IotaObjectDataOptions::new().with_content()),
        )
        .await
        .unwrap()
        .data
        .unwrap()
        .content
        .unwrap();

    let value_field = &counter_content
        .try_as_move()
        .unwrap()
        .fields
        .read_dynamic_field_value("value")
        .unwrap();

    if let IotaMoveValue::String(counter_value_str) = &value_field {
        counter_value_str.parse().unwrap()
    } else {
        panic!(
            "Counter value field is not a string (expected u64 serialized as string), got: {value_field:?}"
        );
    }
}

#[test]
fn dry_run_transaction_block() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;
        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
        let receiver = Address::random();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(NANOS_PER_IOTA),
                sender,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let object_to_transfer = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(NANOS_PER_IOTA),
                sender,
            )
            .await;
        indexer_wait_for_object(
            client,
            object_to_transfer.object_id,
            object_to_transfer.version,
        )
        .await;

        let (tx_bytes, signatures) = prepare_and_sign_object_transfer_tx(
            sender,
            sender_key,
            receiver,
            object_to_transfer,
            gas_ref,
        )
        .await;

        let dry_run_tx_block_resp = client
            .dry_run_transaction_block(tx_bytes.clone())
            .await
            .unwrap();

        let indexer_tx_response = client
            .execute_transaction_block(
                tx_bytes,
                signatures,
                Some(
                    IotaTransactionBlockResponseOptions::new()
                        .with_effects()
                        .with_object_changes()
                        .with_balance_changes()
                        .with_events()
                        .with_input(),
                ),
                Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
            )
            .await
            .unwrap();

        assert_eq!(
            *indexer_tx_response.effects.as_ref().unwrap().status(),
            IotaExecutionStatus::Success
        );
        assert!(
            dry_run_tx_block_resp
                .effects
                .mutated()
                .iter()
                .any(|obj| obj.reference.object_id == object_to_transfer.object_id)
        );

        assert_eq!(
            indexer_tx_response.object_changes.unwrap(),
            dry_run_tx_block_resp.object_changes
        );

        assert_eq!(
            indexer_tx_response.balance_changes.unwrap(),
            dry_run_tx_block_resp.balance_changes
        );

        assert_eq!(
            indexer_tx_response.events.unwrap(),
            dry_run_tx_block_resp.events
        );

        assert_eq!(
            indexer_tx_response.transaction.unwrap().data,
            dry_run_tx_block_resp.input
        );
    });
}

/// A transaction carrying no gas payment is simulated against a mock gas coin
/// the node mints, and the response reports the transaction that ran rather
/// than the one that was sent: the mock coin in the payment, the epoch's
/// reference gas price, and the gas charged in place of the zero budget.
///
/// The mock coin is not the caller's, so no balance change is attributed to it
/// — the same way the node's own JSON-RPC reports it.
#[test]
fn dry_run_transaction_block_without_gas_payment() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;
        let sender = Address::random();
        let receiver = Address::random();

        let mut builder = ProgrammableTransactionBuilder::new();
        builder.transfer_iota(receiver, Some(1_000));
        let pt = builder.finish();

        // No gas payment, no price and no budget: the node resolves all of it.
        let tx_data = Transaction::V1(TransactionV1 {
            kind: TransactionKind::new_programmable(pt),
            sender,
            gas_payment: GasPayment {
                objects: vec![],
                owner: sender,
                price: 0,
                budget: 0,
            },
            expiration: TransactionExpiration::None,
        });
        let tx_bytes = Base64::from_bytes(&bcs::to_bytes(&tx_data).unwrap());

        let response = client.dry_run_transaction_block(tx_bytes).await.unwrap();
        assert_eq!(*response.effects.status(), IotaExecutionStatus::Success);

        // The gas the simulation resolved comes back in place of the zeros.
        let reported_gas = response.input.gas_data();
        assert_eq!(
            reported_gas.payment.len(),
            1,
            "the mock gas coin should be reported in the gas payment"
        );
        assert_eq!(
            reported_gas.price,
            cluster.get_reference_gas_price().await,
            "the reported price should be the one the simulation charged at"
        );
        let gas_used = response.effects.gas_cost_summary().gas_used();
        assert_ne!(gas_used, 0, "a successful transfer has to cost something");
        assert_eq!(
            reported_gas.budget, gas_used,
            "a zero budget should come back as the gas the simulation charged"
        );

        // The mock coin pays the gas, but it is not the caller's coin, so its
        // balance change is not reported.
        let mock_coin = reported_gas.payment[0].object_id;
        assert!(
            !response
                .balance_changes
                .iter()
                .any(|change| change.owner == Owner::Address(sender)),
            "no balance change should be attributed to the mock gas coin's owner, got {:?}",
            response.balance_changes
        );
        assert!(
            response
                .object_changes
                .iter()
                .any(|change| change.object_id() == mock_coin),
            "object changes should still report the mock gas coin, got {:?}",
            response.object_changes
        );
    });
}

/// Dry-running a publish decodes an event the new package's `init` emits.
///
/// The event's type is defined only by the package being published, which was
/// never committed and so is not in the database. Decoding it requires
/// resolving the type against the objects the simulation wrote. Without that
/// the payload comes back undecoded.
///
/// Uses the test smart contract under `tests/data/publish_with_event`.
#[test]
fn dry_run_publish_resolves_events_of_the_published_package() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;
        let (address, _): (_, AccountPrivateKey) = get_key_pair();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(10 * NANOS_PER_IOTA),
                address,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.extend(["tests", "data", "publish_with_event"]);
        let compiled_package = BuildConfig::new_for_testing().build(&path).unwrap();
        let compiled_modules_bytes = compiled_package.get_package_base64(false);
        let dependencies = compiled_package.get_dependency_storage_package_ids();

        let transaction_bytes: TransactionBlockBytes = client
            .publish(
                address,
                compiled_modules_bytes,
                dependencies,
                Some(gas_ref.object_id),
                100_000_000.into(),
            )
            .await
            .unwrap();

        let response = client
            .dry_run_transaction_block(transaction_bytes.tx_bytes)
            .await
            .unwrap();
        assert_eq!(*response.effects.status(), IotaExecutionStatus::Success);

        assert_eq!(
            response.events.data.len(),
            1,
            "`init` emits exactly one event, got {:?}",
            response.events.data
        );
        let event = &response.events.data[0];
        assert_eq!(event.struct_tag.name().to_string(), "PublishEvent");
        // An unresolved type would leave the payload undecoded.
        assert_eq!(event.parsed_json, serde_json::json!({ "foo": "bar" }));
    });
}

#[test]
fn dev_inspect_transaction_block() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;

        let sender = Address::random();
        let receiver = Address::random();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(10_000_000_000),
                sender,
            )
            .await;

        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let object_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(10_000_000_000),
                sender,
            )
            .await;

        indexer_wait_for_object(client, object_ref.object_id, object_ref.version).await;

        let mut builder = ProgrammableTransactionBuilder::new();
        builder.transfer_object(receiver, object_ref).unwrap();
        let ptb = builder.finish();

        let indexer_devinspect_results = client
            .dev_inspect_transaction_block(
                sender,
                Base64::from_bytes(&TransactionKind::new_programmable(ptb).to_bcs()),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            *indexer_devinspect_results.effects.status(),
            IotaExecutionStatus::Success
        );

        let owner = indexer_devinspect_results
            .effects
            .mutated()
            .iter()
            .find_map(|obj| (obj.reference.object_id == object_ref.object_id).then_some(obj.owner))
            .unwrap();

        assert_eq!(owner, Owner::Address(receiver));

        let latest_checkpoint_seq_number = client
            .get_latest_checkpoint_sequence_number()
            .await
            .unwrap();

        // Ensure that the actual object sequence number remains unchanged after the
        // checkpoint advances
        indexer_wait_for_checkpoint(store, latest_checkpoint_seq_number.into_inner() + 1).await;

        let actual_object_data = client
            .get_object(
                object_ref.object_id,
                Some(IotaObjectDataOptions::new().with_owner()),
            )
            .await
            .unwrap()
            .data
            .unwrap();

        assert_eq!(
            actual_object_data.version, object_ref.version,
            "the object sequence number should not mutate"
        );
        assert_eq!(
            actual_object_data.owner.unwrap(),
            Owner::Address(sender),
            "the initial owner of the object should not change"
        );
    });
}

#[test]
fn execute_transaction_block() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;
        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
        let receiver = Address::random();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(NANOS_PER_IOTA),
                sender,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let object_to_transfer = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(NANOS_PER_IOTA),
                sender,
            )
            .await;
        indexer_wait_for_object(
            client,
            object_to_transfer.object_id,
            object_to_transfer.version,
        )
        .await;

        let object_to_transfer_id = object_to_transfer.object_id;

        let (tx_bytes, signatures) = prepare_and_sign_object_transfer_tx(
            sender,
            sender_key,
            receiver,
            object_to_transfer,
            gas_ref,
        )
        .await;

        let indexer_tx_response = client
            .execute_transaction_block(
                tx_bytes,
                signatures,
                Some(IotaTransactionBlockResponseOptions::new().with_effects()),
                Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
            )
            .await
            .unwrap();
        assert_eq!(indexer_tx_response.status_ok(), Some(true));

        let (seq_num, owner) = indexer_tx_response
            .effects
            .unwrap()
            .mutated()
            .iter()
            .find_map(|obj| {
                (obj.reference.object_id == object_to_transfer_id)
                    .then_some((obj.reference.version, obj.owner))
            })
            .unwrap();

        assert_eq!(owner, Owner::Address(receiver));

        let actual_object_info = client
            .get_object(
                object_to_transfer_id,
                Some(IotaObjectDataOptions::new().with_owner()),
            )
            .await
            .unwrap();

        assert_eq!(actual_object_info.data.as_ref().unwrap().version, seq_num);
        assert_eq!(
            actual_object_info.data.unwrap().owner.unwrap(),
            Owner::Address(receiver)
        );
    });
}

#[test]
fn optimistic_objects_are_finalized() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;

        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
        let receiver = Address::random();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(NANOS_PER_IOTA),
                sender,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let object_to_transfer = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(NANOS_PER_IOTA),
                sender,
            )
            .await;
        indexer_wait_for_object(
            client,
            object_to_transfer.object_id,
            object_to_transfer.version,
        )
        .await;

        let (tx_bytes, signatures) = prepare_and_sign_object_transfer_tx(
            sender,
            sender_key,
            receiver,
            object_to_transfer,
            gas_ref,
        )
        .await;

        let res = client
            .execute_transaction_block(
                tx_bytes,
                signatures,
                Some(IotaTransactionBlockResponseOptions::full_content()),
                None,
            )
            .await
            .unwrap();
        assert_transaction_success(&res);

        // Objects changed by this transaction should be finalized in the DB.
        // Finalized means `finalized_in_cp IS NULL` (optimistic/already finalized)
        // or the checkpoint has been indexed.
        let changed_object_ids: Vec<Vec<u8>> = res
            .object_changes
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|o| match o {
                ObjectChange::Created { object_id, .. }
                | ObjectChange::Mutated { object_id, .. } => Some(object_id.into_bytes().to_vec()),
                _ => None,
            })
            .collect();
        let max_cp: i64 = store
            .get_latest_checkpoint_sequence_number()
            .await
            .unwrap()
            .unwrap() as i64;
        let blocking_cp = store.blocking_cp();
        let non_finalized_count: i64 = spawn_blocking_task(move || {
            read_only_blocking!(&blocking_cp, |conn| {
                objects::table
                    .filter(objects::object_id.eq_any(&changed_object_ids))
                    .filter(
                        objects::finalized_in_cp
                            .is_not_null()
                            .and(objects::finalized_in_cp.gt(max_cp)),
                    )
                    .count()
                    .get_result::<i64>(conn)
            })
        })
        .await
        .expect("failed to join Tokio blocking task")
        .unwrap();

        assert_eq!(
            non_finalized_count, 0,
            "All objects should be finalized after optimistic or checkpoint indexing"
        );
    });
}

#[test]
fn test_consecutive_modifications_of_owned_object() -> Result<(), anyhow::Error> {
    let ApiTestSetup {
        runtime,
        cluster,
        client,
        ..
    } = ApiTestSetup::get_or_init();
    runtime.block_on(async move {
        let (address, key): (_, AccountPrivateKey) = get_key_pair();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(500_000_000),
                address,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;
        let coin_to_split = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(500_000_000),
                address,
            )
            .await;
        indexer_wait_for_object(client, coin_to_split.object_id, coin_to_split.version).await;

        for _ in 0..NON_DETERMINISTIC_TESTS_REPETITIONS {
            let tx_data = client
                .split_coin_equal(
                    address,
                    coin_to_split.object_id,
                    2.into(),
                    Some(gas_ref.object_id),
                    10_000_000.into(),
                )
                .await?
                .to_data()
                .unwrap();
            let signed_transaction = to_sender_signed_transaction(tx_data, &key);
            let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();
            let res = client
                .execute_transaction_block(
                    tx_bytes,
                    signatures,
                    Some(IotaTransactionBlockResponseOptions::full_content()),
                    None,
                )
                .await?;
            assert_transaction_success(&res);
        }

        let objects = client
            .get_owned_objects(address, None, None, None)
            .await?
            .data;

        // 2 gas coins + N coins created by 'split_coin_equal'
        assert_eq!(NON_DETERMINISTIC_TESTS_REPETITIONS + 2, objects.len());
        Ok(())
    })
}

#[test]
fn test_consecutive_wrap_unwrap() -> Result<(), anyhow::Error> {
    let ApiTestSetup {
        runtime,
        store,
        cluster,
        client,
    } = ApiTestSetup::get_or_init();
    runtime.block_on(async move {
        indexer_wait_for_checkpoint(store, 1).await;
        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(10_000_000_000),
                sender,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let (res, package_id) = deploy_basics_pkg(sender, &sender_key, client).await;

        let upgrade_cap = res
            .object_changes
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|o| match o {
                ObjectChange::Created { object_id, .. } => Some(object_id),
                _ => None,
            })
            .exactly_one()
            .unwrap();

        let basic_obj = create_basic_object(sender, &sender_key, client, &package_id).await?;

        for _ in 0..NON_DETERMINISTIC_TESTS_REPETITIONS {
            let (res, wrapped_obj_id) =
                wrap_basic_object(sender, &sender_key, client, &package_id, &basic_obj)
                    .await
                    .unwrap();
            assert_transaction_success(&res);

            let objects = client
                .get_owned_objects(sender, None, None, None)
                .await?
                .data
                .iter()
                .map(|o| o.object_id().unwrap())
                .sorted()
                .collect::<Vec<_>>();
            assert_eq!(
                objects,
                vec![wrapped_obj_id, *upgrade_cap, gas_ref.object_id]
                    .into_iter()
                    .sorted()
                    .collect::<Vec<_>>()
            );

            let res =
                unwrap_basic_object(sender, &sender_key, client, &package_id, &wrapped_obj_id)
                    .await
                    .unwrap();
            assert_transaction_success(&res);

            let objects = client
                .get_owned_objects(sender, None, None, None)
                .await?
                .data
                .iter()
                .map(|o| o.object_id().unwrap())
                .sorted()
                .collect::<Vec<_>>();
            assert_eq!(
                objects,
                vec![basic_obj, *upgrade_cap, gas_ref.object_id]
                    .into_iter()
                    .sorted()
                    .collect::<Vec<_>>()
            );
        }
        Ok(())
    })
}

#[test]
fn test_execute_transactions_with_shared_objects() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;

        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(10_000_000_000),
                sender,
            )
            .await;

        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let (_, package_id) = deploy_basics_pkg(sender, &sender_key, client).await;

        let (_, counter_obj) = create_counter_object(sender, &sender_key, client, &package_id)
            .await
            .unwrap();

        let res_1 = increment_counter(sender, &sender_key, client, &package_id, &counter_obj, None)
            .await
            .unwrap();
        assert_eq!(res_1.status_ok(), Some(true));

        let res_2 = increment_counter(sender, &sender_key, client, &package_id, &counter_obj, None)
            .await
            .unwrap();
        assert_eq!(res_2.status_ok(), Some(true));

        assert_ne!(res_1.digest, res_2.digest);
    });
}

#[test]
fn test_parallel_shared_object_updates() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime
        .block_on(async {
            indexer_wait_for_checkpoint(store, 1).await;

            let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();
            let rgp = cluster.get_reference_gas_price().await;
            let range = 0..NON_DETERMINISTIC_TESTS_REPETITIONS;
            let gas_objs: Vec<_> = range
                .map(|_| cluster.fund_address_and_return_gas(rgp, Some(10_000_000_000), sender))
                .collect::<FuturesUnordered<_>>()
                .collect::<Vec<_>>()
                .await;

            for gas in gas_objs.iter() {
                indexer_wait_for_object(client, gas.object_id, gas.version).await;
            }

            let (res, package_id) = deploy_basics_pkg(sender, &sender_key, client).await;
            assert_transaction_success(&res);

            let (_, counter_obj) = create_counter_object(sender, &sender_key, client, &package_id)
                .await
                .unwrap();

            for i in 0..NON_DETERMINISTIC_TESTS_REPETITIONS {
                let transaction_results: Vec<_> = gas_objs
                    .iter()
                    .map(|gas| {
                        increment_counter(
                            sender,
                            &sender_key,
                            client,
                            &package_id,
                            &counter_obj,
                            Some(gas.object_id),
                        )
                    })
                    .collect::<FuturesUnordered<_>>()
                    .try_collect()
                    .await
                    .unwrap();
                for res in &transaction_results {
                    assert_transaction_success(res);
                }

                let expected_count = ((i + 1) * NON_DETERMINISTIC_TESTS_REPETITIONS) as u64;
                let counter_value = get_counter_value(counter_obj, client).await;
                assert_eq!(
                    counter_value, expected_count,
                    "Counter value should be {expected_count} but was {counter_value} at iteration {i}"
                );
            }

            Ok::<(), IndexerError>(())
        })
        .unwrap();
}

#[test]
fn test_repeated_tx_execution() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime
        .block_on(async {
            indexer_wait_for_checkpoint(store, 1).await;

            let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

            let gas_ref = cluster
                .fund_address_and_return_gas(
                    cluster.get_reference_gas_price().await,
                    Some(10_000_000_000),
                    sender,
                )
                .await;
            indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

            let (res, package_id) = deploy_basics_pkg(sender, &sender_key, client).await;
            assert_transaction_success(&res);

            let (_, counter_obj) = create_counter_object(sender, &sender_key, client, &package_id)
                .await
                .unwrap();

            let transaction_bytes: TransactionBlockBytes = client
                .move_call(
                    sender,
                    package_id,
                    "counter".to_string(),
                    "increment".to_string(),
                    type_args![].unwrap(),
                    call_args!(counter_obj).unwrap(),
                    Some(gas_ref.object_id),
                    10_000_000.into(),
                    None,
                )
                .await
                .unwrap();
            let signed_transaction =
                to_sender_signed_transaction(transaction_bytes.to_data().unwrap(), &sender_key);
            let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();

            let res_1 = client
                .execute_transaction_block(
                    tx_bytes.clone(),
                    signatures.clone(),
                    Some(IotaTransactionBlockResponseOptions::new().with_effects()),
                    Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
                )
                .await
                .unwrap();

            let res_2 = client
                .execute_transaction_block(
                    tx_bytes,
                    signatures,
                    Some(IotaTransactionBlockResponseOptions::new().with_effects()),
                    None,
                )
                .await
                .unwrap();

            assert_eq!(res_1.status_ok(), Some(true));
            assert_eq!(res_2.status_ok(), Some(true));
            assert_eq!(res_1.digest, res_2.digest);

            Ok::<(), IndexerError>(())
        })
        .unwrap();
}

#[test]
fn test_parallel_repeated_tx_execution() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime
        .block_on(async {
            indexer_wait_for_checkpoint(store, 1).await;

            let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

            let gas_ref = cluster
                .fund_address_and_return_gas(
                    cluster.get_reference_gas_price().await,
                    Some(10_000_000_000),
                    sender,
                )
                .await;
            indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

            let (res, package_id) = deploy_basics_pkg(sender, &sender_key, client).await;
            assert_transaction_success(&res);

            let (_, counter_obj) = create_counter_object(sender, &sender_key, client, &package_id)
                .await
                .unwrap();

            let transaction_bytes: TransactionBlockBytes = client
                .move_call(
                    sender,
                    package_id,
                    "counter".to_string(),
                    "increment".to_string(),
                    type_args![].unwrap(),
                    call_args!(counter_obj).unwrap(),
                    Some(gas_ref.object_id),
                    10_000_000.into(),
                    None,
                )
                .await
                .unwrap();
            let signed_transaction =
                to_sender_signed_transaction(transaction_bytes.to_data().unwrap(), &sender_key);
            let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();

            let range = 0..NON_DETERMINISTIC_TESTS_REPETITIONS;
            let transaction_results: Vec<_> = range
                .map(|_| {
                    client.execute_transaction_block(
                        tx_bytes.clone(),
                        signatures.clone(),
                        Some(IotaTransactionBlockResponseOptions::new().with_effects()),
                        None,
                    )
                })
                .collect::<FuturesUnordered<_>>()
                .try_collect()
                .await
                .unwrap();

            assert!(
                transaction_results
                    .iter()
                    .all(|res| res.status_ok() == Some(true))
            );

            let tx_digest = transaction_results[0].digest;
            assert!(
                transaction_results
                    .iter()
                    .all(|res| res.digest == tx_digest)
            );

            Ok::<(), IndexerError>(())
        })
        .unwrap();
}

#[test]
fn test_repeatedly_update_display() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;

        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(10_000_000_000),
                sender,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let (res, package_id) = deploy_bear_pkg(sender, &sender_key, client).await;
        let display_obj_id = ObjectId::from_prefixed_short_hex(
            res.events.unwrap().data[0].parsed_json.as_object().unwrap()["id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();

        let (_, bear_id) = create_new_bear(sender, &sender_key, client, &package_id, "bear name")
            .await
            .unwrap();

        let bear_type_tag = TypeTag::Struct(Box::new(StructTag::new(
            package_id,
            Identifier::from_static("demo_bear"),
            Identifier::from_static("DemoBear"),
            Vec::new(),
        )));

        for n in 0..NON_DETERMINISTIC_TESTS_REPETITIONS {
            let new_bear_description = format!("Bear description {n}");

            let res = update_display_object(
                sender,
                &sender_key,
                client,
                &display_obj_id,
                bear_type_tag.clone(),
                "description",
                &new_bear_description,
            )
            .await
            .unwrap();
            assert_transaction_success(&res);

            let res = bump_display_object_version(
                sender,
                &sender_key,
                client,
                &display_obj_id,
                bear_type_tag.clone(),
            )
            .await
            .unwrap();
            assert_transaction_success(&res);

            let res = client
                .get_object(bear_id, Some(IotaObjectDataOptions::new().with_display()))
                .await
                .unwrap();

            let actual_description =
                res.data.unwrap().display.unwrap().data.unwrap()["description"].clone();

            assert_eq!(actual_description, new_bear_description);
        }
    });
}

/// The display info of an object type must be indexed even when the package
/// author never calls `display::update_version`, in which case no
/// `VersionUpdated` event exists and the fields can only be read from the
/// `Display` object created on publish.
#[test]
fn test_display_indexed_without_version_update() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;

        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(10_000_000_000),
                sender,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let (_, _, nft_id) =
            deploy_display_no_version_update_pkg_and_mint_nft(sender, &sender_key, client, "gift")
                .await
                .unwrap();

        let res = client
            .get_object(nft_id, Some(IotaObjectDataOptions::new().with_display()))
            .await
            .unwrap();
        let display_fields = res.data.unwrap().display.unwrap().data.unwrap();

        assert_eq!(display_fields["name"], "gift");
        assert_eq!(display_fields["description"], "An NFT with display");
    });
}

/// A later `VersionUpdated` event must take precedence over the display info
/// previously indexed from the `Display` object.
#[test]
fn test_version_update_overrides_display_indexed_from_object() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;

        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(10_000_000_000),
                sender,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let (package_id, display_obj_id, nft_id) =
            deploy_display_no_version_update_pkg_and_mint_nft(sender, &sender_key, client, "gift")
                .await
                .unwrap();

        let nft_type_tag = TypeTag::Struct(Box::new(StructTag::new(
            package_id,
            Identifier::from_static("display_no_version_update"),
            Identifier::from_static("Nft"),
            Vec::new(),
        )));

        let res = update_display_object(
            sender,
            &sender_key,
            client,
            &display_obj_id,
            nft_type_tag.clone(),
            "description",
            "An updated NFT with display",
        )
        .await
        .unwrap();
        assert_transaction_success(&res);

        let res =
            bump_display_object_version(sender, &sender_key, client, &display_obj_id, nft_type_tag)
                .await
                .unwrap();
        assert_transaction_success(&res);

        let res = client
            .get_object(nft_id, Some(IotaObjectDataOptions::new().with_display()))
            .await
            .unwrap();
        let display_fields = res.data.unwrap().display.unwrap().data.unwrap();

        assert_eq!(display_fields["description"], "An updated NFT with display");
        assert_eq!(display_fields["name"], "gift");
    });
}

#[tokio::test]
async fn test_optimistic_tables_pruning() -> IndexerResult<()> {
    let (cluster, store, client) = &start_test_cluster_with_read_write_indexer(
        Some("test_optimistic_tables_pruning"),
        None,
        Some(RetentionConfig::new(1, Default::default())),
    )
    .await;
    indexer_wait_for_checkpoint(store, 1).await;

    let txs_per_epoch = [16u64, 22, 18];

    let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

    let gas = cluster
        .fund_address_and_return_gas(
            cluster.get_reference_gas_price().await,
            Some(10_000_000_000),
            sender,
        )
        .await;
    indexer_wait_for_object(client, gas.object_id, gas.version).await;

    let (deploy_res, package_id) = deploy_basics_pkg(sender, &sender_key, client).await;
    let (create_res, counter_obj) = create_counter_object(sender, &sender_key, client, &package_id)
        .await
        .unwrap();
    // Count how many of the setup txs were optimistically indexed
    let setup_optimistic_count = [&deploy_res, &create_res]
        .iter()
        .filter(|r| r.checkpoint.is_none())
        .count() as u64;
    indexer_wait_for_optimistic_transactions_count(store, setup_optimistic_count).await;
    force_new_epoch_and_wait(store, cluster).await;

    // For each epoch, send transactions and track how many were optimistically
    // indexed. The checkpoint indexer may beat the optimistic indexer for some
    // transactions (returning a checkpoint in the response), so we cannot
    // assume all submitted txs land in the optimistic_transactions table.
    let mut optimistic_counts = Vec::new();
    for &tx_count in &txs_per_epoch {
        let mut optimistic_in_epoch = 0u64;
        for _ in 0..tx_count {
            let res =
                increment_counter(sender, &sender_key, client, &package_id, &counter_obj, None)
                    .await
                    .unwrap();
            assert_transaction_success(&res);
            // checkpoint == None means optimistic indexing won
            if res.checkpoint.is_none() {
                optimistic_in_epoch += 1;
            }
        }
        optimistic_counts.push(optimistic_in_epoch);
        indexer_wait_for_optimistic_transactions_count(store, optimistic_in_epoch).await;
        force_new_epoch_and_wait(store, cluster).await;
    }

    // We are now past the last epoch. With epochs_to_keep=1, the previous
    // epoch's optimistic transactions should still be present (not yet pruned
    // because pruning of the current epoch's data only happens once a new
    // optimistic tx arrives in the next epoch).
    let last_epoch_optimistic = *optimistic_counts.last().unwrap();
    indexer_wait_for_optimistic_transactions_count(store, last_epoch_optimistic).await;

    Ok(())
}

pub(crate) async fn create_basic_object(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    package_id: &ObjectId,
) -> Result<ObjectId, anyhow::Error> {
    let res = execute_move_call(
        client,
        address,
        address_key,
        *package_id,
        "object_basics".to_string(),
        "create".to_string(),
        type_args![].unwrap(),
        call_args!(0, address).unwrap(),
        None,
    )
    .await?;

    let basic_obj_id = res
        .effects
        .unwrap()
        .created()
        .iter()
        .exactly_one()
        .unwrap()
        .object_id();
    Ok(basic_obj_id)
}

async fn wrap_basic_object(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    package_id: &ObjectId,
    object_id: &ObjectId,
) -> Result<(IotaTransactionBlockResponse, ObjectId), anyhow::Error> {
    let res = execute_move_call(
        client,
        address,
        address_key,
        *package_id,
        "object_basics".to_string(),
        "wrap".to_string(),
        type_args![].unwrap(),
        call_args!(object_id).unwrap(),
        None,
    )
    .await?;

    let wrapped_obj_id = res
        .effects
        .as_ref()
        .unwrap()
        .created()
        .iter()
        .exactly_one()
        .unwrap()
        .object_id();

    Ok((res, wrapped_obj_id))
}

async fn unwrap_basic_object(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    package_id: &ObjectId,
    object_id: &ObjectId,
) -> Result<IotaTransactionBlockResponse, anyhow::Error> {
    execute_move_call(
        client,
        address,
        address_key,
        *package_id,
        "object_basics".to_string(),
        "unwrap".to_string(),
        type_args![].unwrap(),
        call_args!(object_id).unwrap(),
        None,
    )
    .await
}

async fn update_display_object(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    display_object_id: &ObjectId,
    display_obj_type_tag: TypeTag,
    name_to_update: &str,
    new_value: &str,
) -> Result<IotaTransactionBlockResponse, anyhow::Error> {
    execute_move_call(
        client,
        address,
        address_key,
        ObjectId::FRAMEWORK,
        "display".to_string(),
        "edit".to_string(),
        type_args![display_obj_type_tag].unwrap(),
        call_args!(
            display_object_id,
            name_to_update.to_string(),
            new_value.to_string()
        )
        .unwrap(),
        None,
    )
    .await
}

async fn bump_display_object_version(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    display_object_id: &ObjectId,
    display_obj_type_tag: TypeTag,
) -> Result<IotaTransactionBlockResponse, anyhow::Error> {
    execute_move_call(
        client,
        address,
        address_key,
        ObjectId::FRAMEWORK,
        "display".to_string(),
        "update_version".to_string(),
        type_args![display_obj_type_tag].unwrap(),
        call_args!(display_object_id).unwrap(),
        None,
    )
    .await
}

async fn create_counter_object(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    package_id: &ObjectId,
) -> Result<(IotaTransactionBlockResponse, ObjectId), anyhow::Error> {
    let res = execute_move_call(
        client,
        address,
        address_key,
        *package_id,
        "counter".to_string(),
        "create".to_string(),
        type_args![].unwrap(),
        call_args!().unwrap(),
        None,
    )
    .await?;

    let counter_obj_id = res
        .effects
        .as_ref()
        .unwrap()
        .created()
        .iter()
        .exactly_one()
        .unwrap()
        .object_id();
    Ok((res, counter_obj_id))
}

async fn increment_counter(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    package_id: &ObjectId,
    counter_id: &ObjectId,
    gas: Option<ObjectId>,
) -> Result<IotaTransactionBlockResponse, anyhow::Error> {
    execute_move_call(
        client,
        address,
        address_key,
        *package_id,
        "counter".to_string(),
        "increment".to_string(),
        type_args![].unwrap(),
        call_args!(counter_id).unwrap(),
        gas,
    )
    .await
}

async fn create_new_bear(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    package_id: &ObjectId,
    name: &str,
) -> Result<(IotaTransactionBlockResponse, ObjectId), anyhow::Error> {
    let module = "demo_bear".to_string();
    let function = "new".to_string();

    let gas = client
        .get_all_coins(address, None, None)
        .await
        .unwrap()
        .data[0]
        .object_ref();

    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        let name_arg = builder.pure(name)?;
        let bear = builder.programmable_move_call(
            *package_id,
            Identifier::from_str(&module)?,
            Identifier::from_str(&function)?,
            vec![],
            vec![name_arg],
        );
        builder.transfer_arg(address, bear);
        builder.finish()
    };

    let tx_builder = TestTransactionBuilder::new(address, gas, 1000);
    let tx_data = tx_builder.programmable(pt).build();
    let signed_transaction = to_sender_signed_transaction(tx_data, address_key);
    let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();

    let res = client
        .execute_transaction_block(
            tx_bytes,
            signatures,
            Some(IotaTransactionBlockResponseOptions::full_content()),
            Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
        )
        .await
        .unwrap();

    let bear_id = res
        .effects
        .as_ref()
        .unwrap()
        .created()
        .iter()
        .exactly_one()
        .unwrap()
        .object_id();

    Ok((res, bear_id))
}

pub(crate) async fn deploy_basics_pkg(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
) -> (IotaTransactionBlockResponse, ObjectId) {
    deploy_package(address, address_key, client, "../../examples/move/basics").await
}

async fn deploy_bear_pkg(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
) -> (IotaTransactionBlockResponse, ObjectId) {
    deploy_package(
        address,
        address_key,
        client,
        "../../examples/trading/contracts/demo",
    )
    .await
}

/// Deploys the test package under `tests/data/display_no_version_update`,
/// whose `init` creates a `Display<Nft>` with fields but never calls
/// `display::update_version`, and mints an `Nft` with the given `name`.
///
/// Returns the package id, the `Display<Nft>` object id and the `Nft` id.
async fn deploy_display_no_version_update_pkg_and_mint_nft(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    name: &str,
) -> Result<(ObjectId, ObjectId, ObjectId), anyhow::Error> {
    let (publish_res, package_id) = deploy_package(
        address,
        address_key,
        client,
        "tests/data/display_no_version_update",
    )
    .await;

    // The only event emitted by the publish transaction is `DisplayCreated`,
    // which carries the id of the created `Display<Nft>` object.
    let display_obj_id = ObjectId::from_prefixed_short_hex(
        publish_res.events.unwrap().data[0]
            .parsed_json
            .as_object()
            .unwrap()["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let res = execute_move_call(
        client,
        address,
        address_key,
        package_id,
        "display_no_version_update".to_string(),
        "mint".to_string(),
        type_args![]?,
        call_args!(name.to_string())?,
        None,
    )
    .await?;
    assert_transaction_success(&res);

    let nft_id = res
        .effects
        .as_ref()
        .unwrap()
        .created()
        .iter()
        .exactly_one()
        .unwrap()
        .object_id();

    Ok((package_id, display_obj_id, nft_id))
}

async fn deploy_package(
    address: Address,
    address_key: &AccountPrivateKey,
    client: &HttpClient,
    pkg_path: &str,
) -> (IotaTransactionBlockResponse, ObjectId) {
    let compiled_package = BuildConfig::new_for_testing()
        .build(Path::new(pkg_path))
        .unwrap();
    let compiled_modules_bytes =
        compiled_package.get_package_base64(/* with_unpublished_deps */ false);
    let dependencies = compiled_package.get_dependency_storage_package_ids();

    let tx_bytes: TransactionBlockBytes = client
        .publish(
            address,
            compiled_modules_bytes,
            dependencies,
            None,
            100_000_000.into(),
        )
        .await
        .unwrap();

    let txn = to_sender_signed_transaction(tx_bytes.to_data().unwrap(), address_key);

    let (tx_bytes, signatures) = txn.to_tx_bytes_and_signatures();
    let res = client
        .execute_transaction_block(
            tx_bytes,
            signatures,
            Some(IotaTransactionBlockResponseOptions::full_content()),
            Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
        )
        .await
        .unwrap();

    let package_id = *res
        .object_changes
        .as_ref()
        .unwrap()
        .iter()
        .filter_map(|o| match o {
            ObjectChange::Published { package_id, .. } => Some(package_id),
            _ => None,
        })
        .exactly_one()
        .unwrap();

    (res, package_id)
}

/// Uses the test smart contract under `tests/data/wat_counter`.
#[test]
fn move_view_function_call() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;
        let (address, key): (_, AccountPrivateKey) = get_key_pair();
        let keypair = SimpleKeypair::from(key);
        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(NANOS_PER_IOTA),
                address,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let (object_ref, transaction_response) =
            publish_test_move_package(client, address, &keypair, "wat_counter")
                .await
                .unwrap();

        let object_changes = transaction_response.object_changes.unwrap();
        let (review_id, initial_shared_version) = object_changes
            .into_iter()
            .find_map(|change| match change {
                ObjectChange::Created {
                    object_id,
                    owner: Owner::Shared(initial_shared_version),
                    ..
                } => Some((object_id, initial_shared_version)),
                _ => None,
            })
            .unwrap();
        node_wait_for_object(cluster, review_id, initial_shared_version).await;

        // Test u64 return value, which is cast to string.
        let fn_name = format!("{}::wat_counter::get_counter", object_ref.object_id);
        let view_results = client
            .view_function_call(fn_name, None, vec![call_arg!(review_id).unwrap()])
            .await
            .unwrap();
        assert!(view_results.error().is_none(), "{view_results:?}");
        let return_values = view_results.into_return_values();
        assert_eq!(return_values.len(), 1);
        let wat_number = &return_values[0];
        assert_eq!(wat_number, &IotaMoveValue::String("10".into()));

        // Test struct return value.
        let fn_name = format!("{}::wat_counter::get_wat_object", object_ref.object_id);
        let view_results = client
            .view_function_call(fn_name, None, vec![call_arg!(review_id).unwrap()])
            .await
            .unwrap();
        assert!(view_results.error().is_none(), "{view_results:?}");
        let return_values = view_results.into_return_values();
        assert_eq!(return_values.len(), 1);
        let wat = &return_values[0];
        let IotaMoveValue::Struct(IotaMoveStruct::WithTypes {
            struct_tag: tag,
            fields,
        }) = wat
        else {
            panic!("return value should have been a struct");
        };
        assert_eq!(tag.name().to_string(), "Wat");
        assert!(fields.contains_key(&"counter".to_string()));

        // Test mixed object, bool and address arguments.
        let fn_name = format!("{}::wat_counter::has_address_arg", object_ref.object_id);
        let address =
            Address::from_str("0x0000000000000000000000000000000000000000000000000000000000000001")
                .unwrap();
        let view_results = client
            .view_function_call(
                fn_name,
                None,
                vec![
                    call_arg!(review_id).unwrap(),
                    call_arg!("true").unwrap(),
                    call_arg!(address).unwrap(),
                ],
            )
            .await
            .unwrap();
        assert!(view_results.error().is_none(), "{view_results:?}");
        assert_eq!(
            view_results.into_return_values(),
            vec![IotaMoveValue::Bool(true)]
        );

        // Test that a public function without the #[view] attribute is rejected.
        let fn_name = format!(
            "{}::wat_counter::get_counter_not_view",
            object_ref.object_id
        );
        let err = client
            .view_function_call(fn_name, None, vec![call_arg!(review_id).unwrap()])
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("is not declared as a #[view] function"),
            "{err}"
        );

        // Test that a nonexistent module is rejected.
        let fn_name = format!("{}::nonexistent_module::get_counter", object_ref.object_id);
        let err = client
            .view_function_call(fn_name, None, vec![])
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Module not found in package"),
            "{err}"
        );
    });
}

/// Uses the test smart contract under `tests/data/clever_errors`.
#[test]
fn clever_errors() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;
        let (address, key): (_, AccountPrivateKey) = get_key_pair();
        let keypair = SimpleKeypair::from(key);
        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(10 * NANOS_PER_IOTA),
                address,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let (object_ref, _) = publish_test_move_package(client, address, &keypair, "clever_errors")
            .await
            .unwrap();

        let gas = client
            .get_object(gas_ref.object_id, None)
            .await
            .unwrap()
            .data
            .unwrap()
            .object_ref();
        // Execute a transaction that will fail
        let tx_builder = TestTransactionBuilder::new(address, gas, 1000);
        let tx_data = tx_builder
            .move_call(
                object_ref.object_id,
                "clever_errors",
                "clever_aborter",
                vec![],
            )
            .build();
        let signed_transaction = to_sender_signed_transaction(tx_data, &keypair);
        let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();

        let indexer_tx_response = client
            .execute_transaction_block(
                tx_bytes,
                signatures,
                Some(IotaTransactionBlockResponseOptions::new().with_effects()),
                Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
            )
            .await
            .unwrap();

        // Assert clever error
        let fn_name = format!("{}::clever_errors::clever_aborter", object_ref.object_id);
        let clever_error = "'ENotFound': Element not found in vector 💥 🚀 🌠";
        let expected_error =
            format!("Error in 1st command, from '{fn_name}' (line 13), abort {clever_error}");
        let effects = indexer_tx_response.effects.unwrap();
        let IotaExecutionStatus::Failure { error } = effects.status() else {
            panic!("transaction should have failed");
        };
        assert_eq!(error, &expected_error);

        // Check error in the response as well
        let response_error = indexer_tx_response
            .errors
            .first()
            .expect("execution error should be in the response");
        assert_eq!(response_error, &expected_error);

        // Abort on a constant declaring `#[error(code = ...)]`: the code is
        // rendered alongside the identifier and the constant.
        let gas = effects.gas_object().reference;
        let tx_data = TestTransactionBuilder::new(address, gas, 1000)
            .move_call(
                object_ref.object_id,
                "clever_errors",
                "clever_aborter_with_code",
                vec![],
            )
            .build();
        let signed_transaction = to_sender_signed_transaction(tx_data, &keypair);
        let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();

        let indexer_tx_response = client
            .execute_transaction_block(
                tx_bytes,
                signatures,
                Some(IotaTransactionBlockResponseOptions::new().with_effects()),
                Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
            )
            .await
            .unwrap();

        let fn_name = format!(
            "{}::clever_errors::clever_aborter_with_code",
            object_ref.object_id
        );
        let clever_error = "'ECodedError': Coded clever error";
        let expected_error = format!(
            "Error in 1st command, from '{fn_name}' (line 17), abort(code = 1) {clever_error}"
        );
        let effects = indexer_tx_response.effects.unwrap();
        let IotaExecutionStatus::Failure { error } = effects.status() else {
            panic!("transaction should have failed");
        };
        assert_eq!(error, &expected_error);

        let response_error = indexer_tx_response
            .errors
            .first()
            .expect("execution error should be in the response");
        assert_eq!(response_error, &expected_error);
    });
}

#[test]
fn dry_run_request_add_stake() {
    let ApiTestSetup {
        runtime,
        cluster,
        store,
        client,
    } = ApiTestSetup::get_or_init();

    runtime.block_on(async {
        indexer_wait_for_checkpoint(store, 1).await;
        let sender = Address::random();

        let gas_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(NANOS_PER_IOTA * 10),
                sender,
            )
            .await;
        indexer_wait_for_object(client, gas_ref.object_id, gas_ref.version).await;

        let coin_ref = cluster
            .fund_address_and_return_gas(
                cluster.get_reference_gas_price().await,
                Some(NANOS_PER_IOTA * 2),
                sender,
            )
            .await;
        indexer_wait_for_object(client, coin_ref.object_id, coin_ref.version).await;

        let validator = match client.get_latest_iota_system_state_v2().await.unwrap() {
            IotaSystemStateSummary::V1(s) => s.active_validators[0].iota_address,
            IotaSystemStateSummary::V2(s) => s.active_validators[0].iota_address,
            _ => unimplemented!(
                "a new IotaSystemStateSummary enum variant was added and needs to be handled"
            ),
        };

        let tx_bytes: TransactionBlockBytes = client
            .request_add_stake(
                sender,
                vec![coin_ref.object_id],
                Some((NANOS_PER_IOTA * 2).into()),
                validator,
                Some(gas_ref.object_id),
                100_000_000.into(),
            )
            .await
            .unwrap();

        let dry_run_resp = client
            .dry_run_transaction_block(tx_bytes.tx_bytes)
            .await
            .unwrap();

        assert_eq!(dry_run_resp.effects.status(), &IotaExecutionStatus::Success);
        assert!(!dry_run_resp.balance_changes.is_empty());
    });
}

/// The indexer names the client of each call that it makes to the fullnode
/// for a client, such as a dry run, an execution or a lookup, to the
/// fullnode, which lists the indexer as a forwarder. It passes a refusal of
/// the fullnode on as `ServerIsBusy`. The fullnode denies `127.0.0.2`, so
/// only a request from that address is refused.
// Other systems than Linux do not send 127.0.0.2 to the loopback interface by
// default.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn calls_for_a_client_name_it_to_the_fullnode() -> Result<(), anyhow::Error> {
    use std::{net::IpAddr, time::Duration};

    use iota_types::traffic_control::{
        AccessRule, AccessRuleAction, AccessRules, Forwarder, PolicyConfig,
    };
    use jsonrpsee::types::error::ErrorCode;
    use serde_json::json;

    use crate::common::{DEFAULT_INDEXER_IP, retry_with_timeout, start_indexer_reader};

    const DATABASE_NAME: &str = "write_api_calls_name_their_client";
    const DENIED_CLIENT: &str = "127.0.0.2";
    // The indexer names the address that connects to it. A request that names a
    // listed forwarder is a request of the forwarder, so this client connects
    // from another address.
    const OTHER_CLIENT: &str = "127.0.0.3";
    let policy_config = PolicyConfig {
        access_rules: AccessRules {
            rules: vec![AccessRule {
                action: AccessRuleAction::Deny,
                network: DENIED_CLIENT.to_string(),
            }],
            // The indexer calls the fullnode from loopback.
            forwarders: vec![Forwarder::new("127.0.0.1"), Forwarder::new("::1")],
            ..Default::default()
        },
        dry_run: false,
        ..Default::default()
    };
    let (cluster, store, _) = start_test_cluster_with_read_write_indexer(
        Some(DATABASE_NAME),
        Some(Box::new(move |builder| {
            builder.with_fullnode_policy_config(Some(policy_config))
        })),
        None,
    )
    .await;
    let indexer_url = format!(
        "http://{DEFAULT_INDEXER_IP}:{}",
        start_indexer_reader(cluster.grpc_url(), Some(DATABASE_NAME)).await
    );
    indexer_wait_for_checkpoint(&store, 1).await;

    let publish = cluster
        .test_transaction_builder_with_sender(cluster.get_address_0())
        .await
        .publish_examples("view_functions")
        .build();
    let object_changes = cluster
        .wallet
        .execute_transaction_must_succeed(cluster.wallet.sign_transaction(&publish))
        .await
        .object_changes
        .expect("the response has the object changes");
    let package_id = object_changes
        .iter()
        .find_map(|change| match change {
            ObjectChange::Published { package_id, .. } => Some(*package_id),
            _ => None,
        })
        .expect("the package is published");
    let counter_id = object_changes
        .iter()
        .find_map(|change| match change {
            ObjectChange::Created {
                object_id,
                owner: Owner::Shared(_),
                ..
            } => Some(*object_id),
            _ => None,
        })
        .expect("the package creates a shared counter");
    let (sender, gas) = cluster.wallet.get_one_gas_object().await?.unwrap();
    let transaction =
        TestTransactionBuilder::new(sender, gas, cluster.get_reference_gas_price().await)
            .transfer_iota(None, sender)
            .build();
    let Transaction::V1(transaction_v1) = &transaction else {
        unreachable!("the test transaction is V1")
    };
    let json_rpc_request = |method: &str, params: serde_json::Value| json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let dry_run = json_rpc_request(
        "iota_dryRunTransactionBlock",
        json!([Base64::from_bytes(&bcs::to_bytes(&transaction)?)]),
    );
    let dev_inspect = json_rpc_request(
        "iota_devInspectTransactionBlock",
        json!([
            sender,
            Base64::from_bytes(&bcs::to_bytes(&transaction_v1.kind)?)
        ]),
    );
    let view_call = json_rpc_request(
        "iota_view",
        json!([format!("{package_id}::counter::value"), null, [counter_id]]),
    );
    let signed_transaction = cluster.wallet.sign_transaction(&transaction);
    let (tx_bytes, signatures) = signed_transaction.to_tx_bytes_and_signatures();
    let execution = json_rpc_request(
        "iota_executeTransactionBlock",
        json!([tx_bytes, signatures]),
    );
    let lookup = json_rpc_request(
        "iota_isTransactionIndexedOnNode",
        json!([signed_transaction.digest()]),
    );
    let denied_client = reqwest::Client::builder()
        .local_address(DENIED_CLIENT.parse::<IpAddr>()?)
        .build()?;
    let other_client = reqwest::Client::builder()
        .local_address(OTHER_CLIENT.parse::<IpAddr>()?)
        .build()?;
    let post = async |client: &reqwest::Client, request: &serde_json::Value| {
        client
            .post(&indexer_url)
            .json(request)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()
    };

    // The view call needs the package and the counter in the database of the
    // indexer, so wait until it is served to a client the fullnode does not
    // deny.
    retry_with_timeout(Duration::from_secs(30), || async {
        post(&other_client, &view_call)
            .await
            .get("error")
            .is_none()
            .then_some(())
    })
    .await
    .expect("the view call is served to a client that the fullnode does not deny");
    for request in [&dry_run, &dev_inspect] {
        let response = post(&other_client, request).await;
        assert!(response.get("error").is_none(), "{response}");
    }

    let mut not_refused = Vec::new();
    for request in [&dry_run, &dev_inspect, &view_call, &execution, &lookup] {
        let response = post(&denied_client, request).await;
        if response["error"]["code"] != ErrorCode::ServerIsBusy.code() {
            not_refused.push(format!("{}: {response}", request["method"]));
        }
    }
    assert!(
        not_refused.is_empty(),
        "requests of the denied client that were not refused: {not_refused:#?}"
    );
    // The fullnode serves the same execution and lookup to a client that it
    // does not deny.
    for request in [&execution, &lookup] {
        let response = post(&other_client, request).await;
        assert!(response.get("error").is_none(), "{response}");
    }
    Ok(())
}
