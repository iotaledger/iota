// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Ingestion of `smart_account_keys`: one row per public key attached to a
//! `SmartAccount`, so an account can be found by the `key_id` of its key.
//!
//! A `SmartAccount` can only change its key by sending a transaction itself,
//! which Simulacrum does not support, so the key rotation and removal cases
//! run on a test cluster.

use diesel::{QueryDsl, RunQueryDsl};
use iota_indexer::{
    errors::{Context, IndexerError},
    ingestion::OperationalLevel,
    models::smart_account_keys::StoredSmartAccountKey,
    schema::smart_account_keys,
    store::PgIndexerStore,
};
use iota_json_rpc_api::WriteApiClient;
use iota_json_rpc_types::IotaTransactionBlockResponseOptions;
use iota_sdk_crypto::simple::SimpleKeypair;
use iota_sdk_types::{
    Address, ExecutionStatus, Identifier, ObjectId, ObjectReference, Owner, Transaction,
    TransactionEffects,
};
use iota_test_transaction_builder::{TestTransactionBuilder, publish_package};
use iota_types::{
    effects::TransactionEffectsAPI,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{
        TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE, TransactionAPI, TransactionEnvelope,
    },
};
use jsonrpsee::http_client::HttpClient;
use test_cluster::{
    TestCluster,
    smart_account::{
        CUSTOM_AUTHENTICATOR_FUNCTION, CUSTOM_AUTHENTICATOR_MODULE, account_signed_tx,
        chain_identifier, create_account_tx, created_account, created_key_field,
        custom_authenticator_package_path, ed25519_key, key_id, mutated_object,
        public_key_argument, rotate_public_key_tx, rotate_to_custom_authenticator_tx,
    },
};

use crate::{
    common::{
        indexer_wait_for_checkpoint, indexer_wait_for_latest_checkpoint, indexer_wait_for_object,
        indexer_wait_for_transaction, start_test_cluster_with_read_write_indexer,
    },
    utils::{
        TestSim, emulate_insertion_order_set_earlier_by_optimistic_indexing, read_only_blocking,
    },
};

/// Creating a `SmartAccount` with a key attached adds the row of its key field.
#[tokio::test]
pub async fn key_of_a_new_smart_account_is_indexed() -> Result<(), IndexerError> {
    let mut sim = TestSim::new(OperationalLevel::default(), "ingestion_smart_account_keys");
    let key = ed25519_key(1);
    let effects = sim.execute_signed(create_account_tx(
        &sim.chain_identifier(),
        sim.sender(),
        sim.pick_gas(),
        sim.inner.reference_gas_price(),
        &key,
    ));
    let account = created_account(&effects);
    let field = created_key_field(&effects, account.object_id);
    sim.inner.create_checkpoint();

    let pg_store = sim.start_indexer(None).await;
    indexer_wait_for_checkpoint(&pg_store, 1).await;
    assert_eq!(
        stored_keys(&pg_store).await?,
        vec![expected_row(field, account.object_id, &key)]
    );
    Ok(())
}

