// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeMap, ops::Range, str::FromStr};

use iota_json::IotaJsonValue;
use iota_json_rpc::error::Error;
use iota_json_rpc_types::{
    Balance, BcsEvent, Checkpoint, CheckpointId, CheckpointPage, Coin, CoinPage, DelegatedStake,
    DevInspectArgs, DevInspectResults, DynamicFieldPage, EventFilter, EventPage, IotaCoinMetadata,
    IotaCommittee, IotaData, IotaEvent, IotaExecutionStatus, IotaGetPastObjectRequest,
    IotaMoveAbility, IotaMoveAbilitySet, IotaMoveNormalizedFunction, IotaMoveNormalizedModule,
    IotaMoveNormalizedStruct, IotaMoveNormalizedType, IotaMoveVisibility, IotaObjectData,
    IotaObjectDataFilter, IotaObjectDataOptions, IotaObjectResponse, IotaObjectResponseQuery,
    IotaParsedData, IotaPastObjectResponse, IotaSupply, IotaTransactionBlock,
    IotaTransactionBlockData, IotaTransactionBlockEffects, IotaTransactionBlockEffectsV1,
    IotaTransactionBlockEvents, IotaTransactionBlockResponse, IotaTransactionBlockResponseOptions,
    IotaTransactionBlockResponseQuery, IotaTypeTag, MoveCallParams, MoveFunctionArgType,
    ObjectChange,
    ObjectValueKind::{ByImmutableReference, ByMutableReference, ByValue},
    ObjectsPage, OwnedObjectCursor, OwnedObjectRef, ProtocolConfigResponse, PtbInput,
    RPCTransactionRequestParams, Stake, StakeStatus, TransactionBlockBytes, TransactionBlocksPage,
    TransactionFilter, TransferObjectParams, ValidatorApy, ValidatorApys,
};
use iota_open_rpc::ExamplePairing;
use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use iota_sdk_move_types::iota_framework::object::UID;
use iota_sdk_types::{
    Address, CheckpointDigest, GasCostSummary, Identifier, MoveStruct, ObjectDigest, ObjectId,
    ObjectReference, Owner, StructTag, Transaction, TransactionDigest, TransactionEventsDigest,
    TypeTag, UserSignature, Version,
};
use iota_types::{
    base_types::{ObjectType, random_object_ref},
    committee::Committee,
    crypto::{AccountPrivateKey, AggregateAuthoritySignature, get_key_pair_from_rng},
    dynamic_field::{DynamicFieldInfo, DynamicFieldName, DynamicFieldType},
    event::EventID,
    gas_coin::GasCoin,
    iota_sdk_types_conversions::struct_tag_sdk_to_core,
    move_layout::MoveLayout,
    object::MoveStructExt,
    parse_iota_struct_tag,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    quorum_driver_types::ExecuteTransactionRequestType,
    transaction::{CallArg, TEST_ONLY_GAS_UNIT_FOR_TRANSFER, TransactionAPI},
    utils::to_sender_signed_transaction,
};
use move_core_types::{
    annotated_value::{MoveFieldLayout, MoveStructLayout, MoveTypeLayout},
    ident_str,
    language_storage::ModuleId,
    resolver::ModuleResolver,
};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use serde_json::json;

struct Examples {
    function_name: String,
    examples: Vec<ExamplePairing>,
}

impl Examples {
    fn new(name: &str, examples: Vec<ExamplePairing>) -> Self {
        Self {
            function_name: name.to_string(),
            examples,
        }
    }
}

pub struct RpcExampleProvider {
    rng: StdRng,
}

impl RpcExampleProvider {
    pub fn new() -> Self {
        Self {
            rng: StdRng::from_seed([0; 32]),
        }
    }

    pub fn examples(&mut self) -> BTreeMap<String, Vec<ExamplePairing>> {
        [
            self.batch_transaction_examples(),
            self.get_object_example(),
            self.get_past_object_example(),
            self.get_owned_objects(),
            self.get_total_transaction_blocks(),
            self.iota_is_transaction_indexed_on_node(),
            self.get_transaction_block(),
            self.query_transaction_blocks(),
            self.get_events(),
            self.execute_transaction_example(),
            self.dry_run_transaction_block(),
            self.dev_inspect_transaction_block(),
            self.get_checkpoint_example(),
            self.get_checkpoints(),
            self.iota_get_committee_info(),
            self.iota_get_reference_gas_price(),
            self.iotax_get_all_balances(),
            self.iotax_get_all_coins(),
            self.iotax_get_balance(),
            self.iotax_get_coin_metadata(),
            self.iota_get_latest_checkpoint_sequence_number(),
            self.iotax_get_coins(),
            self.iotax_get_total_supply(),
            self.iotax_get_dynamic_fields(),
            self.iotax_get_dynamic_field_object(),
            self.iotax_get_owned_objects(),
            self.iota_get_move_function_arg_types(),
            self.iota_get_normalized_move_function(),
            self.iota_get_normalized_move_module(),
            self.iota_get_normalized_move_modules_by_package(),
            self.iota_get_normalized_move_struct(),
            self.multi_get_objects_example(),
            self.multi_get_transaction_blocks(),
            self.iotax_get_validators_apy(),
            self.iotax_get_dynamic_fields(),
            self.iotax_get_dynamic_field_object(),
            self.iotax_get_owned_objects(),
            self.iotax_query_events(),
            self.iotax_get_latest_iota_system_state(),
            self.get_protocol_config(),
            self.iota_get_chain_identifier(),
            self.iotax_get_stakes(),
            self.iotax_get_stakes_by_ids(),
            self.iota_try_multi_get_past_objects(),
        ]
        .into_iter()
        .map(|example| (example.function_name, example.examples))
        .collect()
    }

