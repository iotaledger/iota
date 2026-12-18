// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Tests for the node-internal [`TransactionBuilderLedgerClient`]
//! implementation: the SDK `TransactionBuilder` resolves objects, gas, and
//! protocol parameters directly from a fullnode's local state, without going
//! through a public API.

use iota_macros::sim_test;
use iota_sdk_transaction_builder::{TransactionBuilder, TransactionBuilderLedgerClient};
use iota_sdk_types::{StructTag, Transaction};
use iota_swarm_config::genesis_config::DEFAULT_NUMBER_OF_OBJECT_PER_ACCOUNT;
use test_cluster::TestClusterBuilder;

#[sim_test]
async fn transaction_builder_via_node_internal_client() {
    let test_cluster = TestClusterBuilder::new()
        .disable_fullnode_pruning()
        .build()
        .await;
    let sender = test_cluster.get_address_0();
    let recipient = test_cluster.get_address_1();

    let client = test_cluster
        .fullnode_handle
        .iota_node
        .with(|node| node.transaction_builder_ledger_client());

    // Reads against local state.
    let reference_gas_price = client
        .reference_gas_price(None)
        .await
        .unwrap()
        .expect("current epoch always has a reference gas price");
    assert!(reference_gas_price > 0);

    let protocol_config = client.protocol_config().await.unwrap();
    let max_tx_gas: u64 = protocol_config
        .attribute("max_tx_gas")
        .expect("the protocol config carries a max_tx_gas attribute")
        .parse()
        .expect("attribute values are stringified numbers");
    assert!(max_tx_gas > 0);
    assert!(
        protocol_config
            .attribute("max_gas_payment_objects")
            .is_some()
    );

    // Without a limit, the default page size covers every genesis gas coin.
    let full_page = client
        .objects(Some(StructTag::new_gas_coin()), sender, None, None)
        .await
        .unwrap();
    assert_eq!(
        full_page.data.len(),
        DEFAULT_NUMBER_OF_OBJECT_PER_ACCOUNT,
        "the full listing returns every genesis gas coin of the account",
    );
    assert!(full_page.next_cursor.is_none());

    // A zero limit is rejected, as the gRPC server rejects a zero page size.
    let error = client
        .objects(Some(StructTag::new_gas_coin()), sender, None, Some(0))
        .await
        .unwrap_err();
    assert!(
        matches!(error, iota_node_transaction_builder::Error::ZeroLimit),
        "unexpected error: {error:?}"
    );

    // Owned-object listing with cursor pagination through the gRPC indexes.
    let first_page = client
        .objects(Some(StructTag::new_gas_coin()), sender, None, Some(1))
        .await
        .unwrap();
    assert_eq!(first_page.data.len(), 1);
    let cursor = first_page
        .next_cursor
        .clone()
        .expect("test accounts start with multiple gas coins");
    let second_page = client
        .objects(
            Some(StructTag::new_gas_coin()),
            sender,
            Some(cursor.clone()),
            Some(1),
        )
        .await
        .unwrap();
    assert_eq!(second_page.data.len(), 1);
    assert_ne!(first_page.data[0].id(), second_page.data[0].id());

    // Walking one object per page returns every coin exactly once; the loop
    // is bounded so a cursor that does not advance fails instead of hanging.
    let mut walked = Vec::new();
    let mut page_cursor = None;
    for _ in 0..DEFAULT_NUMBER_OF_OBJECT_PER_ACCOUNT + 2 {
        let page = client
            .objects(
                Some(StructTag::new_gas_coin()),
                sender,
                page_cursor.clone(),
                Some(1),
            )
            .await
            .unwrap();
        walked.extend(page.data.iter().map(|object| object.id()));
        page_cursor = page.next_cursor;
        if page_cursor.is_none() {
            break;
        }
    }
    assert!(
        page_cursor.is_none(),
        "the cursor did not advance to the end"
    );
    let expected: Vec<_> = full_page.data.iter().map(|object| object.id()).collect();
    assert_eq!(
        walked, expected,
        "a page-by-page walk must equal the full listing"
    );

    // The cursor is bound to the request that produced it: replaying it
    // with a different owner or type filter is rejected instead of silently
    // resuming from a meaningless position.
    let mismatched_owner = client
        .objects(
            Some(StructTag::new_gas_coin()),
            recipient,
            Some(cursor.clone()),
            Some(1),
        )
        .await;
    assert!(
        matches!(
            mismatched_owner,
            Err(iota_node_transaction_builder::Error::Cursor(_))
        ),
        "a cursor from another owner's listing must be rejected: {mismatched_owner:?}",
    );
    let mismatched_filter = client.objects(None, sender, Some(cursor), Some(1)).await;
    assert!(
        matches!(
            mismatched_filter,
            Err(iota_node_transaction_builder::Error::Cursor(_))
        ),
        "a cursor from a differently-filtered listing must be rejected: {mismatched_filter:?}",
    );
    let undecodable = client
        .objects(
            Some(StructTag::new_gas_coin()),
            sender,
            Some(vec![0xff; 4]),
            Some(1),
        )
        .await;
    assert!(
        matches!(
            undecodable,
            Err(iota_node_transaction_builder::Error::Cursor(_))
        ),
        "an undecodable cursor must be rejected: {undecodable:?}",
    );

    // Object lookup by id.
    let coin = client
        .object(first_page.data[0].id(), None)
        .await
        .unwrap()
        .expect("listed object exists");
    assert_eq!(coin.id(), first_page.data[0].id());

    // The client is ledger-only, so `finish()` (which estimates the budget)
    // does not exist for it; the budget is passed explicitly instead, and the
    // builder resolves gas coins and the gas price through the client.
    let mut builder = TransactionBuilder::new(sender).with_client(client);
    builder.send_iota(recipient, 1_000_000u64);
    let transaction = builder.finish_with_budget(50_000_000).await.unwrap();
    let Transaction::V1(transaction_v1) = &transaction else {
        panic!("the builder produces V1 transactions");
    };
    assert_eq!(transaction_v1.gas_payment.budget, 50_000_000);
    assert_eq!(transaction_v1.gas_payment.price, reference_gas_price);
    assert!(!transaction_v1.gas_payment.objects.is_empty());

    // The built transaction is valid: signing and executing it through the
    // wallet succeeds.
    let signed = test_cluster.wallet.sign_transaction(&transaction);
    test_cluster
        .wallet
        .execute_transaction_must_succeed(signed)
        .await;
}
