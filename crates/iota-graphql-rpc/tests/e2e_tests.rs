// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

#[cfg(feature = "pg_integration")]
mod tests {
    use std::{sync::Arc, time::Duration};

    use diesel::{ExpressionMethods, QueryDsl, RunQueryDsl};
    use fastcrypto::encoding::{Base58, Encoding};
    use iota_graphql_rpc::{
        client::{ClientError, simple_client::GraphqlQueryVariable},
        config::{ConnectionConfig, Limits, ServiceConfig},
        server::builder::tests::*,
        test_infra::cluster::{DEFAULT_INTERNAL_DATA_SOURCE_PORT, ExecutorCluster},
    };
    use iota_graphql_rpc_client::{response::GraphqlResponse, simple_client::SimpleClient};
    use iota_indexer::{
        run_query_async, schema::optimistic_transactions, spawn_read_only_blocking,
    };
    use iota_sdk_types::{
        Address, ObjectId, ObjectReference, PublicKey, StructTag, TransactionDigest, TypeTag,
    };
    use iota_test_transaction_builder::publish_package;
    use iota_types::{
        digests::ChainIdentifier,
        transaction::{CallArg, TransactionAPI, TransactionEnvelope},
    };
    use rand::{SeedableRng, rngs::StdRng};
    use serde_json::json;
    use serial_test::serial;
    use simulacrum::Simulacrum;
    use test_cluster::smart_account::{
        CUSTOM_AUTHENTICATOR_FUNCTION, CUSTOM_AUTHENTICATOR_MODULE, chain_identifier,
        create_account_tx, created_account, custom_authenticator_package_path, ed25519_key, key_id,
        rotate_public_key, rotate_to_custom_authenticator,
    };
    use tokio::time::sleep;

    async fn mutation_execute_transaction(
        client: &SimpleClient,
        signed_tx: &TransactionEnvelope,
        response_fields: &str,
    ) -> GraphqlResponse {
        let (tx_bytes, sigs) = signed_tx.to_tx_bytes_and_signatures();
        let tx_bytes = tx_bytes.encoded();
        let sigs = sigs.iter().map(|sig| sig.encoded()).collect::<Vec<_>>();

        let mutation = format!(
            "{{ executeTransactionBlock(txBytes: $tx, signatures: $sigs) {{ {response_fields} }} }}"
        );

        let variables = vec![
            GraphqlQueryVariable {
                name: "tx".to_string(),
                ty: "String!".to_string(),
                value: json!(tx_bytes),
            },
            GraphqlQueryVariable {
                name: "sigs".to_string(),
                ty: "[String!]!".to_string(),
                value: json!(sigs),
            },
        ];
        client
            .execute_mutation_to_graphql(mutation, variables)
            .await
            .unwrap()
    }

    async fn query_is_transaction_indexed_on_node(client: &SimpleClient, digest: &str) -> bool {
        let query = "{ isTransactionIndexedOnNode(digest: $digest) }";
        let variables = vec![GraphqlQueryVariable {
            name: "digest".to_string(),
            ty: "String!".to_string(),
            value: json!(digest),
        }];
        let resp = client
            .execute_to_graphql(query.to_string(), false, variables.clone(), vec![])
            .await
            .unwrap()
            .response_body_json();
        resp["data"]["isTransactionIndexedOnNode"]
            .as_bool()
            .unwrap()
    }

    async fn prep_executor_cluster() -> (ConnectionConfig, ExecutorCluster) {
        let rng = StdRng::from_seed([12; 32]);
        let data_ingestion_path = iota_common::tempdir().keep();
        let sim = Simulacrum::new_with_rng(rng);
        sim.set_data_ingestion_path(data_ingestion_path.clone());

        sim.create_checkpoint();
        sim.create_checkpoint();

        let connection_config = ConnectionConfig::ci_integration_test_cfg();

        let cluster = iota_graphql_rpc::test_infra::cluster::serve_executor(
            connection_config.clone(),
            DEFAULT_INTERNAL_DATA_SOURCE_PORT,
            Arc::new(sim),
            None,
            data_ingestion_path,
        )
        .await;

        cluster
            .wait_for_checkpoint_catchup(1, Duration::from_secs(10))
            .await;

        (connection_config, cluster)
    }

    #[tokio::test]
    #[serial]
    async fn test_simple_client_validator_cluster() {
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();

        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        cluster
            .wait_for_checkpoint_catchup(0, Duration::from_secs(10))
            .await;

        let query = r#"
            {
                chainIdentifier
            }
        "#;
        let res = cluster
            .graphql_client
            .execute(query.to_string(), vec![])
            .await
            .unwrap();
        let chain_id_actual = cluster
            .validator_fullnode_handle
            .fullnode_handle
            .iota_client
            .read_api()
            .get_chain_identifier()
            .await
            .unwrap();

        let exp = format!("{{\"data\":{{\"chainIdentifier\":\"{chain_id_actual}\"}}}}");
        assert_eq!(&format!("{res}"), &exp);
    }

    #[tokio::test]
    #[serial]
    async fn test_simple_client_simulator_cluster() {
        let rng = StdRng::from_seed([12; 32]);
        let sim = Simulacrum::new_with_rng(rng);
        let tmp_dir = iota_common::tempdir();
        let data_ingestion_path = tmp_dir.path().to_path_buf();
        sim.set_data_ingestion_path(data_ingestion_path.clone());

        sim.create_checkpoint();
        sim.create_checkpoint();

        let genesis_checkpoint_digest1 = *sim
            .with_store(|store| store.get_checkpoint_by_sequence_number(0).cloned().unwrap())
            .digest();

        let chain_id_actual = format!("{}", ChainIdentifier::from(genesis_checkpoint_digest1));
        let exp = format!("{{\"data\":{{\"chainIdentifier\":\"{chain_id_actual}\"}}}}");
        let cluster = iota_graphql_rpc::test_infra::cluster::serve_executor(
            ConnectionConfig::default(),
            DEFAULT_INTERNAL_DATA_SOURCE_PORT,
            Arc::new(sim),
            None,
            data_ingestion_path,
        )
        .await;
        cluster
            .wait_for_checkpoint_catchup(1, Duration::from_secs(10))
            .await;

        let query = r#"
            {
                chainIdentifier
            }
        "#;
        let res = cluster
            .graphql_client
            .execute(query.to_string(), vec![])
            .await
            .unwrap();

        assert_eq!(&format!("{res}"), &exp);
    }