    fn batch_transaction_examples(&mut self) -> Examples {
        let signer = Address::from(ObjectId::new(self.rng.random()));
        let recipient = Address::from(ObjectId::new(self.rng.random()));
        let gas_id = ObjectId::new(self.rng.random());
        let object_id = ObjectId::new(self.rng.random());
        let coin_ref = random_object_ref();
        let random_amount: u64 = 10;

        let tx_params = vec![
            RPCTransactionRequestParams::MoveCallRequestParams(MoveCallParams {
                package_object_id: ObjectId::FRAMEWORK,
                module: "pay".to_string(),
                function: "split".to_string(),
                type_arguments: vec![IotaTypeTag::new("0x2::iota::IOTA".to_string())],
                arguments: vec![
                    IotaJsonValue::new(json!(coin_ref.object_id)).unwrap(),
                    IotaJsonValue::new(json!(random_amount)).unwrap(),
                ]
                .into_iter()
                .map(PtbInput::CallArg)
                .collect(),
            }),
            RPCTransactionRequestParams::TransferObjectRequestParams(TransferObjectParams {
                recipient,
                object_id,
            }),
        ];

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder
                .move_call(
                    ObjectId::FRAMEWORK,
                    Identifier::from_static("pay"),
                    Identifier::from_static("split"),
                    vec![],
                    vec![
                        CallArg::ImmutableOrOwned(coin_ref),
                        CallArg::pure(&random_amount),
                    ],
                )
                .unwrap();
            builder
                .transfer_object(
                    recipient,
                    ObjectReference::new(
                        object_id,
                        Version::from_u64(1),
                        ObjectDigest::new(self.rng.random()),
                    ),
                )
                .unwrap();
            builder.finish()
        };
        let gas_price = 10;
        let tx = Transaction::new_programmable(
            signer,
            vec![ObjectReference::new(
                gas_id,
                Version::from_u64(1),
                ObjectDigest::new(self.rng.random()),
            )],
            pt,
            TEST_ONLY_GAS_UNIT_FOR_TRANSFER * gas_price,
            gas_price,
        );

        let result = TransactionBlockBytes::from_data(tx).unwrap();

