// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_cluster_test::{ClusterTest, config::ClusterTestOpt};

#[tokio::test]
async fn cluster_test() {
    telemetry_subscribers::init_for_testing();

    ClusterTest::run(ClusterTestOpt::new_local()).await;
}

#[cfg(feature = "pg_integration")]
#[tokio::test]
async fn test_iota_cluster() {
    use iota_cluster_test::{
        cluster::{Cluster, LocalNewCluster},
        config::Env,
    };
    use iota_config::local_ip_utils::get_available_port;
    use iota_graphql_rpc::client::simple_client::SimpleClient;
    use reqwest::StatusCode;
    use tokio::time::sleep;
    let pg_address = "postgres://postgres:postgrespw@localhost:5432/iota_cluster_test".to_string();
    let graphql_address = format!("127.0.0.1:{}", get_available_port("127.0.0.1"));

    let opts = ClusterTestOpt {
        env: Env::NewLocal,
        faucet_address: None,
        fullnode_address: Some(format!("127.0.0.1:{}", get_available_port("127.0.0.1"))),
        epoch_duration_ms: Some(60000),
        indexer_address: Some(format!("127.0.0.1:{}", get_available_port("127.0.0.1"))),
        pg_address: Some(pg_address),
        config_dir: None,
        graphql_address: Some(graphql_address.clone()),
        graphql_prom_port: Some(get_available_port("127.0.0.1")),
    };

    let _cluster = LocalNewCluster::start(&opts).await.unwrap();

    let grphql_url = format!("http://{graphql_address}");

    sleep(std::time::Duration::from_secs(20)).await;

    // Try JSON RPC URL
    let query = r#"
        {
            checkpoint {
                sequenceNumber
            }
        }
    "#;
    let resp = SimpleClient::new(grphql_url)
        .execute_to_graphql(query.to_string(), true, vec![], vec![])
        .await
        .unwrap();

    assert!(resp.errors().is_empty());
    assert!(resp.http_status() == StatusCode::OK);
    let resp_body = resp.response_body().data.clone().into_json().unwrap();
    assert!(resp_body.get("checkpoint").is_some());
}
