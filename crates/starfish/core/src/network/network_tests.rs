// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use futures::StreamExt as _;
use parking_lot::Mutex;

use super::{
    NetworkClient, SerializedBlockBundle, test_network::TestService, tonic_network::TonicManager,
};
use crate::{Round, context::Context, misbehavior_store::MisbehaviorStore};

fn serialized_block_bundle_for_round(round: Round) -> SerializedBlockBundle {
    SerializedBlockBundle {
        serialized_block_bundle: Bytes::from(vec![round as u8; 16]),
    }
}

#[tokio::test]
async fn subscribe_and_receive_block_bundles() {
    let (context, keys) = Context::new_for_test(4);
    let server_index = context.committee.to_authority_index(1).unwrap();
    let mut server = TonicManager::new(
        Arc::new(context.clone().with_authority_index(server_index)),
        keys[1].0.clone(),
    );
    let service = TestService {
        own_block_bundles: (0..=100).map(serialized_block_bundle_for_round).collect(),
        ..TestService::new()
    };
    server
        .install_service(
            Arc::new(Mutex::new(service)),
            Arc::new(MisbehaviorStore::new(&context)),
        )
        .await;
    let client = TonicManager::<Mutex<TestService>>::new(
        Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(0).unwrap()),
        ),
        keys[0].0.clone(),
    )
    .client();

    let received: Vec<_> = client
        .subscribe_block_bundles(server_index, 50, Duration::from_secs(5))
        .await
        .unwrap()
        .collect()
        .await;
    let expected: Vec<_> = (51..=100).map(serialized_block_bundle_for_round).collect();
    assert_eq!(received, expected);

    // A subscriber that already has every bundle gets none.
    let mut caught_up = client
        .subscribe_block_bundles(server_index, 100, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(caught_up.next().await.is_none());
}

#[tokio::test]
async fn a_peer_at_its_subscription_cap_is_rejected_on_another_connection() {
    let (context, keys) = Context::new_for_test(4);
    let mut parameters = context.parameters.clone();
    parameters.tonic.admission.max_subscriptions_per_peer = 1;
    let context = context.with_parameters(parameters);
    let server_index = context.committee.to_authority_index(0).unwrap();

    let server_context = Arc::new(context.clone().with_authority_index(server_index));
    let mut server = TonicManager::new(server_context, keys[0].0.clone());
    server
        .install_service(
            Arc::new(Mutex::new(TestService {
                endless_subscriptions: true,
                ..TestService::new()
            })),
            Arc::new(MisbehaviorStore::new(&context)),
        )
        .await;

    let client_for = |authority: usize| {
        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(authority).unwrap()),
        );
        TonicManager::<Mutex<TestService>>::new(client_context, keys[authority].0.clone()).client()
    };
    // Two clients for the same authority, so each opens its own connection.
    let first = client_for(1);
    let second = client_for(1);

    let held = first
        .subscribe_block_bundles(server_index, 0, Duration::from_secs(5))
        .await
        .unwrap();

    let Err(rejected) = second
        .subscribe_block_bundles(server_index, 0, Duration::from_secs(5))
        .await
    else {
        panic!("the peer holds its only subscription slot");
    };
    assert!(
        format!("{rejected:?}").contains("ResourceExhausted"),
        "{rejected:?}"
    );

    // Another authority has its own budget.
    let _other_peer = client_for(2)
        .subscribe_block_bundles(server_index, 0, Duration::from_secs(5))
        .await
        .unwrap();

    // The slot comes back once the subscription is dropped, which the server
    // sees as the response body ending.
    drop(held);
    let mut resubscribed = false;
    for _ in 0..50 {
        if second
            .subscribe_block_bundles(server_index, 0, Duration::from_secs(5))
            .await
            .is_ok()
        {
            resubscribed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(resubscribed, "dropping a subscription should free its slot");
}