    #[tokio::test]
    #[serial]
    async fn test_graphql_client_response() {
        let (_, cluster) = prep_executor_cluster().await;

        let query = r#"
            {
                chainIdentifier
            }
        "#;
        let res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, vec![], vec![])
            .await
            .unwrap();

        assert_eq!(res.http_status().as_u16(), 200);
        assert_eq!(res.http_version(), reqwest::Version::HTTP_11);
        assert!(res.graphql_version().unwrap().len() >= 5);
        assert!(res.errors().is_empty());

        let usage = res.usage().unwrap().unwrap();
        assert_eq!(*usage.get("inputNodes").unwrap(), 1);
        assert_eq!(*usage.get("outputNodes").unwrap(), 1);
        assert_eq!(*usage.get("depth").unwrap(), 1);
        assert_eq!(*usage.get("variables").unwrap(), 0);
        assert_eq!(*usage.get("fragments").unwrap(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn test_graphql_client_variables() {
        let (_, cluster) = prep_executor_cluster().await;

        let query = r#"{obj1: object(address: $framework_addr) {address}
            obj2: object(address: $stardust_addr) {address}}"#;
        let variables = vec![
            GraphqlQueryVariable {
                name: "framework_addr".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x2"),
            },
            GraphqlQueryVariable {
                name: "stardust_addr".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x107a"),
            },
        ];
        let res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, variables, vec![])
            .await
            .unwrap();

        assert!(res.errors().is_empty());
        let data = res.response_body().data.clone().into_json().unwrap();
        data.get("obj1").unwrap().get("address").unwrap();
        assert_eq!(
            data.get("obj1")
                .unwrap()
                .get("address")
                .unwrap()
                .as_str()
                .unwrap(),
            Address::FRAMEWORK.to_canonical_string(true)
        );
        assert_eq!(
            data.get("obj2")
                .unwrap()
                .get("address")
                .unwrap()
                .as_str()
                .unwrap(),
            Address::STARDUST.to_canonical_string(true)
        );

        let bad_variables = vec![
            GraphqlQueryVariable {
                name: "framework_addr".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x2"),
            },
            GraphqlQueryVariable {
                name: "stardust_addr".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x107a"),
            },
            GraphqlQueryVariable {
                name: "stardust_addr".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x0x107aaaaaaaa"),
            },
        ];
        let res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, bad_variables, vec![])
            .await;

        assert!(res.is_err());