/// A key field attached to an object that is not a `SmartAccount` gets no row.
#[tokio::test]
pub async fn key_under_another_object_is_not_indexed() -> Result<(), IndexerError> {
    let mut sim = TestSim::new(
        OperationalLevel::default(),
        "ingestion_smart_account_keys_other_parent",
    );
    let sender = sim.sender();
    let rgp = sim.inner.reference_gas_price();
    let publish = sim.execute_signed(
        TestTransactionBuilder::new(sender, sim.pick_gas(), rgp)
            .publish(custom_authenticator_package_path())
            .build(),
    );
    let package_id = publish
        .created()
        .iter()
        .map(|created| created.reference().object_id)
        .find(|id| {
            sim.inner.with_store(|store| {
                store
                    .get_object(id)
                    .unwrap()
                    .data
                    .opt_object_type()
                    .is_none()
            })
        })
        .expect("the transaction publishes a package");

    let mut builder = ProgrammableTransactionBuilder::new();
    let public_key = public_key_argument(&mut builder, &ed25519_key(2));
    builder.programmable_move_call(
        package_id,
        Identifier::from_static(CUSTOM_AUTHENTICATOR_MODULE),
        Identifier::from_static("create_holder_with_key"),
        vec![],
        vec![public_key],
    );
    let effects = sim.execute_signed(Transaction::new_programmable(
        sender,
        vec![sim.pick_gas()],
        builder.finish(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_HEAVY_COMPUTATION_STORAGE,
        rgp,
    ));
    assert!(
        effects
            .created()
            .iter()
            .any(|created| matches!(created.owner(), Owner::Object(_))),
        "the holder gets a key field"
    );
    sim.inner.create_checkpoint();

    let pg_store = sim.start_indexer(None).await;
    indexer_wait_for_checkpoint(&pg_store, 1).await;
    assert_eq!(stored_keys(&pg_store).await?, vec![]);
    Ok(())
}

/// A transaction the account sends leaves the row of its key field as it is,
/// rotating the key replaces the row, and detaching the key removes it.
#[tokio::test]
pub async fn key_rotation_and_removal_are_indexed() -> Result<(), IndexerError> {
    let (cluster, pg_store, client) = start_test_cluster_with_read_write_indexer(
        "ingestion_smart_account_keys_cluster",
        None,
        None,
    )
    .await;
    check_key_changes(&cluster, &pg_store, &client, Execution::ThroughCluster).await
}

/// A key attached, rotated or detached by a transaction executed through the
/// indexer is in the table when the execution response arrives, no matter if
/// the checkpoint or the optimistic path indexed it.
#[tokio::test]
pub async fn key_changes_are_indexed_when_executed_through_the_indexer() -> Result<(), IndexerError>
{
    let (cluster, pg_store, client) = start_test_cluster_with_read_write_indexer(
        "ingestion_smart_account_keys_through_indexer",
        None,
        None,
    )
    .await;
    check_key_changes(&cluster, &pg_store, &client, Execution::ThroughIndexer).await
}

/// The checkpoint path leaves the key rows of a transaction that the
/// optimistic path claimed in `tx_global_order` to the optimistic path, like
/// the rows of `objects`.
#[tokio::test]
pub async fn key_of_an_optimistic_transaction_is_left_to_the_optimistic_path()
-> Result<(), IndexerError> {
    let mut sim = TestSim::new(
        OperationalLevel::default(),
        "ingestion_smart_account_keys_optimistic_claim",
    );
    let effects = sim.execute_signed(create_account_tx(
        &sim.chain_identifier(),
        sim.sender(),
        sim.pick_gas(),
        sim.inner.reference_gas_price(),
        &ed25519_key(5),
    ));
    sim.inner.create_checkpoint();

    let pg_store = sim
        .start_indexer(Some(
            emulate_insertion_order_set_earlier_by_optimistic_indexing(
                *effects.transaction_digest(),
            ),
        ))
        .await;
    indexer_wait_for_checkpoint(&pg_store, 1).await;
    assert_eq!(stored_keys(&pg_store).await?, vec![]);
    Ok(())
}

/// Where a test sends a transaction, and how it waits for the transaction to
/// be indexed.
enum Execution {
    /// Through the cluster, waiting until the indexer commits the checkpoint
    /// of the transaction.
    ThroughCluster,
    /// Through the indexer's write API, which responds once the transaction
    /// is indexed, by the optimistic path or by the checkpoint path.
    ThroughIndexer,
}

impl Execution {
    /// Executes `tx` and returns its effects once the indexer has the
    /// transaction.
    async fn execute(
        &self,
        cluster: &TestCluster,
        pg_store: &PgIndexerStore,
        client: &HttpClient,
        tx: TransactionEnvelope,
    ) -> TransactionEffects {
        match self {
            Self::ThroughCluster => {
                let effects = cluster.execute_transaction(tx).await;
                indexer_wait_for_transaction(*effects.transaction_digest(), pg_store, client).await;
                effects
            }
            Self::ThroughIndexer => execute_through_indexer(client, tx).await,
        }
    }
}

/// Attaches a key to a new `SmartAccount`, sends a transaction from the
/// account, rotates the key and detaches it, each transaction executed as
/// `execution` says, and checks the rows of `smart_account_keys` after every
/// step.
async fn check_key_changes(
    cluster: &TestCluster,
    pg_store: &PgIndexerStore,
    client: &HttpClient,
    execution: Execution,
) -> Result<(), IndexerError> {
    let chain_identifier = chain_identifier(cluster);
    let sender = cluster.get_address_0();
    let rgp = cluster.get_reference_gas_price().await;

    let key = ed25519_key(3);
    let gas = indexed_gas(cluster, client, rgp, sender).await;
    let tx = create_account_tx(&chain_identifier, sender, gas, rgp, &key);
    let effects = execution
        .execute(cluster, pg_store, client, cluster.sign_transaction(&tx))
        .await;
    let account = created_account(&effects);
    let field = created_key_field(&effects, account.object_id);
    let row = expected_row(field, account.object_id, &key);
    assert_eq!(stored_keys(pg_store).await?, vec![row.clone()]);

    // The account is mutated by every transaction it sends, its key field is
    // not.
    let account_address = Address::from(account.object_id);
    let gas = indexed_gas(cluster, client, rgp, account_address).await;
    let tx = TestTransactionBuilder::new(account_address, gas, rgp)
        .transfer_iota(None, Address::ZERO)
        .build();
    execution
        .execute(
            cluster,
            pg_store,
            client,
            account_signed_tx(account, &key, tx),
        )
        .await;
    assert_eq!(stored_keys(pg_store).await?, vec![row]);

    let new_key = ed25519_key(4);
    let gas = indexed_gas(cluster, client, rgp, account_address).await;
    let tx = rotate_public_key_tx(&chain_identifier, account, gas, rgp, &new_key);
    let effects = execution
        .execute(
            cluster,
            pg_store,
            client,
            account_signed_tx(account, &key, tx),
        )
        .await;
    let field = mutated_object(&effects, field.object_id);
    assert_eq!(
        stored_keys(pg_store).await?,
        vec![expected_row(field, account.object_id, &new_key)]
    );

    let package_id = publish_package(&cluster.wallet, custom_authenticator_package_path())
        .await
        .object_id;
    indexer_wait_for_latest_checkpoint(pg_store, cluster).await;
    let gas = indexed_gas(cluster, client, rgp, account_address).await;
    let tx = rotate_to_custom_authenticator_tx(
        cluster,
        account,
        gas,
        rgp,
        package_id,
        CUSTOM_AUTHENTICATOR_MODULE,
        CUSTOM_AUTHENTICATOR_FUNCTION,
    )
    .await;
    execution
        .execute(
            cluster,
            pg_store,
            client,
            account_signed_tx(account, &new_key, tx),
        )
        .await;
    assert_eq!(stored_keys(pg_store).await?, vec![]);
    Ok(())
}

/// Funds `address` with a gas coin and returns its reference once the indexer
/// has it.
async fn indexed_gas(
    cluster: &TestCluster,
    client: &HttpClient,
    rgp: u64,
    address: Address,
) -> ObjectReference {
    let gas = cluster
        .fund_address_and_return_gas(rgp, Some(20_000_000_000), address)
        .await;
    indexer_wait_for_object(client, gas.object_id, gas.version).await;
    gas
}

/// Executes `tx` through the indexer, asserts that it succeeded, and returns
/// its effects.
async fn execute_through_indexer(
    client: &HttpClient,
    tx: TransactionEnvelope,
) -> TransactionEffects {
    let (tx_bytes, signatures) = tx.to_tx_bytes_and_signatures();
    let response = client
        .execute_transaction_block(
            tx_bytes,
            signatures,
            Some(IotaTransactionBlockResponseOptions::new().with_raw_effects()),
            None,
        )
        .await
        .unwrap();
    let effects: TransactionEffects = bcs::from_bytes(&response.raw_effects).unwrap();
    assert_eq!(*effects.status(), ExecutionStatus::Success, "{response:?}");
    effects
}

/// Returns all rows of `smart_account_keys`.
async fn stored_keys(
    pg_store: &PgIndexerStore,
) -> Result<Vec<StoredSmartAccountKey>, IndexerError> {
    read_only_blocking!(&pg_store.blocking_cp(), |conn| {
        smart_account_keys::table
            .order(smart_account_keys::object_id)
            .load::<StoredSmartAccountKey>(conn)
    })
    .context("Failed reading smart account keys from PostgresDB")
}

/// The row for the key field `field` of `account`, holding `key`.
fn expected_row(
    field: ObjectReference,
    account: ObjectId,
    key: &SimpleKeypair,
) -> StoredSmartAccountKey {
    StoredSmartAccountKey {
        object_id: field.object_id.as_bytes().to_vec(),
        object_version: field.version.as_u64() as i64,
        account_id: account.as_bytes().to_vec(),
        key_id: key_id(&key.public_key()).to_vec(),
    }
}