        Examples::new(
            "iota_batchTransaction",
            vec![ExamplePairing::new(
                "Creates unsigned batch transaction data.",
                vec![
                    ("signer", json!(signer)),
                    ("single_transaction_params", json!(tx_params)),
                    ("gas", json!(gas_id)),
                    ("gas_budget", json!(1000)),
                    ("txn_builder_mode", json!("Commit")),
                ],
                json!(result),
            )],
        )
    }

    fn execute_transaction_example(&mut self) -> Examples {
        let (data, signatures, _, _, result) = self.get_transfer_data_response();
        let tx_bytes = TransactionBlockBytes::from_data(data).unwrap();

        Examples::new(
            "iota_executeTransactionBlock",
            vec![ExamplePairing::new(
                "Executes a transaction with serialized signatures.",
                vec![
                    ("tx_bytes", json!(tx_bytes.tx_bytes)),
                    (
                        "signatures",
                        json!(
                            signatures
                                .into_iter()
                                .map(|sig| sig.to_base64())
                                .collect::<Vec<_>>()
                        ),
                    ),
                    (
                        "options",
                        json!(IotaTransactionBlockResponseOptions::full_content()),
                    ),
                    (
                        "request_type",
                        json!(ExecuteTransactionRequestType::WaitForLocalExecution),
                    ),
                ],
                json!(result),
            )],
        )
    }

    fn dry_run_transaction_block(&mut self) -> Examples {
        let (data, _, _, _, result) = self.get_transfer_data_response();
        let tx_bytes = TransactionBlockBytes::from_data(data).unwrap();

        Examples::new(
            "iota_dryRunTransactionBlock",
            vec![ExamplePairing::new(
                "Dry runs a transaction block to get back estimated gas fees and other potential effects.",
                vec![("tx_bytes", json!(tx_bytes.tx_bytes))],
                json!(result),
            )],
        )
    }

    fn dev_inspect_transaction_block(&mut self) -> Examples {
        let (data, _, _, _, result) = self.get_transfer_data_response();
        let tx_bytes = TransactionBlockBytes::from_data(data).unwrap();

        let dev_inspect_results = DevInspectResults {
            effects: result.effects.unwrap(),
            events: IotaTransactionBlockEvents { data: vec![] },
            results: None,
            error: None,
            raw_txn_data: vec![],
            raw_effects: vec![],
        };

        Examples::new(
            "iota_devInspectTransactionBlock",
            vec![ExamplePairing::new(
                "Runs the transaction in dev-inspect mode. Which allows for nearly any transaction (or Move call) with any arguments. Detailed results are provided, including both the transaction effects and any return values.",
                vec![
                    (
                        "sender_address",
                        json!(Address::from(ObjectId::new(self.rng.random()))),
                    ),
                    ("tx_bytes", json!(tx_bytes.tx_bytes)),
                    ("gas_price", json!(1000)),
                    ("epoch", json!(8888)),
                    ("additional_args", json!(None::<DevInspectArgs>)),
                ],
                json!(dev_inspect_results),
            )],
        )
    }

    fn multi_get_objects_example(&mut self) -> Examples {
        let objects = self.get_object_responses(5);
        let object_ids = objects
            .iter()
            .map(|o| o.object_id().unwrap())
            .collect::<Vec<_>>();
        Examples::new(
            "iota_multiGetObjects",
            vec![ExamplePairing::new(
                "Gets objects by IDs.",
                vec![
                    ("object_ids", json!(object_ids)),
                    ("options", json!(IotaObjectDataOptions::full_content())),
                ],
                json!(objects),
            )],
        )
    }

    fn get_object_responses(&mut self, object_count: usize) -> Vec<IotaObjectResponse> {
        (0..object_count)
            .map(|_| {
                let object_id = ObjectId::new(self.rng.random());
                let coin = GasCoin::new(object_id, 100000000);

                IotaObjectResponse::new_with_data(IotaObjectData {
                    content: Some(
                        IotaParsedData::try_from_object(
                            coin.to_move_struct(Version::from_u64(1)),
                            GasCoin::layout(),
                        )
                        .unwrap(),
                    ),
                    owner: Some(Owner::Address(Address::from(ObjectId::new(
                        self.rng.random(),
                    )))),
                    previous_transaction: Some(TransactionDigest::new(self.rng.random())),
                    storage_rebate: Some(100),
                    object_id,
                    version: Version::from_u64(1),
                    digest: ObjectDigest::new(self.rng.random()),
                    object_type: Some(ObjectType::Struct(StructTag::new_gas_coin().into())),
                    bcs: None,
                    display: None,
                })
            })
            .collect()
    }

    fn get_object_example(&mut self) -> Examples {
        let result = self.get_object_responses(1).pop().unwrap();
        Examples::new(
            "iota_getObject",
            vec![ExamplePairing::new(
                "Gets Object data for the ID in the request.",
                vec![
                    ("object_id", json!(result.object_id().unwrap())),
                    ("options", json!(IotaObjectDataOptions::full_content())),
                ],
                json!(result),
            )],
        )
    }

    fn get_past_object_example(&mut self) -> Examples {
        let object_id = ObjectId::new(self.rng.random());

        let coin = GasCoin::new(object_id, 10000);

        let result = IotaPastObjectResponse::VersionFound(IotaObjectData {
            content: Some(
                IotaParsedData::try_from_object(
                    coin.to_move_struct(Version::from_u64(1)),
                    GasCoin::layout(),
                )
                .unwrap(),
            ),
            owner: Some(Owner::Address(Address::from(ObjectId::new(
                self.rng.random(),
            )))),
            previous_transaction: Some(TransactionDigest::new(self.rng.random())),
            storage_rebate: Some(100),
            object_id,
            version: Version::from_u64(4),
            digest: ObjectDigest::new(self.rng.random()),
            object_type: Some(ObjectType::Struct(StructTag::new_gas_coin().into())),
            bcs: None,
            display: None,
        });

        Examples::new(
            "iota_tryGetPastObject",
            vec![ExamplePairing::new(
                "Gets Past Object data.",
                vec![
                    ("object_id", json!(object_id)),
                    ("version", json!(4)),
                    ("options", json!(IotaObjectDataOptions::full_content())),
                ],
                json!(result),
            )],
        )
    }

    fn get_checkpoint_example(&mut self) -> Examples {
        let result = Checkpoint {
            epoch: 5000,
            sequence_number: 1000,
            digest: CheckpointDigest::new(self.rng.random()),
            network_total_transactions: 792385,
            previous_digest: Some(CheckpointDigest::new(self.rng.random())),
            epoch_rolling_gas_cost_summary: Default::default(),
            timestamp_ms: 1676911928,
            end_of_epoch_data: None,
            transactions: vec![TransactionDigest::new(self.rng.random())],
            checkpoint_commitments: vec![],
            validator_signature: AggregateAuthoritySignature::default(),
        };

        Examples::new(
            "iota_getCheckpoint",
            vec![ExamplePairing::new(
                "Gets checkpoint information for the checkpoint ID in the request.",
                vec![("id", json!(CheckpointId::SequenceNumber(1000)))],
                json!(result),
            )],
        )
    }

    fn get_checkpoints(&mut self) -> Examples {
        let limit = 4;
        let descending_order = false;
        let seq = 1004;
        let page = (0..4)
            .map(|idx| Checkpoint {
                epoch: 5000,
                sequence_number: seq + 1 + idx,
                digest: CheckpointDigest::new(self.rng.random()),
                network_total_transactions: 792385,
                previous_digest: Some(CheckpointDigest::new(self.rng.random())),
                epoch_rolling_gas_cost_summary: Default::default(),
                timestamp_ms: 1676911928,
                end_of_epoch_data: None,
                transactions: vec![TransactionDigest::new(self.rng.random())],
                checkpoint_commitments: vec![],
                validator_signature: AggregateAuthoritySignature::default(),
            })
            .collect::<Vec<_>>();
        let pagelen = page.len() as u64;
        let result = CheckpointPage {
            data: page,
            next_cursor: Some((seq + pagelen).into()),
            has_next_page: true,
            oldest_available_checkpoint: Some(0u64.into()),
        };

        Examples::new(
            "iota_getCheckpoints",
            vec![ExamplePairing::new(
                "Gets a paginated list in descending order of all checkpoints starting at the provided cursor. Each page of results has a maximum number of checkpoints set by the provided limit.",
                vec![
                    ("cursor", json!(seq.to_string())),
                    ("limit", json!(limit)),
                    ("descending_order", json!(descending_order)),
                ],
                json!(result),
            )],
        )
    }

    fn get_owned_objects(&mut self) -> Examples {
        let owner = Address::from(ObjectId::new(self.rng.random()));
        let result = (0..4)
            .map(|_| IotaObjectData {
                object_id: ObjectId::new(self.rng.random()),
                version: Default::default(),
                digest: ObjectDigest::new(self.rng.random()),
                object_type: Some(ObjectType::Struct(StructTag::new_gas_coin().into())),
                owner: Some(Owner::Address(owner)),
                previous_transaction: Some(TransactionDigest::new(self.rng.random())),
                storage_rebate: None,
                display: None,
                content: None,
                bcs: None,
            })
            .collect::<Vec<_>>();

        Examples::new(
            "iota_getOwnedObjects",
            vec![ExamplePairing::new(
                "Gets objects owned by the address in the request.",
                vec![
                    ("address", json!(owner)),
                    (
                        "query",
                        json!(IotaObjectResponseQuery {
                            filter: Some(IotaObjectDataFilter::StructType(
                                StructTag::from_str("0x2::coin::Coin<0x2::iota::IOTA>").unwrap()
                            )),
                            options: Some(
                                IotaObjectDataOptions::new()
                                    .with_type()
                                    .with_owner()
                                    .with_previous_transaction()
                            )
                        }),
                    ),
                    ("cursor", json!(ObjectId::new(self.rng.random()))),
                    ("limit", json!(100)),
                    ("at_checkpoint", json!(None::<CheckpointId>)),
                ],
                json!(result),
            )],
        )
    }

    fn get_total_transaction_blocks(&mut self) -> Examples {
        Examples::new(
            "iota_getTotalTransactionBlocks",
            vec![ExamplePairing::new(
                "Gets total number of transactions on the network.",
                vec![],
                json!("2451485"),
            )],
        )
    }

    fn iota_is_transaction_indexed_on_node(&mut self) -> Examples {
        let digest = TransactionDigest::random_with(&mut self.rng);
        Examples::new(
            "iota_isTransactionIndexedOnNode",
            vec![ExamplePairing::new(
                "Returns if the transaction has been indexed on the fullnode.",
                vec![("digest", json!(digest))],
                json!(true),
            )],
        )
    }

    fn get_transaction_block(&mut self) -> Examples {
        let (_, _, _, _, result) = self.get_transfer_data_response();
        Examples::new(
            "iota_getTransactionBlock",
            vec![ExamplePairing::new(
                "Returns the transaction response object for specified transaction digest.",
                vec![
                    ("digest", json!(result.digest)),
                    (
                        "options",
                        json!(
                            IotaTransactionBlockResponseOptions::new()
                                .with_input()
                                .with_effects()
                                .with_events()
                        ),
                    ),
                ],
                json!(result),
            )],
        )
    }

    fn query_transaction_blocks(&mut self) -> Examples {
        let mut data = self.get_transaction_digests(5..9);
        let has_next_page = data.len() > (9 - 5);
        data.truncate(9 - 5);
        let next_cursor = data.last().cloned();
        let data = data
            .into_iter()
            .map(IotaTransactionBlockResponse::new)
            .collect();

        let result = TransactionBlocksPage {
            data,
            next_cursor,
            has_next_page,
            oldest_available_checkpoint: Some(0u64.into()),
        };
        Examples::new(
            "iotax_queryTransactionBlocks",
            vec![ExamplePairing::new(
                "Returns the transaction digest for specified query criteria.",
                vec![
                    (
                        "query",
                        json!(IotaTransactionBlockResponseQuery {
                            filter: Some(TransactionFilter::InputObject(ObjectId::new(
                                self.rng.random()
                            ))),
                            options: None,
                        }),
                    ),
                    ("cursor", json!(TransactionDigest::new(self.rng.random()))),
                    ("limit", json!(100)),
                    ("descending_order", json!(false)),
                ],
                json!(result),
            )],
        )
    }

    fn multi_get_transaction_blocks(&mut self) -> Examples {
        let data = (0..3)
            .map(|_| self.get_transfer_data_response().4)
            .collect::<Vec<_>>();
        let digests = data.iter().map(|x| x.digest).collect::<Vec<_>>();
        Examples::new(
            "iota_multiGetTransactionBlocks",
            vec![ExamplePairing::new(
                "Returns the transaction data for specified digest.",
                vec![
                    ("digests", json!(digests)),
                    (
                        "options",
                        json!(
                            IotaTransactionBlockResponseOptions::new()
                                .with_input()
                                .with_effects()
                                .with_events()
                        ),
                    ),
                ],
                json!(data),
            )],
        )
    }

    fn get_transaction_digests(&mut self, range: Range<u64>) -> Vec<TransactionDigest> {
        range
            .into_iter()
            .map(|_| TransactionDigest::new(self.rng.random()))
            .collect()
    }

    fn get_event_ids(&mut self, range: Range<u64>) -> Vec<EventID> {
        range
            .into_iter()
            .map(|_| EventID {
                tx_digest: TransactionDigest::new(self.rng.random()),
                event_seq: 1,
            })
            .collect()
    }

    fn get_protocol_config(&mut self) -> Examples {
        let version = Some(ProtocolVersion::MAX.as_u64());
        Examples::new(
            "iota_getProtocolConfig",
            vec![ExamplePairing::new(
                "Returns the protocol config for the given protocol version. If none is specified, the node uses the version of the latest epoch it has processed",
                vec![("version", json!(version))],
                json!(Self::get_protocol_config_impl(version)),
            )],
        )
    }

    fn get_protocol_config_impl(version: Option<u64>) -> ProtocolConfigResponse {
        ProtocolConfigResponse::from(
            version
                .map(|v| {
                    ProtocolConfig::get_for_version_if_supported(v.into(), Chain::Unknown)
                        .unwrap_or(ProtocolConfig::get_for_min_version())
                })
                .unwrap_or(ProtocolConfig::get_for_min_version()),
        )
    }

    fn get_transfer_data_response(
        &mut self,
    ) -> (
        Transaction,
        Vec<UserSignature>,
        Address,
        ObjectId,
        IotaTransactionBlockResponse,
    ) {
        let (signer, key): (_, AccountPrivateKey) = get_key_pair_from_rng(&mut self.rng);
        let recipient = Address::from(ObjectId::new(self.rng.random()));
        let obj_id = ObjectId::new(self.rng.random());
        let gas_ref = ObjectReference::new(
            ObjectId::new(self.rng.random()),
            Version::from_u64(2),
            ObjectDigest::new(self.rng.random()),
        );
        let object_ref = ObjectReference::new(
            obj_id,
            Version::from_u64(2),
            ObjectDigest::new(self.rng.random()),
        );

        let tx = Transaction::new_transfer(
            recipient,
            object_ref,
            signer,
            gas_ref,
            TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10,
            10,
        );
        let data1 = tx.clone();
        let data2 = tx.clone();

        let tx = to_sender_signed_transaction(tx, &key);
        let signatures = tx.data().signatures().to_vec();
        let raw_transaction = bcs::to_bytes(tx.data()).unwrap();

        let tx_digest = tx.digest();
        let object_change = ObjectChange::Transferred {
            sender: signer,
            recipient: Owner::Address(recipient),
            object_type: parse_iota_struct_tag("0x2::example::Object").unwrap(),
            object_id: object_ref.object_id,
            version: object_ref.version,
            digest: ObjectDigest::new(self.rng.random()),
        };
        struct NoOpsModuleResolver;
        impl ModuleResolver for NoOpsModuleResolver {
            type Error = Error;
            fn get_module(&self, _id: &ModuleId) -> Result<Option<Vec<u8>>, Self::Error> {
                Ok(None)
            }
        }
        let result = IotaTransactionBlockResponse {
            digest: *tx_digest,
            effects: Some(IotaTransactionBlockEffects::V1(
                IotaTransactionBlockEffectsV1 {
                    status: IotaExecutionStatus::Success,
                    executed_epoch: 0,
                    modified_at_versions: vec![],
                    gas_used: GasCostSummary {
                        computation_cost: 100,
                        computation_cost_burned: 100,
                        storage_cost: 100,
                        storage_rebate: 10,
                        non_refundable_storage_fee: 0,
                    },
                    shared_objects: vec![],
                    transaction_digest: TransactionDigest::new(self.rng.random()),
                    created: vec![],
                    mutated: vec![
                        OwnedObjectRef {
                            owner: Owner::Address(signer),
                            reference: gas_ref,
                        },
                        OwnedObjectRef {
                            owner: Owner::Address(recipient),
                            reference: object_ref,
                        },
                    ],
                    unwrapped: vec![],
                    deleted: vec![],
                    unwrapped_then_deleted: vec![],
                    wrapped: vec![],
                    gas_object: OwnedObjectRef {
                        owner: Owner::Object(ObjectId::from(signer)),
                        reference: gas_ref,
                    },
                    events_digest: Some(TransactionEventsDigest::new(self.rng.random())),
                    dependencies: vec![],
                },
            )),
            events: None,
            object_changes: Some(vec![object_change]),
            balance_changes: None,
            timestamp_ms: None,
            transaction: Some(IotaTransactionBlock {
                data: IotaTransactionBlockData::try_from_with_module_cache(
                    data1,
                    &&mut NoOpsModuleResolver,
                    *tx_digest,
                )
                .unwrap(),
                tx_signatures: signatures.clone(),
            }),
            raw_transaction,
            confirmed_local_execution: None,
            checkpoint: None,
            errors: vec![],
            raw_effects: vec![],
        };

        (data2, signatures, recipient, obj_id, result)
    }

    fn get_events(&mut self) -> Examples {
        let tx_dig =
            TransactionDigest::from_str("11a72GCQ5hGNpWGh2QhQkkusTEGS6EDqifJqxr7nSYX").unwrap();
        let event = IotaEvent {
            id: EventID {
                tx_digest: tx_dig,
                event_seq: 0,
            },
            package_id: ObjectId::new(self.rng.random()),
            transaction_module: Identifier::from_static("test_module"),
            sender: Address::from(ObjectId::new(self.rng.random())),
            struct_tag: parse_iota_struct_tag("0x9::test::TestEvent").unwrap(),
            parsed_json: json!({"test": "example value"}).into(),
            bcs: BcsEvent::new(vec![]),
            timestamp_ms: None,
        };

        Examples::new(
            "iota_getEvents",
            vec![ExamplePairing::new(
                "Returns the events the transaction in the request emits.",
                vec![("transaction_digest", json!(tx_dig))],
                json!(vec![event]),
            )],
        )
    }

    fn iota_get_committee_info(&mut self) -> Examples {
        let epoch = 5000;
        let committee = json!(Committee::new_simple_test_committee_of_size(4));
        let vals = json!(committee[0]["voting_rights"]);
        let iotacomm = IotaCommittee {
            epoch,
            validators: serde_json::from_value(vals).unwrap(),
        };

        Examples::new(
            "iotax_getCommitteeInfo",
            vec![ExamplePairing::new(
                "Gets committee information for epoch 5000.",
                vec![("epoch", json!(epoch.to_string()))],
                json!(iotacomm),
            )],
        )
    }

    fn iota_get_reference_gas_price(&mut self) -> Examples {
        let result = 1000;
        Examples::new(
            "iotax_getReferenceGasPrice",
            vec![ExamplePairing::new(
                "Gets reference gas price information for the network.",
                vec![],
                json!(result),
            )],
        )
    }

    fn iotax_get_all_balances(&mut self) -> Examples {
        let address = Address::from(ObjectId::new(self.rng.random()));

        let result = Balance {
            coin_type: "0x2::iota::IOTA".to_string(),
            coin_object_count: 15,
            total_balance: 3000000000,
        };
        Examples::new(
            "iotax_getAllBalances",
            vec![ExamplePairing::new(
                "Gets all balances for the address in the request.",
                vec![("owner", json!(address))],
                json!(vec![result]),
            )],
        )
    }

    fn iotax_get_all_coins(&mut self) -> Examples {
        let limit = 3;
        let owner = Address::from(ObjectId::new(self.rng.random()));
        let cursor = ObjectId::new(self.rng.random());
        let next = ObjectId::new(self.rng.random());
        let coins = (0..3)
            .map(|_| Coin {
                coin_type: "0x2::iota::IOTA".to_string(),
                coin_object_id: ObjectId::new(self.rng.random()),
                version: Version::from_u64(103626),
                digest: ObjectDigest::new(self.rng.random()),
                balance: 200000000,
                // locked_until_epoch: None,
                previous_transaction: TransactionDigest::new(self.rng.random()),
            })
            .collect::<Vec<_>>();
        let page = CoinPage {
            data: coins,
            next_cursor: Some(OwnedObjectCursor::from_object_id(next)),
            has_next_page: true,
            oldest_available_checkpoint: None,
        };

        Examples::new(
            "iotax_getAllCoins",
            vec![ExamplePairing::new(
                "Gets all coins for the address in the request body. Begin listing the coins that are after the provided `cursor` value and return only the `limit` amount of results per page.",
                vec![
                    ("owner", json!(owner)),
                    ("cursor", json!(cursor)),
                    ("limit", json!(limit)),
                ],
                json!(page),
            )],
        )
    }

    fn iotax_get_balance(&mut self) -> Examples {
        let owner = Address::from(ObjectId::new(self.rng.random()));
        let coin_type = "0x168da5bf1f48dafc111b0a488fa454aca95e0b5e::usdc::USDC".to_string();
        let result = Balance {
            coin_type: coin_type.clone(),
            coin_object_count: 15,
            total_balance: 15,
        };

        Examples::new(
            "iotax_getBalance",
            vec![ExamplePairing::new(
                "Gets the balance of the specified type of coin for the address in the request.",
                vec![("owner", json!(owner)), ("coin_type", json!(coin_type))],
                json!(result),
            )],
        )
    }

    fn iotax_get_coin_metadata(&mut self) -> Examples {
        let result = IotaCoinMetadata {
            decimals: 9,
            name: "Usdc".to_string(),
            symbol: "USDC".to_string(),
            description: "Stable coin.".to_string(),
            icon_url: None,
            id: Some(ObjectId::new(self.rng.random())),
        };

        Examples::new(
            "iotax_getCoinMetadata",
            vec![ExamplePairing::new(
                "Gets the metadata for the coin type in the request.",
                vec![(
                    "coin_type",
                    json!("0x168da5bf1f48dafc111b0a488fa454aca95e0b5e::usdc::USDC".to_string()),
                )],
                json!(result),
            )],
        )
    }

    fn iota_get_latest_checkpoint_sequence_number(&mut self) -> Examples {
        let result = "507021";
        Examples::new(
            "iota_getLatestCheckpointSequenceNumber",
            vec![ExamplePairing::new(
                "Gets the sequence number for the latest checkpoint.",
                vec![],
                json!(result),
            )],
        )
    }

    fn iotax_get_coins(&mut self) -> Examples {
        let coin_type = "0x2::iota::IOTA".to_string();
        let owner = Address::from(ObjectId::new(self.rng.random()));
        let coins = (0..3)
            .map(|_| Coin {
                coin_type: coin_type.clone(),
                coin_object_id: ObjectId::new(self.rng.random()),
                version: Version::from_u64(103626),
                digest: ObjectDigest::new(self.rng.random()),
                balance: 200000000,
                // locked_until_epoch: None,
                previous_transaction: TransactionDigest::new(self.rng.random()),
            })
            .collect::<Vec<_>>();

        let next_cursor = coins.last().unwrap().coin_object_id;

        let page = CoinPage {
            data: coins,
            next_cursor: Some(OwnedObjectCursor::from_object_id(next_cursor)),
            has_next_page: true,
            oldest_available_checkpoint: None,
        };

        Examples::new(
            "iotax_getCoins",
            vec![ExamplePairing::new(
                "Gets all IOTA coins owned by the address provided. Return a paginated list of `limit` results per page. Similar to `iotax_getAllCoins`, but provides a way to filter by coin type.",
                vec![
                    ("owner", json!(owner)),
                    ("coin_type", json!(coin_type)),
                    ("cursor", json!(ObjectId::new(self.rng.random()))),
                    ("limit", json!(3)),
                ],
                json!(page),
            )],
        )
    }

    fn iotax_get_total_supply(&mut self) -> Examples {
        let mut coin = ObjectId::new(self.rng.random()).to_string();
        coin.push_str("::acoin::ACOIN");

        let result = IotaSupply { value: 12023692 };

        Examples::new(
            "iotax_getTotalSupply",
            vec![ExamplePairing::new(
                "Gets total supply for the type of coin provided.",
                vec![("coin_type", json!(coin))],
                json!(result),
            )],
        )
    }

    fn iota_get_move_function_arg_types(&mut self) -> Examples {
        let result = vec![
            MoveFunctionArgType::Object(ByMutableReference),
            MoveFunctionArgType::Pure,
            MoveFunctionArgType::Pure,
            MoveFunctionArgType::Object(ByValue),
            MoveFunctionArgType::Object(ByImmutableReference),
            MoveFunctionArgType::Object(ByValue),
            MoveFunctionArgType::Object(ByMutableReference),
        ];

        Examples::new(
            "iota_getMoveFunctionArgTypes",
            vec![ExamplePairing::new(
                "Returns the argument types for the package and function the request provides.",
                vec![
                    ("package", json!(ObjectId::new(self.rng.random()))),
                    ("module", json!("my_module".to_string())),
                    ("function", json!("mint".to_string())),
                ],
                json!(result),
            )],
        )
    }

    fn iota_get_normalized_move_function(&mut self) -> Examples {
        let ability_set = IotaMoveAbilitySet {
            abilities: vec![IotaMoveAbility::Store, IotaMoveAbility::Key],
        };

        let result = IotaMoveNormalizedFunction {
            is_entry: false,
            type_parameters: vec![ability_set],
            parameters: vec![IotaMoveNormalizedType::U64],
            visibility: IotaMoveVisibility::Public,
            return_: vec![IotaMoveNormalizedType::U64],
        };

        Examples::new(
            "iota_getNormalizedMoveFunction",
            vec![ExamplePairing::new(
                "Returns the structured representation of the function the request provides.",
                vec![
                    ("package", json!(ObjectId::new(self.rng.random()))),
                    ("module_name", json!("moduleName".to_string())),
                    ("function_name", json!("functionName".to_string())),
                ],
                json!(result),
            )],
        )
    }

    fn iota_get_normalized_move_module(&mut self) -> Examples {
        let result = IotaMoveNormalizedModule {
            address: ObjectId::new(self.rng.random()).to_string(),
            exposed_functions: BTreeMap::new(),
            file_format_version: 6,
            friends: vec![],
            name: "module".to_string(),
            structs: BTreeMap::new(),
            enums: BTreeMap::new(),
        };

        Examples::new(
            "iota_getNormalizedMoveModule",
            vec![ExamplePairing::new(
                "Gets a structured representation of the Move module for the package in the request.",
                vec![
                    ("package", json!(ObjectId::new(self.rng.random()))),
                    ("module_name", json!("module".to_string())),
                ],
                json!(result),
            )],
        )
    }

    fn iota_get_normalized_move_modules_by_package(&mut self) -> Examples {
        let result = IotaMoveNormalizedModule {
            address: ObjectId::new(self.rng.random()).to_string(),
            exposed_functions: BTreeMap::new(),
            file_format_version: 6,
            friends: vec![],
            name: "module".to_string(),
            structs: BTreeMap::new(),
            enums: BTreeMap::new(),
        };

        Examples::new(
            "iota_getNormalizedMoveModulesByPackage",
            vec![ExamplePairing::new(
                "Gets structured representations of all the modules for the package in the request.",
                vec![("package", json!(ObjectId::new(self.rng.random())))],
                json!(result),
            )],
        )
    }

    fn iota_get_normalized_move_struct(&mut self) -> Examples {
        let abilities = IotaMoveAbilitySet {
            abilities: vec![IotaMoveAbility::Store, IotaMoveAbility::Key],
        };
        let fields = vec![].into_iter().collect::<Vec<_>>();
        let type_parameters = vec![].into_iter().collect::<Vec<_>>();
        let result = IotaMoveNormalizedStruct {
            abilities,
            fields,
            type_parameters,
        };

        Examples::new(
            "iota_getNormalizedMoveStruct",
            vec![ExamplePairing::new(
                "Gets a structured representation of the struct in the request.",
                vec![
                    ("package", json!(ObjectId::new(self.rng.random()))),
                    ("module_name", json!("module".to_string())),
                    ("struct_name", json!("StructName".to_string())),
                ],
                json!(result),
            )],
        )
    }

    fn iotax_get_validators_apy(&mut self) -> Examples {
        let result = vec![
            ValidatorApy {
                address: Address::from(ObjectId::new(self.rng.random())),
                apy: 0.06,
            },
            ValidatorApy {
                address: Address::from(ObjectId::new(self.rng.random())),
                apy: 0.02,
            },
            ValidatorApy {
                address: Address::from(ObjectId::new(self.rng.random())),
                apy: 0.05,
            },
        ];

        Examples::new(
            "iotax_getValidatorsApy",
            vec![ExamplePairing::new(
                "Gets the APY for all validators.",
                vec![],
                json!(ValidatorApys {
                    apys: result,
                    epoch: 420
                }),
            )],
        )
    }

    fn iotax_get_dynamic_fields(&mut self) -> Examples {
        let object_id = ObjectId::new(self.rng.random());
        let dynamic_fields = (0..3)
            .map(|_| DynamicFieldInfo {
                name: DynamicFieldName {
                    type_tag: TypeTag::from_str("0x9::test::TestField").unwrap(),
                    value: serde_json::Value::String("some_value".to_string()),
                },
                bcs_name: bcs::to_bytes("0x9::test::TestField").unwrap(),
                type_: DynamicFieldType::DynamicField,
                object_type: "test".to_string(),
                object_id: ObjectId::new(self.rng.random()),
                version: Version::from_u64(1),
                digest: ObjectDigest::new(self.rng.random()),
            })
            .map(Into::into)
            .collect::<Vec<_>>();

        let next_cursor = ObjectId::new(self.rng.random());

        let page = DynamicFieldPage {
            data: dynamic_fields,
            next_cursor: Some(next_cursor),
            has_next_page: true,
            oldest_available_checkpoint: None,
        };

        Examples::new(
            "iotax_getDynamicFields",
            vec![ExamplePairing::new(
                "Gets dynamic fields for the object the request provides in a paginated list of `limit` \
                dynamic field results per page. The default limit is 50.",
                vec![
                    ("parent_object_id", json!(object_id)),
                    ("cursor", json!(ObjectId::new(self.rng.random()))),
                    ("limit", json!(3)),
                ],
                json!(page),
            )],
        )
    }

    fn iotax_get_dynamic_field_object(&mut self) -> Examples {
        let parent_object_id = ObjectId::new(self.rng.random());
        let field_name = DynamicFieldName {
            type_tag: TypeTag::from_str("0x9::test::TestField").unwrap(),
            value: serde_json::Value::String("some_value".to_string()),
        };

        let struct_tag = parse_iota_struct_tag("0x9::test::TestField").unwrap();
        let contents = bcs::to_bytes(&UID::new(parent_object_id)).unwrap();
        let resp = IotaObjectResponse::new_with_data(IotaObjectData {
            content: Some(
                IotaParsedData::try_from_object(
                    {
                        MoveStruct::new_from_execution_with_limit(
                            struct_tag.clone(),
                            Version::from_u64(1),
                            contents,
                            100,
                        )
                        .unwrap()
                    },
                    MoveStructLayout {
                        type_: struct_tag_sdk_to_core(&struct_tag),
                        fields: vec![MoveFieldLayout::new(
                            ident_str!("id").to_owned(),
                            MoveTypeLayout::Struct(Box::new(UID::layout())),
                        )],
                    },
                )
                .unwrap(),
            ),
            owner: Some(Owner::Address(Address::from(ObjectId::new(
                self.rng.random(),
            )))),
            previous_transaction: Some(TransactionDigest::new(self.rng.random())),
            storage_rebate: Some(100),
            object_id: parent_object_id,
            version: Version::from_u64(1),
            digest: ObjectDigest::new(self.rng.random()),
            object_type: Some(ObjectType::Struct(
                parse_iota_struct_tag("0x9::test::TestField")
                    .unwrap()
                    .into(),
            )),
            bcs: None,
            display: None,
        });
        Examples::new(
            "iotax_getDynamicFieldObject",
            vec![ExamplePairing::new(
                "Gets the information for the dynamic field the request provides.",
                vec![
                    ("parent_object_id", json!(parent_object_id)),
                    ("name", json!(field_name)),
                ],
                json!(resp),
            )],
        )
    }

    fn iotax_get_owned_objects(&mut self) -> Examples {
        let owner = Address::from(ObjectId::new(self.rng.random()));
        let version: u64 = 13488;
        let options = Some(
            IotaObjectDataOptions::new()
                .with_type()
                .with_owner()
                .with_previous_transaction(),
        );
        let filter = Some(IotaObjectDataFilter::MatchAll(vec![
            IotaObjectDataFilter::StructType(
                StructTag::from_str("0x2::coin::Coin<0x2::iota::IOTA>").unwrap(),
            ),
            IotaObjectDataFilter::AddressOwner(owner),
            IotaObjectDataFilter::Version(version),
        ]));
        let query = json!(IotaObjectResponseQuery { filter, options });
        let object_id = ObjectId::new(self.rng.random());

        let items = (0..3)
            .map(|_| {
                IotaObjectResponse::new_with_data(IotaObjectData {
                    content: None,
                    owner: Some(Owner::Address(owner)),
                    previous_transaction: Some(TransactionDigest::new(self.rng.random())),
                    storage_rebate: Some(100),
                    object_id: ObjectId::new(self.rng.random()),
                    version: Version::from_u64(version),
                    digest: ObjectDigest::new(self.rng.random()),
                    object_type: Some(ObjectType::Struct(StructTag::new_gas_coin().into())),
                    bcs: None,
                    display: None,
                })
            })
            .collect::<Vec<_>>();

        let next_cursor = items.last().unwrap().object_id();
        let result = ObjectsPage {
            data: items,
            next_cursor: Some(OwnedObjectCursor::from_object_id(next_cursor.unwrap())),
            has_next_page: true,
            oldest_available_checkpoint: None,
        };

        Examples::new(
            "iotax_getOwnedObjects",
            vec![ExamplePairing::new(
                "Returns all the objects the address provided in the request owns and that match the filter. \
                By default, only the digest value is returned, but the request returns additional information \
                by setting the relevant keys to true. A cursor value is also provided, so the list of results \
                begin after that value.",
                vec![
                    ("address", json!(owner)),
                    ("query", json!(query)),
                    ("cursor", json!(object_id)),
                    ("limit", json!(3)),
                ],
                json!(result),
            )],
        )
    }

    fn iotax_query_events(&mut self) -> Examples {
        let package_id = ObjectId::new(self.rng.random());
        let identifier = Identifier::from_static("test");
        let mut event_ids = self.get_event_ids(5..9);
        let has_next_page = event_ids.len() > (9 - 5);
        event_ids.truncate(9 - 5);
        let next_cursor = event_ids.last().cloned();
        let cursor = event_ids.last().cloned();

        let data = event_ids
            .into_iter()
            .map(|event_id| IotaEvent {
                id: event_id,
                package_id,
                transaction_module: identifier.clone(),
                sender: Address::from(ObjectId::new(self.rng.random())),
                struct_tag: StructTag::from_str("0x3::test::Test<0x3::test::Test>").unwrap(),
                parsed_json: serde_json::Value::String("some_value".to_string()).into(),
                bcs: BcsEvent::new(vec![]),
                timestamp_ms: None,
            })
            .collect();

        let result = EventPage {
            data,
            next_cursor,
            has_next_page,
            oldest_available_checkpoint: Some(0u64.into()),
        };
        Examples::new(
            "iotax_queryEvents",
            vec![ExamplePairing::new(
                "Returns the events for a specified query criteria.",
                vec![
                    (
                        "query",
                        json!(EventFilter::MoveModule {
                            package: ObjectId::new(self.rng.random()),
                            module: Identifier::from_static("test"),
                        }),
                    ),
                    ("cursor", json!(cursor)),
                    ("limit", json!(100)),
                    ("descending_order", json!(false)),
                ],
                json!(result),
            )],
        )
    }

    fn iotax_get_latest_iota_system_state(&mut self) -> Examples {
        let result = "some_system_state";
        Examples::new(
            "iotax_getLatestIotaSystemState",
            vec![ExamplePairing::new(
                "Gets objects owned by the address in the request.",
                vec![],
                json!(result),
            )],
        )
    }

    fn iota_get_chain_identifier(&mut self) -> Examples {
        let result = "4c78adac".to_string();
        Examples::new(
            "iota_getChainIdentifier",
            vec![ExamplePairing::new(
                "Gets the identifier for the chain receiving the POST.",
                vec![],
                json!(result),
            )],
        )
    }

    fn iotax_get_stakes(&mut self) -> Examples {
        let principal = 200000000000;
        let owner = Address::from(ObjectId::new(self.rng.random()));
        let result = vec![
            DelegatedStake {
                validator_address: Address::from(ObjectId::new(self.rng.random())),
                staking_pool: ObjectId::new(self.rng.random()),
                stakes: vec![
                    Stake {
                        staked_iota_id: ObjectId::new(self.rng.random()),
                        stake_request_epoch: 62,
                        stake_active_epoch: 63,
                        principal,
                        status: StakeStatus::Active {
                            estimated_reward: (principal as f64 * 0.0026) as u64,
                        },
                    },
                    Stake {
                        staked_iota_id: ObjectId::new(self.rng.random()),
                        stake_request_epoch: 142,
                        stake_active_epoch: 143,
                        principal,
                        status: StakeStatus::Pending,
                    },
                ],
            },
            DelegatedStake {
                validator_address: Address::from(ObjectId::new(self.rng.random())),
                staking_pool: ObjectId::new(self.rng.random()),
                stakes: vec![Stake {
                    staked_iota_id: ObjectId::new(self.rng.random()),
                    stake_request_epoch: 244,
                    stake_active_epoch: 245,
                    principal,
                    status: StakeStatus::Unstaked,
                }],
            },
        ];

        Examples::new(
            "iotax_getStakes",
            vec![ExamplePairing::new(
                "Returns the staking information for the address the request provides.",
                vec![("owner", json!(owner))],
                json!(result),
            )],
        )
    }

    fn iotax_get_stakes_by_ids(&mut self) -> Examples {
        let principal = 200000000000;
        let stake1 = ObjectId::new(self.rng.random());
        let stake2 = ObjectId::new(self.rng.random());
        let result = DelegatedStake {
            validator_address: Address::from(ObjectId::new(self.rng.random())),
            staking_pool: ObjectId::new(self.rng.random()),
            stakes: vec![
                Stake {
                    staked_iota_id: stake1,
                    stake_request_epoch: 62,
                    stake_active_epoch: 63,
                    principal,
                    status: StakeStatus::Active {
                        estimated_reward: (principal as f64 * 0.0026) as u64,
                    },
                },
                Stake {
                    staked_iota_id: stake2,
                    stake_request_epoch: 244,
                    stake_active_epoch: 245,
                    principal,
                    status: StakeStatus::Unstaked,
                },
            ],
        };
        Examples::new(
            "iotax_getStakesByIds",
            vec![ExamplePairing::new(
                "Returns the staking information for the address the request provides.",
                vec![("staked_iota_ids", json!(vec![stake1, stake2]))],
                json!(result),
            )],
        )
    }

    fn iota_try_multi_get_past_objects(&mut self) -> Examples {
        let object_id = ObjectId::new(self.rng.random());
        let object_id2 = ObjectId::new(self.rng.random());
        let version = Version::from_u64(4);
        let version2 = Version::from_u64(12);
        let objects = vec![
            IotaGetPastObjectRequest { object_id, version },
            IotaGetPastObjectRequest {
                object_id: object_id2,
                version: version2,
            },
        ];
        let coin = GasCoin::new(object_id, 10000);
        let coin2 = GasCoin::new(object_id, 20000);
        let result = vec![
            IotaPastObjectResponse::VersionFound(IotaObjectData {
                content: Some(
                    IotaParsedData::try_from_object(
                        coin.to_move_struct(Version::from_u64(1)),
                        GasCoin::layout(),
                    )
                    .unwrap(),
                ),
                owner: Some(Owner::Address(Address::from(ObjectId::new(
                    self.rng.random(),
                )))),
                previous_transaction: Some(TransactionDigest::new(self.rng.random())),
                storage_rebate: Some(100),
                object_id,
                version: Version::from_u64(4),
                digest: ObjectDigest::new(self.rng.random()),
                object_type: Some(ObjectType::Struct(StructTag::new_gas_coin().into())),
                bcs: None,
                display: None,
            }),
            IotaPastObjectResponse::VersionFound(IotaObjectData {
                content: Some(
                    IotaParsedData::try_from_object(
                        coin2.to_move_struct(Version::from_u64(4)),
                        GasCoin::layout(),
                    )
                    .unwrap(),
                ),
                owner: Some(Owner::Address(Address::from(ObjectId::new(
                    self.rng.random(),
                )))),
                previous_transaction: Some(TransactionDigest::new(self.rng.random())),
                storage_rebate: Some(100),
                object_id: object_id2,
                version: version2,
                digest: ObjectDigest::new(self.rng.random()),
                object_type: Some(ObjectType::Struct(StructTag::new_gas_coin().into())),
                bcs: None,
                display: None,
            }),
        ];

        Examples::new(
            "iota_tryMultiGetPastObjects",
            vec![ExamplePairing::new(
                "Gets Past Object data for a vector of objects.",
                vec![
                    ("past_objects", json!(objects)),
                    ("options", json!(IotaObjectDataOptions::full_content())),
                ],
                json!(result),
            )],
        )
    }
}