        let bad_variables = vec![
            GraphqlQueryVariable {
                name: "framework_addr".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x2"),
            },
            GraphqlQueryVariable {
                name: "stardust_addr".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x107a"),
            },
            GraphqlQueryVariable {
                name: "stardust_addr".to_string(),
                ty: "IotaAddressP!".to_string(),
                value: json!("0x107a"),
            },
        ];
        let res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, bad_variables, vec![])
            .await;

        assert!(res.is_err());

        let bad_variables = vec![
            GraphqlQueryVariable {
                name: "framework addr".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x2"),
            },
            GraphqlQueryVariable {
                name: " stardust_addr".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x107a"),
            },
            GraphqlQueryVariable {
                name: "4stardust_addr".to_string(),
                ty: "IotaAddressP!".to_string(),
                value: json!("0x107a"),
            },
            GraphqlQueryVariable {
                name: "".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x107a"),
            },
            GraphqlQueryVariable {
                name: " ".to_string(),
                ty: "IotaAddress!".to_string(),
                value: json!("0x107a"),
            },
        ];

        for var in bad_variables {
            let res = cluster
                .graphql_client
                .execute_to_graphql(query.to_string(), true, vec![var.clone()], vec![])
                .await;

            assert!(res.is_err());
            assert!(
                res.unwrap_err().to_string()
                    == ClientError::InvalidVariableName {
                        var_name: var.name.clone()
                    }
                    .to_string()
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_transaction_is_indexed_on_node() {
        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        let tx = cluster.build_transfer_iota_for_test().await;
        let signed_tx = cluster.sign_transaction(&tx);
        let response_fields = "effects { transactionBlock { digest } } errors";
        let raw_response =
            mutation_execute_transaction(&cluster.graphql_client, &signed_tx, response_fields)
                .await
                .response_body_json();
        let response = &raw_response["data"]["executeTransactionBlock"];

        let digest = response["effects"]["transactionBlock"]["digest"]
            .as_str()
            .unwrap();

        // wait for the transaction to be indexed on the node
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !query_is_transaction_indexed_on_node(&cluster.graphql_client, digest).await {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                } else {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[serial]
    async fn test_transaction_not_indexed_on_node() {
        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;
        let digest = TransactionDigest::random_with(StdRng::from_seed([12; 32])).to_string();

        assert!(
            !query_is_transaction_indexed_on_node(&cluster.graphql_client, digest.as_str()).await
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_transaction_execution() {
        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        let addresses = cluster.validator_fullnode_handle.wallet.get_addresses();
        let sender = addresses[0];

        let tx_block_gql_fields = r#"
            digest
            sender {
              address
            }
            effects {
              status
              errors
              objectChanges {
                edges {
                  node {
                    inputState {
                        version
                        status
                        bcs
                    }
                    outputState {
                        version
                        status
                        bcs
                    }
                    idCreated
                    idDeleted
                  }
                }
              }
              balanceChanges {
                edges {
                  node {
                    coinType {
                      repr
                    }
                    amount
                  }
                }
              }
            }
            "#;

        let response_fields = format!(
            "effects {{ checkpoint {{ sequenceNumber }} transactionBlock {{ {tx_block_gql_fields} }} }} errors"
        );

        let tx = cluster.build_transfer_iota_for_test().await;
        let signed_tx = cluster.sign_transaction(&tx);
        let original_digest = signed_tx.digest();
        let raw_response =
            mutation_execute_transaction(&cluster.graphql_client, &signed_tx, &response_fields)
                .await
                .response_body_json();
        let execute_transaction_block_res = &raw_response["data"]["executeTransactionBlock"];
        let mutation_tx_data = &execute_transaction_block_res["effects"]["transactionBlock"];
        let sender_read = mutation_tx_data["sender"]["address"].as_str().unwrap();
        let digest = mutation_tx_data["digest"].as_str().unwrap();
        assert!(execute_transaction_block_res["errors"].is_null());
        assert_eq!(digest, original_digest.to_string());
        assert_eq!(sender_read, sender.to_string());

        // Query the transaction immediately after execution (optimistic indexing)
        // Use the same fields as in the mutation
        let query = format!(
            r#"
                {{
                    transactionBlock(digest: $dig){{
                        {tx_block_gql_fields}
                    }}
                }}
            "#,
        );
        let variables = vec![GraphqlQueryVariable {
            name: "dig".to_string(),
            ty: "String!".to_string(),
            value: json!(digest),
        }];

        let immediate_res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, variables.clone(), vec![])
            .await
            .unwrap()
            .response_body()
            .data
            .clone()
            .into_json()
            .unwrap();
        let immediate_tx_data = &immediate_res["transactionBlock"];

        // Wait 10 seconds for transaction to be checkpointed
        sleep(Duration::from_secs(10)).await;
        let checkpointed_res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, variables.clone(), vec![])
            .await
            .unwrap()
            .response_body()
            .data
            .clone()
            .into_json()
            .unwrap();
        let checkpointed_tx_data = &checkpointed_res["transactionBlock"];

        // All 3 responses should be identical: mutation, optimistic and checkpointed
        assert_eq!(mutation_tx_data, immediate_tx_data);
        assert_eq!(immediate_tx_data, checkpointed_tx_data);

        // The mutation response carries a checkpoint only when optimistic
        // indexing was skipped and the executor fell back to checkpointed reads.
        let optimistically_indexed =
            execute_transaction_block_res["effects"]["checkpoint"].is_null();

        let digest_bytes = Base58::decode(digest).unwrap();
        let pool = cluster.indexer_store.blocking_cp();

        let count: i64 = run_query_async!(&pool, move |conn| {
            optimistic_transactions::table
                .filter(optimistic_transactions::transaction_digest.eq(&digest_bytes))
                .count()
                .get_result(conn)
        })
        .unwrap();

        if optimistically_indexed {
            assert_eq!(
                count, 1,
                "Transaction should be present in optimistic_transactions table"
            );
        } else {
            assert_eq!(
                count, 0,
                "Transaction should NOT be present in optimistic_transactions table \
                 when optimistic indexing was skipped"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_transactions_by_digests() {
        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;
        let addresses = cluster.validator_fullnode_handle.wallet.get_addresses();
        let sender1 = addresses[0];
        let sender2 = addresses[1];
        let recipient = addresses[2];

        let tx1 = cluster
            .validator_fullnode_handle
            .test_transaction_builder_with_sender(sender1)
            .await
            .transfer_iota(Some(1_000), recipient)
            .build();
        let signed_tx1 = cluster.sign_transaction(&tx1);
        let digest1 = signed_tx1.digest();

        let tx2 = cluster
            .validator_fullnode_handle
            .test_transaction_builder_with_sender(sender2)
            .await
            .transfer_iota(Some(2_000), recipient)
            .build();
        let signed_tx2 = cluster.sign_transaction(&tx2);
        let digest2 = signed_tx2.digest();

        let response_fields = "effects { transactionBlock { digest } } errors";
        mutation_execute_transaction(&cluster.graphql_client, &signed_tx1, response_fields).await;
        mutation_execute_transaction(&cluster.graphql_client, &signed_tx2, response_fields).await;

        let fake_digest = TransactionDigest::random().to_string();
        let query = format!(
            r#"
                {{
                    transactionsByDigests(digests: ["{digest1}", "{digest2}", "{fake_digest}"]){{
                        nodes {{
                            digest
                            sender {{
                                address
                            }}
                        }}
                    }}
                }}
            "#,
        );

        let response_body = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, vec![], vec![])
            .await
            .unwrap()
            .response_body_json();
        let transactions = response_body["data"]["transactionsByDigests"]["nodes"]
            .as_array()
            .unwrap();

        assert_eq!(
            transactions.len(),
            3,
            "3 nodes should be present in the response (2 real transactions and 1 null for the fake digest)"
        );
        assert_eq!(
            transactions[0]["digest"].as_str().unwrap(),
            digest1.to_string(),
            "first node should match digest1 (preserve input order)"
        );
        assert_eq!(
            transactions[1]["digest"].as_str().unwrap(),
            digest2.to_string(),
            "second node should match digest2 (preserve input order)"
        );
        assert!(
            transactions[2].is_null(),
            "third node should be null for the fake digest"
        );
    }

    // TODO: add more test cases for transaction execution/dry run in transactional
    // test runner.
    #[tokio::test]
    #[serial]
    async fn test_transaction_dry_run() {
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();

        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        let tx = cluster.build_transfer_iota_for_test().await;
        let tx_bytes = tx.to_base64();
        let sender = tx.sender();

        let query = r#"{ dryRunTransactionBlock(txBytes: $tx) {
                transaction {
                    digest
                    indexedOnNode
                    sender {
                        address
                    }
                    gasInput {
                        gasSponsor {
                            address
                        }
                        gasPrice
                    }
                }
                error
                results {
                    mutatedReferences {
                        input {
                            __typename
                            ... on Input {
                                ix
                            }
                            ... on Result {
                                cmd
                                ix
                            }
                        }
                        type {
                            repr
                        }
                    }
                    returnValues {
                        type {
                            repr
                        }
                        bcs
                    }
                }
            }
        }"#;
        let variables = vec![GraphqlQueryVariable {
            name: "tx".to_string(),
            ty: "String!".to_string(),
            value: json!(tx_bytes),
        }];
        let res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, variables, vec![])
            .await
            .unwrap();
        let binding = res.response_body().data.clone().into_json().unwrap();
        let res = binding.get("dryRunTransactionBlock").unwrap();

        let tx = res.get("transaction").unwrap();
        let digest = tx.get("digest").unwrap();
        // Dry run txn does not have digest
        assert!(digest.is_null());
        assert!(res.get("error").unwrap().is_null());
        let sender_read = tx
            .get("sender")
            .unwrap()
            .get("address")
            .unwrap()
            .as_str()
            .unwrap();
        assert_eq!(sender_read, sender.to_string());
        let indexed_on_node = tx.get("indexedOnNode").unwrap().as_bool().unwrap();
        assert!(!indexed_on_node);
        assert!(res.get("results").unwrap().is_array());
    }

    /// GraphQL names the client of each call that it makes to the fullnode
    /// for a client, such as a dry run, an execution or a lookup, to the
    /// fullnode, which lists the GraphQL server as a forwarder. It passes a
    /// refusal of the fullnode on with the code `TOO_MANY_REQUESTS`. The
    /// fullnode denies `127.0.0.2`, so only a request from that address is
    /// refused.
    // Other systems than Linux do not send 127.0.0.2 to the loopback interface
    // by default.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[serial]
    async fn test_calls_for_a_client_name_it_to_the_fullnode() {
        use std::net::IpAddr;

        use iota_json_rpc_types::ObjectChange;
        use iota_sdk_types::Owner;
        use iota_types::traffic_control::{
            AccessRule, AccessRuleAction, AccessRules, Forwarder, PolicyConfig,
        };

        const DENIED_CLIENT: &str = "127.0.0.2";
        // GraphQL names the address that connects to it. A request that names a
        // listed forwarder is a request of the forwarder, so this client connects
        // from another address.
        const OTHER_CLIENT: &str = "127.0.0.3";
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();
        let connection_config = ConnectionConfig::default();
        let cluster =
            iota_graphql_rpc::test_infra::cluster::start_cluster_with_fullnode_policy_config(
                connection_config.clone(),
                None,
                ServiceConfig::test_defaults(),
                Some(PolicyConfig {
                    access_rules: AccessRules {
                        rules: vec![AccessRule {
                            action: AccessRuleAction::Deny,
                            network: DENIED_CLIENT.to_string(),
                        }],
                        // The GraphQL server calls the fullnode from loopback.
                        forwarders: vec![Forwarder::new("127.0.0.1"), Forwarder::new("::1")],
                        ..Default::default()
                    },
                    dry_run: false,
                    ..Default::default()
                }),
            )
            .await;

        let test_cluster = &cluster.validator_fullnode_handle;
        let publish = test_cluster
            .test_transaction_builder_with_sender(test_cluster.get_address_0())
            .await
            .publish_examples("view_functions")
            .build();
        let object_changes = test_cluster
            .wallet
            .execute_transaction_must_succeed(test_cluster.wallet.sign_transaction(&publish))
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

        let dry_run = json!({
            "query": "query ($tx: String!) { dryRunTransactionBlock(txBytes: $tx) { error } }",
            "variables": { "tx": cluster.build_transfer_iota_for_test().await.to_base64() },
        });
        let view_call = json!({
            "query": format!(
                r#"{{ moveViewCall(functionName: "{package_id}::counter::value", arguments: ["{counter_id}"]) {{ error }} }}"#
            ),
        });
        let signed_tx = cluster.sign_transaction(&cluster.build_transfer_iota_for_test().await);
        let (tx_bytes, sigs) = signed_tx.to_tx_bytes_and_signatures();
        let execution = json!({
            "query": "mutation ($tx: String!, $sigs: [String!]!) { \
                executeTransactionBlock(txBytes: $tx, signatures: $sigs) { errors } }",
            "variables": {
                "tx": tx_bytes.encoded(),
                "sigs": sigs.iter().map(|sig| sig.encoded()).collect::<Vec<_>>(),
            },
        });
        let lookup = json!({
            "query": format!(
                r#"{{ isTransactionIndexedOnNode(digest: "{}") }}"#,
                signed_tx.digest()
            ),
        });
        let url = format!(
            "http://{}:{}/",
            connection_config.host, connection_config.port
        );
        let denied_client = reqwest::Client::builder()
            .local_address(DENIED_CLIENT.parse::<IpAddr>().unwrap())
            .build()
            .unwrap();
        let other_client = reqwest::Client::builder()
            .local_address(OTHER_CLIENT.parse::<IpAddr>().unwrap())
            .build()
            .unwrap();
        let post = async |client: &reqwest::Client, request: &serde_json::Value| {
            client
                .post(&url)
                .json(request)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        };

        // The view call needs the package and the counter in the database of
        // the indexer, so wait until it is served to a client the fullnode
        // does not deny.
        tokio::time::timeout(Duration::from_secs(30), async {
            while post(&other_client, &view_call)
                .await
                .get("errors")
                .is_some()
            {
                sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("the view call is served to a client that the fullnode does not deny");
        for request in [&view_call, &dry_run] {
            let response = post(&other_client, request).await;
            assert!(response.get("errors").is_none(), "{response}");
        }

        let mut not_refused = Vec::new();
        for (query, request) in [
            ("dryRunTransactionBlock", &dry_run),
            ("moveViewCall", &view_call),
            ("executeTransactionBlock", &execution),
            ("isTransactionIndexedOnNode", &lookup),
        ] {
            let response = post(&denied_client, request).await;
            if response["errors"][0]["extensions"]["code"] != "TOO_MANY_REQUESTS" {
                not_refused.push(format!("{query}: {response}"));
            }
        }
        assert!(
            not_refused.is_empty(),
            "queries of the denied client that were not refused: {not_refused:#?}"
        );
        // The fullnode serves the same execution and lookup to a client that
        // it does not deny.
        let response = post(&other_client, &execution).await;
        assert!(response.get("errors").is_none(), "{response}");
        assert!(
            response["data"]["executeTransactionBlock"]["errors"].is_null(),
            "{response}"
        );
        let response = post(&other_client, &lookup).await;
        assert!(response.get("errors").is_none(), "{response}");
    }

    /// A view call that fails in the indexer reaches the client with the
    /// message of the indexer error and the code `INTERNAL_SERVER_ERROR`.
    #[tokio::test]
    #[serial]
    async fn test_a_failed_view_call_reaches_the_client_with_the_message_of_the_indexer() {
        use std::str::FromStr;

        use iota_indexer::errors::IndexerError;
        use iota_json_rpc_types::MoveFunctionName;

        const FUNCTION_NAME: &str = "not_a_function";
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();
        let connection_config = ConnectionConfig::default();
        let _cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            connection_config.clone(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        let response = reqwest::Client::new()
            .post(format!(
                "http://{}:{}/",
                connection_config.host, connection_config.port
            ))
            .json(&json!({
                "query": format!(r#"{{ moveViewCall(functionName: "{FUNCTION_NAME}") {{ error }} }}"#),
            }))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        let indexer_error =
            IndexerError::from(MoveFunctionName::from_str(FUNCTION_NAME).unwrap_err());
        assert_eq!(
            response["errors"][0]["message"],
            format!("Internal error occurred while processing request: {indexer_error}"),
            "{response}"
        );
        assert_eq!(
            response["errors"][0]["extensions"]["code"], "INTERNAL_SERVER_ERROR",
            "{response}"
        );
    }

    // Test dry run where the transaction kind is provided instead of the full
    // transaction.
    #[tokio::test]
    #[serial]
    async fn test_transaction_dry_run_with_kind() {
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();

        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        let addresses = cluster.validator_fullnode_handle.wallet.get_addresses();

        let recipient = addresses[1];
        let tx = cluster
            .validator_fullnode_handle
            .test_transaction_builder()
            .await
            .transfer_iota(Some(1_000), recipient)
            .build();
        let tx_kind_bytes = tx.into_kind().to_base64();

        let query = r#"{ dryRunTransactionBlock(txBytes: $tx, txMeta: {}) {
                results {
                    mutatedReferences {
                        input {
                            __typename
                        }
                    }
                }
                transaction {
                    digest
                    sender {
                        address
                    }
                    gasInput {
                        gasSponsor {
                            address
                        }
                        gasPrice
                    }
                }
                error
            }
        }"#;
        let variables = vec![GraphqlQueryVariable {
            name: "tx".to_string(),
            ty: "String!".to_string(),
            value: json!(tx_kind_bytes),
        }];
        let res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, variables, vec![])
            .await
            .unwrap();
        let binding = res.response_body().data.clone().into_json().unwrap();
        let res = binding.get("dryRunTransactionBlock").unwrap();

        let digest = res.get("transaction").unwrap().get("digest").unwrap();
        // Dry run txn does not have digest
        assert!(digest.is_null());
        assert!(res.get("error").unwrap().is_null());
        let sender_read = res.get("transaction").unwrap().get("sender").unwrap();
        // Since no transaction metadata is provided, we use 0x0 as the sender while dry
        // running the trasanction in which case the sender is null.
        assert!(sender_read.is_null());
        assert!(res.get("results").unwrap().is_array());
    }

    // Test that we can handle dry run with failures at execution stage too.
    #[tokio::test]
    #[serial]
    async fn test_dry_run_failed_execution() {
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();

        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        let addresses = cluster.validator_fullnode_handle.wallet.get_addresses();

        let sender = addresses[0];
        let coin = *cluster
            .validator_fullnode_handle
            .wallet
            .get_gas_objects_owned_by_address(sender, None)
            .await
            .unwrap()
            .get(1)
            .unwrap();
        let tx = cluster
            .validator_fullnode_handle
            .test_transaction_builder()
            .await
            // A split coin that goes nowhere -> execution failure
            .move_call(
                ObjectId::FRAMEWORK,
                "coin",
                "split",
                vec![CallArg::ImmutableOrOwned(coin), CallArg::pure(&1000u64)],
            )
            .with_type_args(vec![TypeTag::from(StructTag::new_gas())])
            .build();
        let tx_bytes = tx.to_base64();

        let query = r#"{ dryRunTransactionBlock(txBytes: $tx) {
                results {
                    mutatedReferences {
                        input {
                            __typename
                        }
                    }
                }
                transaction {
                    digest
                    sender {
                        address
                    }
                    gasInput {
                        gasSponsor {
                            address
                        }
                        gasPrice
                    }
                }
                error
            }
        }"#;
        let variables = vec![GraphqlQueryVariable {
            name: "tx".to_string(),
            ty: "String!".to_string(),
            value: json!(tx_bytes),
        }];
        let res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, variables, vec![])
            .await
            .unwrap();
        let binding = res.response_body().data.clone().into_json().unwrap();
        let res = binding.get("dryRunTransactionBlock").unwrap();

        // Execution failed so the results are null.
        assert!(res.get("results").unwrap().is_null());
        // Check that the error is not null and contains the error message.
        assert!(
            res.get("error")
                .unwrap()
                .as_str()
                .unwrap()
                .contains("UnusedValueWithoutDrop")
        );
    }

    // A dry run returns balance changes, object changes with resolvable object
    // state, and the unsigned transaction bytes.
    #[tokio::test]
    #[serial]
    async fn test_transaction_dry_run_returns_balance_and_object_changes() {
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();

        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        let tx = cluster.build_transfer_iota_for_test().await;
        let tx_bytes = tx.to_base64();

        let query = r#"{ dryRunTransactionBlock(txBytes: $tx) {
                transaction {
                    bcsUnsigned
                    effects {
                        balanceChanges {
                            nodes {
                                amount
                                coinType { repr }
                                owner { address }
                            }
                        }
                        objectChanges {
                            nodes {
                                address
                                idCreated
                                inputState {
                                    address
                                    asMoveObject {
                                        contents { type { repr } }
                                    }
                                }
                                outputState {
                                    address
                                    asMoveObject {
                                        contents { type { repr } }
                                    }
                                }
                            }
                        }
                    }
                }
                error
            }
        }"#;
        let variables = vec![GraphqlQueryVariable {
            name: "tx".to_string(),
            ty: "String!".to_string(),
            value: json!(tx_bytes),
        }];
        let res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, variables, vec![])
            .await
            .unwrap();
        let binding = res.response_body().data.clone().into_json().unwrap();
        let res = binding.get("dryRunTransactionBlock").unwrap();
        assert!(res.get("error").unwrap().is_null());

        let tx = res.get("transaction").unwrap();

        // The unsigned transaction bytes are available even though a dry run has no
        // signatures.
        let bcs_unsigned = tx.get("bcsUnsigned").unwrap().as_str().unwrap();
        assert!(!bcs_unsigned.is_empty());

        let effects = tx.get("effects").unwrap();

        // The transfer moves IOTA, so there is at least one balance change.
        let balance_changes = effects
            .get("balanceChanges")
            .unwrap()
            .get("nodes")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(!balance_changes.is_empty());
        assert!(balance_changes.iter().any(|change| {
            change
                .get("coinType")
                .and_then(|t| t.get("repr"))
                .and_then(|r| r.as_str())
                .is_some_and(|repr| repr.contains("iota::IOTA"))
        }));

        // Objects the dry run writes are not indexed, but their output state is
        // resolved from the simulation, including the Move type.
        let object_changes = effects
            .get("objectChanges")
            .unwrap()
            .get("nodes")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(!object_changes.is_empty());
        let move_object_type = |change: &serde_json::Value, state: &str| -> Option<String> {
            change
                .get(state)
                .and_then(|state| state.get("asMoveObject"))
                .and_then(|obj| obj.get("contents"))
                .and_then(|contents| contents.get("type"))
                .and_then(|ty| ty.get("repr"))
                .and_then(|repr| repr.as_str())
                .map(|repr| repr.to_string())
        };
        // A created object resolves its output state, including the Move type.
        assert!(object_changes.iter().any(|change| {
            move_object_type(change, "outputState").is_some_and(|repr| repr.contains("coin::Coin"))
        }));
        // A mutated object (the gas coin) resolves its prior input state from the
        // simulation's input objects, which the database does not hold.
        assert!(object_changes.iter().any(|change| {
            move_object_type(change, "inputState").is_some_and(|repr| repr.contains("coin::Coin"))
        }));
    }

    #[tokio::test]
    #[serial]
    async fn test_epoch_data() {
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();

        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        cluster.validator_fullnode_handle.force_new_epoch().await;

        // Wait for the epoch to be indexed
        sleep(Duration::from_secs(10)).await;

        // Query the epoch
        let query = "
            {
                epoch(id: 0){
                    liveObjectSetDigest
                }
            }
        ";

        let res = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, vec![], vec![])
            .await
            .unwrap();

        let binding = res.response_body().data.clone().into_json().unwrap();

        // Check that liveObjectSetDigest is not null
        assert!(
            !binding
                .get("epoch")
                .unwrap()
                .get("liveObjectSetDigest")
                .unwrap()
                .is_null()
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_timeout() {
        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;
        cluster
            .wait_for_checkpoint_catchup(0, Duration::from_secs(10))
            .await;
        test_timeout_impl(&cluster).await;
    }

    #[tokio::test]
    #[serial]
    async fn test_query_depth_limit() {
        test_query_depth_limit_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_query_node_limit() {
        test_query_node_limit_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_introspection_query_depth_limit() {
        test_introspection_query_depth_limit_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_introspection_output_node_limit() {
        test_introspection_output_node_limit_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_standard_introspection_query() {
        test_standard_introspection_query_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_query_default_page_limit() {
        let (connection_config, _) = prep_executor_cluster().await;
        test_query_default_page_limit_impl(connection_config).await;
    }

    #[tokio::test]
    #[serial]
    async fn test_query_max_page_limit() {
        test_query_max_page_limit_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_query_complexity_metrics() {
        test_query_complexity_metrics_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_health_check() {
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();
        let connection_config = ConnectionConfig::ci_integration_test_cfg();
        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            connection_config,
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        cluster
            .wait_for_checkpoint_catchup(0, Duration::from_secs(10))
            .await;
        test_health_check_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_total_exceeded() {
        test_payload_total_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_read_exceeded() {
        test_payload_read_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_mutation_exceeded() {
        test_payload_mutation_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_dry_run_exceeded() {
        test_payload_dry_run_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_using_vars_mutation_exceeded() {
        test_payload_using_vars_mutation_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_using_vars_read_exceeded() {
        test_payload_using_vars_read_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_using_vars_dry_run_read_exceeded() {
        test_payload_using_vars_dry_run_read_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_using_vars_dry_run_exceeded() {
        test_payload_using_vars_dry_run_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_multiple_execution_exceeded() {
        test_payload_multiple_execution_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_multiple_dry_run_exceeded() {
        test_payload_multiple_dry_run_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_execution_multiple_sigs_exceeded() {
        test_payload_execution_multiple_sigs_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_sig_var_execution_exceeded() {
        test_payload_sig_var_execution_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_reusing_vars_execution() {
        test_payload_reusing_vars_execution_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_reusing_vars_dry_run() {
        test_payload_reusing_vars_dry_run_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_named_fragment_execution_exceeded() {
        test_payload_named_fragment_execution_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_inline_fragment_execution_exceeded() {
        test_payload_inline_fragment_execution_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_named_fragment_dry_run_exceeded() {
        test_payload_named_fragment_dry_run_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_inline_fragment_dry_run_exceeded() {
        test_payload_inline_fragment_dry_run_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_object_input_dry_run_exceeded() {
        test_payload_object_input_dry_run_exceeded_impl().await;
    }

    #[tokio::test]
    #[serial]
    async fn test_payload_using_vars_mutation_passes() {
        let _guard = telemetry_subscribers::TelemetryConfig::new()
            .with_env()
            .init();
        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::ci_integration_test_cfg(),
            None,
            ServiceConfig {
                limits: Limits {
                    max_query_payload_size: 5000,
                    max_tx_payload_size: 6000,
                    ..Default::default()
                },
                ..ServiceConfig::test_defaults()
            },
        )
        .await;
        let addresses = cluster.validator_fullnode_handle.wallet.get_addresses();

        let recipient = addresses[1];
        let tx = cluster
            .validator_fullnode_handle
            .test_transaction_builder()
            .await
            .transfer_iota(Some(1_000), recipient)
            .build();
        let signed_tx = cluster
            .validator_fullnode_handle
            .wallet
            .sign_transaction(&tx);
        let (tx_bytes, sigs) = signed_tx.to_tx_bytes_and_signatures();
        let tx_bytes = tx_bytes.encoded();
        let sigs = sigs.iter().map(|sig| sig.encoded()).collect::<Vec<_>>();

        let mutation = r#"{
            executeTransactionBlock(txBytes: $tx,  signatures: $sigs) {
                effects {
                    transactionBlock { digest }
                    status
                }
                errors
            }
        }"#;

        let variables = vec![
            GraphqlQueryVariable {
                name: "tx".to_string(),
                ty: "String!".to_string(),
                value: json!(tx_bytes),
            },
            GraphqlQueryVariable {
                name: "sigs".to_string(),
                ty: "[String!]!".to_string(),
                value: json!(sigs),
            },
        ];

        let res = cluster
            .graphql_client
            .execute_mutation_to_graphql(mutation.to_string(), variables)
            .await
            .unwrap();

        assert!(res.errors().is_empty());
    }

    /// A transaction that has been executed but is not in a checkpoint yet is
    /// viewed at `UNAVAILABLE_CHECKPOINT_SEQUENCE_NUMBER`, and the cursors its
    /// effects hand out carry that value. The server has to read those cursors
    /// back.
    #[tokio::test]
    #[serial]
    async fn test_optimistic_transaction_effects_pagination() {
        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;

        // Optimistic indexing is skipped while a transaction's inputs are
        // themselves unindexed, so we wait for the objects to be there.
        cluster
            .wait_for_checkpoint_catchup(1, Duration::from_secs(30))
            .await;

        let tx = cluster.build_transfer_iota_for_test().await;
        let signed_tx = cluster.sign_transaction(&tx);
        let digest = signed_tx.digest().to_string();

        // The transfer mutates the gas coin and creates the recipient's coin,
        // so a page of one leaves a second page to fetch.
        let response_fields = r#"
            effects {
              checkpoint { sequenceNumber }
              objectChanges(first: 1) {
                pageInfo { hasNextPage endCursor }
                edges { node { idCreated } }
              }
            }
        "#;

        let executed =
            mutation_execute_transaction(&cluster.graphql_client, &signed_tx, response_fields)
                .await
                .response_body_json();
        let effects = &executed["data"]["executeTransactionBlock"]["effects"];

        let page_info = &effects["objectChanges"]["pageInfo"];
        assert_eq!(page_info["hasNextPage"], json!(true), "{executed}");
        let end_cursor = page_info["endCursor"].as_str().unwrap().to_string();

        let query = r#"
            {
              transactionBlock(digest: $dig) {
                effects {
                  objectChanges(first: 1, after: $cursor) {
                    edges { node { idCreated } }
                  }
                }
              }
            }
        "#;
        let variables = vec![
            GraphqlQueryVariable {
                name: "dig".to_string(),
                ty: "String!".to_string(),
                value: json!(digest),
            },
            GraphqlQueryVariable {
                name: "cursor".to_string(),
                ty: "String!".to_string(),
                value: json!(end_cursor),
            },
        ];

        let next_page = cluster
            .graphql_client
            .execute_to_graphql(query.to_string(), true, variables, vec![])
            .await
            .unwrap();

        assert!(next_page.errors().is_empty(), "{:#?}", next_page.errors());

        let body = next_page.response_body_json();
        let edges = body["data"]["transactionBlock"]["effects"]["objectChanges"]["edges"]
            .as_array()
            .unwrap();
        assert_eq!(edges.len(), 1, "{body}");
    }

    /// The type of a `SmartAccount`, as GraphQL shows it.
    const SMART_ACCOUNT_TYPE: &str = "0x0000000000000000000000000000000000000000000000000000000000000002::smart_account::SmartAccount";

    /// Returns the `smartAccounts` connection for `filter` and the connection
    /// `arguments`, as JSON.
    async fn query_smart_accounts(
        client: &SimpleClient,
        filter: &str,
        arguments: &str,
    ) -> serde_json::Value {
        let query = format!(
            "{{ smartAccounts(filter: {{ {filter} }} {arguments}) {{ \
                pageInfo {{ hasNextPage hasPreviousPage startCursor endCursor }} \
                nodes {{ address contents {{ type {{ repr }} }} }} \
            }} }}"
        );
        client.execute(query, vec![]).await.unwrap()
    }

    /// Returns the addresses of the accounts in `connection`, as the query
    /// returned them.
    fn account_addresses(connection: &serde_json::Value) -> Vec<String> {
        let nodes = connection["data"]["smartAccounts"]["nodes"]
            .as_array()
            .unwrap_or_else(|| panic!("no accounts in {connection}"));
        nodes
            .iter()
            .map(|node| {
                assert_eq!(node["contents"]["type"]["repr"], SMART_ACCOUNT_TYPE);
                node["address"].as_str().unwrap().to_string()
            })
            .collect()
    }

    /// Waits until the accounts found for `filter` are `expected`, in that
    /// order.
    async fn wait_for_smart_accounts(client: &SimpleClient, filter: &str, expected: &[String]) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let connection = query_smart_accounts(client, filter, "").await;
            if account_addresses(&connection) == expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {expected:?}, got {connection}"
            );
            sleep(Duration::from_millis(500)).await;
        }
    }

    /// The filter that names `public_key` by its hash, Base58 encoded.
    fn key_id_filter(public_key: &PublicKey) -> String {
        format!("keyId: \"{}\"", Base58::encode(key_id(public_key)))
    }

    /// `smartAccounts` finds the accounts that hold a key by the hash of the
    /// key, pages through them, and follows a key rotation and a key removal.
    #[tokio::test]
    #[serial]
    async fn test_smart_accounts_by_key() {
        let cluster = iota_graphql_rpc::test_infra::cluster::start_cluster(
            ConnectionConfig::default(),
            None,
            ServiceConfig::test_defaults(),
        )
        .await;
        let test_cluster = &cluster.validator_fullnode_handle;
        let client = &cluster.graphql_client;
        let chain_identifier = chain_identifier(test_cluster);
        let sender = test_cluster.get_address_0();
        let rgp = test_cluster.get_reference_gas_price().await;

        let key = ed25519_key(1);
        let other_key = ed25519_key(2);
        let mut accounts = vec![];
        for account_key in [&key, &key, &other_key] {
            let gas = test_cluster
                .fund_address_and_return_gas(rgp, Some(20_000_000_000), sender)
                .await;
            let tx = create_account_tx(&chain_identifier, sender, gas, rgp, account_key);
            let effects = test_cluster
                .execute_transaction(test_cluster.sign_transaction(&tx))
                .await;
            accounts.push(created_account(&effects));
        }
        let address = |account: &ObjectReference| account.object_id.to_string();
        let mut with_key = vec![address(&accounts[0]), address(&accounts[1])];
        with_key.sort();
        let with_other_key = vec![address(&accounts[2])];

        wait_for_smart_accounts(client, &key_id_filter(&key.public_key()), &with_key).await;
        wait_for_smart_accounts(
            client,
            &key_id_filter(&other_key.public_key()),
            &with_other_key,
        )
        .await;
        wait_for_smart_accounts(client, &key_id_filter(&ed25519_key(3).public_key()), &[]).await;

        // One account per page, forwards and backwards.
        let first_page =
            query_smart_accounts(client, &key_id_filter(&key.public_key()), "first: 1").await;
        assert_eq!(account_addresses(&first_page), with_key[..1]);
        let page_info = &first_page["data"]["smartAccounts"]["pageInfo"];
        assert_eq!(page_info["hasNextPage"], true, "{first_page}");
        assert_eq!(page_info["hasPreviousPage"], false, "{first_page}");
        let after = page_info["endCursor"].as_str().unwrap();
        let second_page = query_smart_accounts(
            client,
            &key_id_filter(&key.public_key()),
            &format!("first: 1, after: \"{after}\""),
        )
        .await;
        assert_eq!(account_addresses(&second_page), with_key[1..]);
        let page_info = &second_page["data"]["smartAccounts"]["pageInfo"];
        assert_eq!(page_info["hasNextPage"], false, "{second_page}");
        assert_eq!(page_info["hasPreviousPage"], true, "{second_page}");
        let last_page =
            query_smart_accounts(client, &key_id_filter(&key.public_key()), "last: 1").await;
        assert_eq!(account_addresses(&last_page), with_key[1..]);

        // The hash must have the right length.
        let short = format!("keyId: \"{}\"", Base58::encode([1, 2, 3]));
        let response = query_smart_accounts(client, &short, "").await;
        assert!(
            response["errors"][0]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Expected digest to be 32B, but got 3B"),
            "{response}"
        );

        // Rotating the key of the account on the first page moves it to the
        // new key, and the cursor of that page still leads to the next
        // account.
        let account_of = |address: &str| {
            *accounts
                .iter()
                .find(|account| account.object_id.to_string() == address)
                .unwrap()
        };
        let (first_account, second_account) = (account_of(&with_key[0]), account_of(&with_key[1]));
        let new_key = ed25519_key(4);
        rotate_public_key(
            test_cluster,
            &chain_identifier,
            first_account,
            &key,
            &new_key,
        )
        .await;
        wait_for_smart_accounts(
            client,
            &key_id_filter(&new_key.public_key()),
            &with_key[..1],
        )
        .await;
        wait_for_smart_accounts(client, &key_id_filter(&key.public_key()), &with_key[1..]).await;
        let page_after_rotation = query_smart_accounts(
            client,
            &key_id_filter(&key.public_key()),
            &format!("first: 1, after: \"{after}\""),
        )
        .await;
        assert_eq!(account_addresses(&page_after_rotation), with_key[1..]);
        let page_info = &page_after_rotation["data"]["smartAccounts"]["pageInfo"];
        assert_eq!(page_info["hasNextPage"], false, "{page_after_rotation}");

        // Detaching the key of the second account removes it from the lookup.
        let package_id = publish_package(&test_cluster.wallet, custom_authenticator_package_path())
            .await
            .object_id;
        rotate_to_custom_authenticator(
            test_cluster,
            second_account,
            &key,
            package_id,
            CUSTOM_AUTHENTICATOR_MODULE,
            CUSTOM_AUTHENTICATOR_FUNCTION,
        )
        .await;
        wait_for_smart_accounts(client, &key_id_filter(&key.public_key()), &[]).await;
        wait_for_smart_accounts(
            client,
            &key_id_filter(&new_key.public_key()),
            &with_key[..1],
        )
        .await;
    }
}
