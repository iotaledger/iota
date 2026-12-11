// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

#[cfg(target_os = "windows")]
use std::os::windows::fs::FileExt;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    env,
    fmt::Write,
    fs::{self, read_dir},
    io::{self, Read, Seek, SeekFrom, Write as IoWrite},
    path::{Path, PathBuf},
    str::{self, FromStr},
    thread,
    time::Duration,
};

use expect_test::expect;
use iota::{
    PrintableResult,
    client_commands::{
        DisplayOption, DryRunResult, ExecutedTransactionOutput, GasDataArgs,
        IotaClientCommandResult, IotaClientCommands, PaymentArgs, SwitchResponse, TxProcessingArgs,
        budget_took_the_gas_coins, estimate_gas_budget,
    },
    client_ptb::ptb::{PTB, PTBCommandResult},
    iota_commands::{IotaCommand, IotaEnvConfig},
    key_identity::{KeyIdentity, get_identity_address},
};
use iota_config::IOTA_CLIENT_CONFIG;
use iota_json::IotaJsonValue;
use iota_json_rpc_types::{
    IotaExecutionStatus, IotaObjectData, IotaObjectDataFilter, IotaObjectDataOptions,
    IotaObjectResponseQuery, IotaRawData, IotaTransactionBlockDataAPI, IotaTransactionBlockEffects,
    IotaTransactionBlockEffectsAPI, ObjectChange, OwnedObjectRef,
    get_new_package_obj_from_response,
};
use iota_keys::keystore::AccountKeystore;
use iota_macros::sim_test;
use iota_move_build::{BuildConfig, IotaPackageHooks};
use iota_sdk::{IotaClient, PagedFn, wallet_context::WalletContext};
use iota_sdk_crypto::simple::SimpleKeypair;
use iota_sdk_types::{
    Address, MovePackage, ObjectId, ObjectReference, Owner, SignatureScheme, StructTag, UpgradeInfo,
};
use iota_swarm_config::genesis_config::{AccountConfig, GenesisConfig};
use iota_test_transaction_builder::batch_make_transfer_transactions;
use iota_types::{
    effects::TransactionEffectsAPI,
    gas_coin::GasCoin,
    transaction::{
        TEST_ONLY_GAS_UNIT_FOR_GENERIC, TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
        TEST_ONLY_GAS_UNIT_FOR_PUBLISH, TEST_ONLY_GAS_UNIT_FOR_SPLIT_COIN,
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER, TransactionAPI,
    },
};
use move_package::{BuildConfig as MoveBuildConfig, lock_file::schema::ManagedPackage};
use serde_json::json;
use tempfile::TempDir;
use test_cluster::{TestCluster, TestClusterBuilder};
use tokio::time::sleep;

const TEST_DATA_DIR: &str = "tests/data/";

struct TreeShakingTest {
    test_cluster: TestCluster,
    client: IotaClient,
    rgp: u64,
    gas_obj_id: ObjectId,
    temp_dir: TempDir,
}

impl TreeShakingTest {
    async fn new() -> Result<Self, anyhow::Error> {
        let mut test_cluster = TestClusterBuilder::new().build().await;
        let rgp = test_cluster.get_reference_gas_price().await;
        let address = test_cluster.get_address_0();
        let context = &mut test_cluster.wallet;
        let client = context.get_client().await?;

        let object_refs = client
            .read_api()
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
            .await?
            .data;

        let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

        // Setup temp directory with test data
        let temp_dir = tempfile::Builder::new().prefix("tree_shaking").tempdir()?;
        std::fs::create_dir_all(temp_dir.path()).unwrap();
        let tests_dir = PathBuf::from(TEST_DATA_DIR);
        let framework_pkgs = PathBuf::from("../iota-framework/packages");
        copy_dir_all(tests_dir, temp_dir.path())?;
        copy_dir_all(framework_pkgs, temp_dir.path().join("system-packages"))?;

        Ok(Self {
            test_cluster,
            client,
            rgp,
            gas_obj_id,
            temp_dir,
        })
    }

    fn package_path(&self, name: &str) -> PathBuf {
        self.temp_dir
            .path()
            .to_path_buf()
            .join("tree_shaking")
            .join(name)
    }

    async fn publish_package(
        &mut self,
        package_name: &str,
        with_unpublished_dependencies: bool,
    ) -> Result<(ObjectId, ObjectId), anyhow::Error> {
        publish_package(
            self.package_path(package_name),
            self.test_cluster.wallet_mut(),
            self.rgp,
            self.gas_obj_id,
            with_unpublished_dependencies,
        )
        .await
    }

    async fn publish_package_without_tree_shaking(&mut self, package_name: &str) -> ObjectId {
        let package_path = self.package_path(package_name);

        let obj_ref = iota_test_transaction_builder::publish_package(
            self.test_cluster.wallet_mut(),
            package_path.clone(),
        )
        .await;

        obj_ref.object_id
    }

    async fn upgrade_package(
        &mut self,
        package_name: &str,
        upgrade_capability: ObjectId,
    ) -> Result<ObjectId, anyhow::Error> {
        let mut build_config = BuildConfig::new_for_testing().config;
        build_config.lock_file = Some(self.package_path(package_name).join("Move.lock"));
        // Boxed because the tree-shaking tests chain many CLI commands in a single
        // test future, which otherwise gets close to the test thread's stack limit.
        let resp = Box::pin(
            IotaClientCommands::Upgrade {
                package_path: self.package_path(package_name),
                upgrade_capability,
                build_config,
                skip_dependency_verification: false,
                verify_deps: false,
                verify_compatibility: true,
                with_unpublished_dependencies: false,
                payment: PaymentArgs {
                    gas: vec![self.gas_obj_id],
                },
                gas_data: GasDataArgs {
                    gas_budget: Some(self.rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
                    ..Default::default()
                },
                processing: TxProcessingArgs::default(),
            }
            .execute(self.test_cluster.wallet_mut()),
        )
        .await?;

        let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        else {
            unreachable!("Invalid response");
        };
        let publish_response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");

        let IotaTransactionBlockEffects::V1(effects) = publish_response.effects.unwrap();
        assert!(effects.status.is_ok());

        let package_a_v1 = effects
            .created()
            .iter()
            .find(|refe| matches!(refe.owner, Owner::Immutable))
            .unwrap();
        Ok(package_a_v1.object_id())
    }

    async fn fetch_linkage_table(&self, pkg: ObjectId) -> BTreeMap<ObjectId, UpgradeInfo> {
        let move_pkg = fetch_move_packages(&self.client, vec![pkg]).await;
        move_pkg.first().unwrap().linkage_table().clone()
    }
}

/// Publishes a package and returns the package object id and the upgrade
/// capability object id Note that this sets the `Move.lock` file to be written
/// to the root of the package path.
async fn publish_package(
    package_path: PathBuf,
    context: &mut WalletContext,
    rgp: u64,
    gas_obj_id: ObjectId,
    with_unpublished_dependencies: bool,
) -> Result<(ObjectId, ObjectId), anyhow::Error> {
    let mut build_config = BuildConfig::new_for_testing().config;
    let move_lock_path = package_path.clone().join("Move.lock");
    build_config.lock_file = Some(move_lock_path.clone());
    // Boxed because the tree-shaking tests chain many CLI commands in a single
    // test future, which otherwise gets close to the test thread's stack limit.
    let resp = Box::pin(
        IotaClientCommands::Publish {
            package_path: package_path.clone(),
            build_config: build_config.clone(),
            skip_dependency_verification: false,
            verify_deps: false,
            with_unpublished_dependencies,
            payment: PaymentArgs {
                gas: vec![gas_obj_id],
            },
            gas_data: GasDataArgs {
                gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
                ..Default::default()
            },
            processing: TxProcessingArgs::default(),
        }
        .execute(context),
    )
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = resp
    else {
        unreachable!("Invalid response");
    };
    let publish_response =
        iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction");

    let IotaTransactionBlockEffects::V1(effects) = publish_response.effects.unwrap();

    assert!(effects.status.is_ok());
    let package_a = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Immutable))
        .unwrap();
    let cap = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Address(_)))
        .unwrap();

    Ok((package_a.reference.object_id, cap.reference.object_id))
}

// Recursively copy a directory and all its contents
fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> io::Result<()> {
    fs::create_dir_all(&dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_all(entry.path(), dst.as_ref().join(entry.file_name()))?;
        } else {
            fs::copy(entry.path(), dst.as_ref().join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Copy an in-tree Move package into a fresh `TempDir` so parallel
/// tests publishing the same package don't race on the shared on-disk
/// `build/` and `Move.lock`. The caller must keep the returned
/// `TempDir` alive (drop deletes it).
fn isolate_test_package(src_pkg: &Path) -> (TempDir, PathBuf) {
    let temp_dir = tempfile::TempDir::new().unwrap();
    let dst_pkg = temp_dir.path().join(src_pkg.file_name().unwrap());
    fs::create_dir_all(&dst_pkg).unwrap();
    fs::copy(src_pkg.join("Move.toml"), dst_pkg.join("Move.toml")).unwrap();
    copy_dir_all(src_pkg.join("sources"), dst_pkg.join("sources")).unwrap();

    // Anchor relative `local = "../..."` deps at the original package
    // dir so they still resolve from the tempdir location.
    let move_toml = dst_pkg.join("Move.toml");
    let anchor = fs::canonicalize(src_pkg).unwrap();
    let rewritten = fs::read_to_string(&move_toml).unwrap().replace(
        r#"local = ".."#,
        &format!(r#"local = "{}/.."#, anchor.display()),
    );
    fs::write(&move_toml, rewritten).unwrap();

    (temp_dir, dst_pkg)
}

/// Fetch move packages based on the provided package IDs.
pub async fn fetch_move_packages(
    client: &IotaClient,
    package_ids: Vec<ObjectId>,
) -> Vec<MovePackage> {
    let objects = client
        .read_api()
        .multi_get_object_with_options(package_ids, IotaObjectDataOptions::bcs_lossless())
        .await
        .unwrap();

    objects
        .into_iter()
        .map(|o| {
            let o = o.into_object().unwrap();
            let Some(IotaRawData::Package(p)) = o.bcs else {
                panic!("Expected package");
            };
            p.to_move_package()
        })
        .collect()
}

/// Adds the `published-at` field to the Move.toml file. Pass in the
/// `address_id` if you want to set the `addresses` field in the Move.toml file.
///
/// Note that address_id works only if there's one item in the addresses
/// section. It does not know how to handle multiple addresses / addresses from
/// deps.
fn add_ids_to_manifest(
    package_path: &Path,
    published_at_id: &ObjectId,
    address_id: Option<ObjectId>,
) -> Result<(), anyhow::Error> {
    let content = std::fs::read_to_string(package_path.join("Move.toml"))?;
    let mut toml: toml::Value = toml::from_str(&content)?;
    if let Some(tbl) = toml.get_mut("package") {
        if let Some(tbl) = tbl.as_table_mut() {
            tbl.insert(
                "published-at".to_string(),
                toml::Value::String(published_at_id.to_hex()),
            );
        }
    }

    if let (Some(address_id), Some(tbl)) = (address_id, toml.get_mut("addresses")) {
        if let Some(tbl) = tbl.as_table_mut() {
            // Get the first address item
            let first_key = tbl.keys().next().unwrap();
            tbl.insert(
                first_key.to_string(),
                toml::Value::String(address_id.to_hex()),
            );
        }
    }

    let toml_str = toml::to_string(&toml)?;
    std::fs::write(package_path.join("Move.toml"), toml_str)?;
    Ok(())
}

#[tokio::test]
async fn test_addresses_command() -> Result<(), anyhow::Error> {
    let test_cluster = TestClusterBuilder::new().build().await;
    let mut context = test_cluster.wallet;

    // Add 3 accounts
    for _ in 0..3 {
        context.config_mut().keystore_mut().add_key(
            None,
            SimpleKeypair::from(iota_sdk_crypto::ed25519::Ed25519PrivateKey::random()),
        )?;
    }

    // Print all addresses
    IotaClientCommands::Addresses {
        sort_by_alias: true,
    }
    .execute(&mut context)
    .await
    .unwrap()
    .print(true);

    Ok(())
}

#[sim_test]
async fn test_objects_command() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let alias = context
        .config()
        .keystore()
        .get_alias_by_address(&address)
        .unwrap();
    // Print objects owned by `address`
    IotaClientCommands::Objects {
        address: Some(KeyIdentity::Address(address)),
    }
    .execute(context)
    .await?
    .print(true);
    // Print objects owned by `address`, passing its alias
    IotaClientCommands::Objects {
        address: Some(KeyIdentity::Alias(alias)),
    }
    .execute(context)
    .await?
    .print(true);
    let client = context.get_client().await?;
    let _object_refs = client
        .read_api()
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

    Ok(())
}

#[sim_test]
async fn test_ptb_publish_and_complex_arg_resolution() -> Result<(), anyhow::Error> {
    // Publish the package
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Check log output contains all object ids.
    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("ptb_complex_args_test_functions");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path: package_path.clone(),
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Print it out to CLI/logs
    resp.print(true);

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = resp
    else {
        unreachable!("Invalid response");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");

    let IotaTransactionBlockEffects::V1(effects) = response.effects.unwrap();

    assert!(effects.status.is_ok());
    assert_eq!(effects.gas_object().object_id(), gas_obj_id);
    let package = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Immutable))
        .unwrap();
    let package_id_str = package.reference.object_id.to_string();

    let start_call_result = IotaClientCommands::Call {
        package: package.reference.object_id,
        module: "test_module".to_string(),
        function: "new_shared".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_GENERIC),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let shared_id_str =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = start_call_result
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            response.effects.unwrap().created().to_vec()[0]
                .reference
                .object_id
                .to_string()
        } else {
            unreachable!("Invalid response");
        };

    let complex_ptb_string = format!(
        r#"
         --assign p @{package_id_str}
         --assign s @{shared_id_str}
         # Use the shared object by immutable reference first
         --move-call "p::test_module::use_immut" s
         # Now use mutably -- we need to update the mutability of the object
         --move-call "p::test_module::use_mut" s
         # Make sure we handle different more complex pure arguments
         --move-call "p::test_module::use_ascii_string" "'foo bar baz'"
         --move-call "p::test_module::use_utf8_string" "'foo †††˚˚¬¬'"
         --gas-budget 100000000
        "#
    );

    let args = shlex::split(&complex_ptb_string).unwrap();
    iota::client_ptb::ptb::PTB {
        args: args.clone(),
        display: HashSet::new(),
    }
    .execute(context)
    .await?;

    let delete_object_ptb_string = format!(
        r#"
         --assign p @{package_id_str}
         --assign s @{shared_id_str}
         # Use the shared object by immutable reference first
         --move-call "p::test_module::use_immut" s
         --move-call "p::test_module::delete_shared_object" s
         --gas-budget 100000000
        "#
    );

    let args = shlex::split(&delete_object_ptb_string).unwrap();
    iota::client_ptb::ptb::PTB {
        args: args.clone(),
        display: HashSet::new(),
    }
    .execute(context)
    .await?;

    Ok(())
}

#[sim_test]
async fn test_ptb_publish() -> Result<(), anyhow::Error> {
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let context = &mut test_cluster.wallet;
    let mut src_pkg = PathBuf::from(TEST_DATA_DIR);
    src_pkg.push("ptb_complex_args_test_functions");
    let (_temp_dir, package_path) = isolate_test_package(&src_pkg);

    let publish_ptb_string = format!(
        r#"
         --move-call iota::tx_context::sender
         --assign sender
         --publish {}
         --assign upgrade_cap
         --transfer-objects "[upgrade_cap]" sender
        "#,
        package_path.display()
    );
    let args = shlex::split(&publish_ptb_string).unwrap();
    iota::client_ptb::ptb::PTB {
        args: args.clone(),
        display: HashSet::new(),
    }
    .execute(context)
    .await?;
    Ok(())
}

#[sim_test]
async fn test_ptb_publish_upgrade() -> Result<(), anyhow::Error> {
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let context = &mut test_cluster.wallet;
    let mut src_pkg = PathBuf::from(TEST_DATA_DIR);
    src_pkg.push("ptb_complex_args_test_functions");
    let mut src_pkg_2 = PathBuf::from(TEST_DATA_DIR);
    src_pkg_2.push("clever_errors");
    let (_temp_dir, package_path) = isolate_test_package(&src_pkg);
    let (_temp_dir_2, package_path_2) = isolate_test_package(&src_pkg_2);

    let publish_ptb_string = format!(
        r#"
        --move-call iota::tx_context::sender
        --assign sender
        --publish {}
        --assign upgrade_cap
        --publish {}
        --assign upgrade_cap_2
        --transfer-objects "[upgrade_cap, upgrade_cap_2]" sender
        "#,
        package_path.display(),
        package_path_2.display()
    );
    let args = shlex::split(&publish_ptb_string).unwrap();
    let PTBCommandResult::CommandResult(res) = iota::client_ptb::ptb::PTB {
        args: args.clone(),
        display: HashSet::new(),
    }
    .execute(context)
    .await?
    else {
        panic!("unexpected PTB result");
    };
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = *res
    else {
        panic!("unexpected PTB result");
    };
    let transaction_response =
        iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction");

    let object_changes = transaction_response.object_changes.unwrap();

    let upgrade_capabilities: Vec<ObjectId> = object_changes
        .iter()
        .filter_map(|c| {
            if let iota_json_rpc_types::ObjectChange::Created { object_type, .. } = c {
                if object_type.is_upgrade_cap() {
                    Some(c.object_id())
                } else {
                    None
                }
            } else {
                None
            }
        })
        .collect();

    let client = context.get_client().await?;
    let mut packages_with_upgrade_cap = Vec::new();
    for cap_id in upgrade_capabilities {
        let cap_object = client
            .read_api()
            .get_object_with_options(cap_id, IotaObjectDataOptions::default().with_content())
            .await?
            .into_object()
            .unwrap();

        let move_obj = cap_object.content.unwrap();
        if let iota_json_rpc_types::IotaParsedData::MoveObject(parsed) = move_obj {
            let fields_map = match parsed.fields {
                iota_json_rpc_types::IotaMoveStruct::WithFields(f) => f,
                _ => panic!("Unexpected struct type"),
            };
            let package_value = &fields_map["package"];
            let package_addr =
                Address::from_str(package_value.clone().to_json_value().as_str().unwrap()).unwrap();

            let package_object = client
                .read_api()
                .get_object_with_options(
                    package_addr.into(),
                    IotaObjectDataOptions::default().with_content(),
                )
                .await?
                .into_object()
                .unwrap();

            let is_clever_errors = if let Some(iota_json_rpc_types::IotaParsedData::Package(pkg)) =
                &package_object.content
            {
                pkg.disassembled.contains_key("clever_errors")
            } else {
                false
            };
            let pkg_path = if is_clever_errors {
                package_path_2.clone()
            } else {
                package_path.clone()
            };

            packages_with_upgrade_cap.push((pkg_path, package_addr, cap_id));
        } else {
            panic!("Expected MoveObject");
        }
    }

    // Update lock file for both packages
    let chain_identifier = context
        .get_client()
        .await?
        .read_api()
        .get_chain_identifier()
        .await?;
    let env_alias = context.active_env()?.alias().clone();
    for (pkg_path, package_id, _) in &packages_with_upgrade_cap {
        let mut build_config = BuildConfig::new_for_testing().config;
        build_config.lock_file = Some(pkg_path.join("Move.lock"));
        iota_package_management::update_lock_file_with_package_id(
            chain_identifier.clone(),
            &env_alias,
            iota_package_management::LockCommand::Publish,
            build_config.install_dir,
            build_config.lock_file,
            (*package_id).into(),
            1,
        )?;
    }

    let publish_ptb_string = format!(
        r#"
        --move-call iota::tx_context::sender
        --assign sender
        --upgrade {} @{}
        --upgrade {} @{}
        "#,
        packages_with_upgrade_cap[0].0.display(),
        packages_with_upgrade_cap[0].2,
        packages_with_upgrade_cap[1].0.display(),
        packages_with_upgrade_cap[1].2,
    );
    let args = shlex::split(&publish_ptb_string).unwrap();
    iota::client_ptb::ptb::PTB {
        args: args.clone(),
        display: HashSet::new(),
    }
    .execute(context)
    .await?;

    Ok(())
}

/// Publish a Move package and update the lock file, returning the upgrade cap
/// ID. Shared setup for upgrade tests.
async fn publish_package_for_upgrade(
    context: &mut WalletContext,
    package_path: &Path,
) -> Result<ObjectId, anyhow::Error> {
    let publish_ptb_string = format!(
        r#"
        --move-call iota::tx_context::sender
        --assign sender
        --publish {}
        --assign upgrade_cap
        --transfer-objects "[upgrade_cap]" sender
        "#,
        package_path.display()
    );
    let args = shlex::split(&publish_ptb_string).unwrap();
    let PTBCommandResult::CommandResult(res) = iota::client_ptb::ptb::PTB {
        args,
        display: HashSet::new(),
    }
    .execute(context)
    .await?
    else {
        panic!("unexpected PTB result");
    };
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = *res
    else {
        panic!("unexpected PTB result");
    };
    let transaction_response =
        iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction");

    let object_changes = transaction_response.object_changes.unwrap();
    let upgrade_cap_id = object_changes
        .iter()
        .find_map(|c| {
            if let iota_json_rpc_types::ObjectChange::Created { object_type, .. } = c {
                if object_type.is_upgrade_cap() {
                    Some(c.object_id())
                } else {
                    None
                }
            } else {
                None
            }
        })
        .expect("should find upgrade cap");

    // Get the package address from the upgrade cap
    let client = context.get_client().await?;
    let cap_object = client
        .read_api()
        .get_object_with_options(
            upgrade_cap_id,
            IotaObjectDataOptions::default().with_content(),
        )
        .await?
        .into_object()
        .unwrap();
    let move_obj = cap_object.content.unwrap();
    let package_addr = if let iota_json_rpc_types::IotaParsedData::MoveObject(parsed) = move_obj {
        let fields_map = match parsed.fields {
            iota_json_rpc_types::IotaMoveStruct::WithFields(f) => f,
            _ => panic!("Unexpected struct type"),
        };
        let package_value = &fields_map["package"];
        package_value
            .clone()
            .to_json_value()
            .as_str()
            .unwrap()
            .parse::<Address>()
            .unwrap()
    } else {
        panic!("Expected MoveObject");
    };

    // Update lock file
    let mut build_config = BuildConfig::new_for_testing().config;
    build_config.lock_file = Some(package_path.join("Move.lock"));
    let chain_identifier = context
        .get_client()
        .await?
        .read_api()
        .get_chain_identifier()
        .await?;
    let env_alias = context.active_env()?.alias().clone();
    iota_package_management::update_lock_file_with_package_id(
        chain_identifier,
        &env_alias,
        iota_package_management::LockCommand::Publish,
        build_config.install_dir,
        build_config.lock_file,
        package_addr.into(),
        1,
    )?;

    Ok(upgrade_cap_id)
}

/// Test the 3-step upgrade flow using --compile-upgrade + --execute-upgrade
/// combined with standard --move-call for authorize and commit.
#[sim_test]
async fn test_ptb_compile_upgrade_execute() -> Result<(), anyhow::Error> {
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let context = &mut test_cluster.wallet;
    let mut src_pkg = PathBuf::from(TEST_DATA_DIR);
    src_pkg.push("ptb_complex_args_test_functions");
    let (_temp_dir, package_path) = isolate_test_package(&src_pkg);

    let upgrade_cap_id = publish_package_for_upgrade(context, &package_path).await?;

    // Upgrade using --compile-upgrade + --execute-upgrade
    // This demonstrates the 3-step upgrade flow:
    //   1. --compile-upgrade: compile and get the package digest
    //   2. --move-call authorize_upgrade: authorize with standard function
    //   3. --execute-upgrade: execute the system upgrade
    //   4. --move-call commit_upgrade: finalize the upgrade
    let package_display = package_path.display();
    let upgrade_ptb_string = format!(
        r#"
        --compile-upgrade {package_display} @{upgrade_cap_id}
        --assign package_digest
        --move-call iota::package::authorize_upgrade @{upgrade_cap_id} 0u8 package_digest
        --assign ticket
        --execute-upgrade ticket
        --assign receipt
        --move-call iota::package::commit_upgrade @{upgrade_cap_id} receipt
        "#
    );
    let args = shlex::split(&upgrade_ptb_string).unwrap();
    iota::client_ptb::ptb::PTB {
        args,
        display: HashSet::new(),
    }
    .execute(context)
    .await?;

    Ok(())
}

/// Test that the original --upgrade command still works (backward
/// compatibility) alongside the new --compile-upgrade/--execute-upgrade
/// commands.
#[sim_test]
async fn test_ptb_upgrade_backward_compat() -> Result<(), anyhow::Error> {
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let context = &mut test_cluster.wallet;
    let mut src_pkg = PathBuf::from(TEST_DATA_DIR);
    src_pkg.push("clever_errors");
    let (_temp_dir, package_path) = isolate_test_package(&src_pkg);

    let upgrade_cap_id = publish_package_for_upgrade(context, &package_path).await?;

    // Upgrade using the original --upgrade command (backward compat)
    let package_display = package_path.display();
    let upgrade_ptb_string = format!(
        r#"
        --upgrade {package_display} @{upgrade_cap_id}
        "#
    );
    let args = shlex::split(&upgrade_ptb_string).unwrap();
    iota::client_ptb::ptb::PTB {
        args,
        display: HashSet::new(),
    }
    .execute(context)
    .await?;

    Ok(())
}

/// Test that misuses of the `--compile-upgrade` / `--execute-upgrade` pair
/// are rejected:
///   1. `--execute-upgrade` with no preceding `--compile-upgrade`.
///   2. Two `--compile-upgrade`s in a row without an intervening `--execute-upgrade`.
///   3. A trailing `--compile-upgrade` that is never consumed by an `--execute-upgrade`.
#[sim_test]
async fn test_ptb_compile_execute_upgrade_errors() -> Result<(), anyhow::Error> {
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let context = &mut test_cluster.wallet;
    let mut src_pkg = PathBuf::from(TEST_DATA_DIR);
    src_pkg.push("ptb_complex_args_test_functions");
    let (_temp_dir, package_path) = isolate_test_package(&src_pkg);

    let upgrade_cap_id = publish_package_for_upgrade(context, &package_path).await?;
    let package_display = package_path.display();

    // 1. `--execute-upgrade` with no preceding `--compile-upgrade`.
    let ptb = format!("--execute-upgrade @{upgrade_cap_id}");
    let result = iota::client_ptb::ptb::PTB {
        args: shlex::split(&ptb).unwrap(),
        display: HashSet::new(),
    }
    .execute(context)
    .await;
    assert!(result.is_err(), "bare --execute-upgrade should be rejected");

    // 2. Two `--compile-upgrade`s in a row without an intervening `--execute-upgrade`.
    let ptb = format!(
        r#"
        --compile-upgrade {package_display} @{upgrade_cap_id}
        --compile-upgrade {package_display} @{upgrade_cap_id}
        "#
    );
    let result = iota::client_ptb::ptb::PTB {
        args: shlex::split(&ptb).unwrap(),
        display: HashSet::new(),
    }
    .execute(context)
    .await;
    assert!(
        result.is_err(),
        "two --compile-upgrade in a row should be rejected"
    );

    // 3. A trailing `--compile-upgrade` that is never consumed.
    let ptb = format!("--compile-upgrade {package_display} @{upgrade_cap_id}");
    let result = iota::client_ptb::ptb::PTB {
        args: shlex::split(&ptb).unwrap(),
        display: HashSet::new(),
    }
    .execute(context)
    .await;
    assert!(
        result.is_err(),
        "unconsumed --compile-upgrade should be rejected"
    );

    Ok(())
}

#[sim_test]
async fn test_custom_genesis() -> Result<(), anyhow::Error> {
    // Create and save genesis config file
    // Create 4 authorities, 1 account with 1 gas object with custom id

    let mut config = GenesisConfig::for_local_testing();
    config.accounts.clear();
    config.accounts.push(AccountConfig {
        address: None,
        gas_amounts: vec![500],
    });
    let mut cluster = TestClusterBuilder::new()
        .set_genesis_config(config)
        .build()
        .await;
    let address = cluster.get_address_0();
    let context = cluster.wallet_mut();

    assert_eq!(1, context.config().keystore().addresses().len());

    // Print objects owned by `address`
    IotaClientCommands::Objects {
        address: Some(KeyIdentity::Address(address)),
    }
    .execute(context)
    .await?
    .print(true);

    Ok(())
}

#[sim_test]
async fn test_object_info_get_command() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;

    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;

    let object_refs = client
        .read_api()
        .get_owned_objects(
            address,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::new(),
            )),
            None,
            None,
        )
        .await?
        .data;

    // Check log output contains all object ids.
    let object_id = object_refs.first().unwrap().object().unwrap().object_id;

    IotaClientCommands::Object {
        id: object_id,
        bcs: false,
    }
    .execute(context)
    .await?
    .print(true);

    IotaClientCommands::Object {
        id: object_id,
        bcs: true,
    }
    .execute(context)
    .await?
    .print(true);

    // A package fetched with `--bcs` must reproduce its raw Move package (module
    // map and tables) rather than drop to a null `bcs`.
    let package_result = IotaClientCommands::Object {
        id: ObjectId::STD,
        bcs: true,
    }
    .execute(context)
    .await?;
    let IotaClientCommandResult::RawObject(package_object) = package_result else {
        panic!("expected a RawObject result for a package fetched with --bcs");
    };
    let data = iota::object_response::raw_object_data_for_json(&package_object);
    let Some(IotaRawData::Package(raw_package)) = data.bcs else {
        panic!("package --bcs must serialize as IotaRawData::Package");
    };
    assert!(
        !raw_package.module_map.is_empty(),
        "a package's raw --bcs data must include its modules"
    );

    Ok(())
}

#[sim_test]
async fn test_gas_command() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let alias = context
        .config()
        .keystore()
        .get_alias_by_address(&address)
        .unwrap();

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
        .get_owned_objects(
            address,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::full_content(),
            )),
            None,
            None,
        )
        .await?;

    let object_id = object_refs
        .data
        .first()
        .unwrap()
        .object()
        .unwrap()
        .object_id;
    let object_to_send = object_refs.data.get(1).unwrap().object().unwrap().object_id;

    IotaClientCommands::Gas {
        address: Some(KeyIdentity::Address(address)),
    }
    .execute(context)
    .await?
    .print(true);

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Send an object
    IotaClientCommands::Transfer {
        to: KeyIdentity::Address(Address::random()),
        object_id: object_to_send,
        payment: PaymentArgs {
            gas: vec![object_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Fetch gas again, and use the alias instead of the address
    IotaClientCommands::Gas {
        address: Some(KeyIdentity::Alias(alias)),
    }
    .execute(context)
    .await?
    .print(true);

    Ok(())
}

#[sim_test]
async fn test_move_call_args_linter_command() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address1 = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let address2 = Address::random();

    let client = context.get_client().await?;
    // publish the object basics package
    let object_refs = client
        .read_api()
        .get_owned_objects(
            address1,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::full_content(),
            )),
            None,
            None,
        )
        .await?
        .data;
    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("move_call_args_linter");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let package = if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = resp
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert!(
            response.status_ok().unwrap(),
            "Command failed: {response:?}"
        );
        assert_eq!(
            response.effects.as_ref().unwrap().gas_object().object_id(),
            gas_obj_id
        );
        response
            .effects
            .unwrap()
            .created()
            .iter()
            .find(
                |OwnedObjectRef {
                     owner,
                     reference: _,
                 }| matches!(owner, Owner::Immutable),
            )
            .unwrap()
            .reference
            .object_id
    } else {
        unreachable!("Invalid response");
    };

    // Print objects owned by `address1`
    IotaClientCommands::Objects {
        address: Some(KeyIdentity::Address(address1)),
    }
    .execute(context)
    .await?
    .print(true);
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
        .get_owned_objects(
            address1,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::new()
                    .with_type()
                    .with_owner()
                    .with_previous_transaction(),
            )),
            None,
            None,
        )
        .await?
        .data;

    // Create an object for address1 using Move call

    // Certain prep work
    // Get a gas object
    let coins: Vec<_> = object_refs
        .iter()
        .filter(|object_ref| object_ref.object().unwrap().is_gas_coin())
        .collect();
    let gas = coins.first().unwrap().object()?.object_id;
    let obj = coins.get(1).unwrap().object()?.object_id;

    // Create the args
    let args = vec![
        IotaJsonValue::new(json!("123"))?,
        IotaJsonValue::new(json!(address1))?,
    ];

    // Test case with no gas specified
    let resp = IotaClientCommands::Call {
        package,
        module: "object_basics".to_string(),
        function: "create".to_string(),
        type_args: vec![],
        args,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;
    resp.print(true);

    // Get the created object
    let created_obj: ObjectId =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let resp =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            resp.effects
                .unwrap()
                .created()
                .first()
                .unwrap()
                .reference
                .object_id
        } else {
            panic!();
        };

    // Try a bad argument: decimal
    let args_json = json!([0.3f32, address1]);
    assert!(IotaJsonValue::new(args_json.as_array().unwrap().first().unwrap().clone()).is_err());

    // Try a bad argument: too few args
    let args_json = json!([300usize]);
    let mut args = vec![];
    for a in args_json.as_array().unwrap() {
        args.push(IotaJsonValue::new(a.clone()).unwrap());
    }

    let resp = IotaClientCommands::Call {
        package,
        module: "object_basics".to_string(),
        function: "create".to_string(),
        type_args: vec![],
        args: args.to_vec(),
        payment: PaymentArgs { gas: vec![gas] },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    assert!(resp.is_err());

    let err_string = format!("{} ", resp.err().unwrap());
    assert!(err_string.contains("Expected 2 args, found 1"));

    // Try a transfer
    // This should fail due to mismatch of object being sent
    let args = [
        IotaJsonValue::new(json!(obj))?,
        IotaJsonValue::new(json!(address2))?,
    ];

    let resp = IotaClientCommands::Call {
        package,
        module: "object_basics".to_string(),
        function: "transfer".to_string(),
        type_args: vec![],
        args: args.to_vec(),
        payment: PaymentArgs { gas: vec![gas] },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    assert!(resp.is_err());

    // Try a transfer with explicitly set gas price.
    // It should fail due to that gas price is below RGP.
    let args = [
        IotaJsonValue::new(json!(created_obj))?,
        IotaJsonValue::new(json!(address2))?,
    ];

    let resp = IotaClientCommands::Call {
        package,
        module: "object_basics".to_string(),
        function: "transfer".to_string(),
        type_args: vec![],
        args: args.to_vec(),
        payment: PaymentArgs { gas: vec![gas] },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS),
            gas_price: Some(1),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    assert!(resp.is_err());
    let err_string = format!("{} ", resp.err().unwrap());
    assert!(err_string.contains("Gas price 1 under reference gas price"));

    // FIXME: uncomment once we figure out what is going on with
    // `resolve_and_type_check` let err_string = format!("{} ",
    // resp.err().unwrap()); let framework_addr =
    // IOTA_FRAMEWORK_ADDRESS.to_hex_literal(); let package_addr =
    // package.to_hex_literal(); assert!(err_string.contains(&format!("Expected
    // argument of type {package_addr}::object_basics::Object, but found type
    // {framework_addr}::coin::Coin<{framework_addr}::iota::IOTA>")));

    // Try a proper transfer
    let args = [
        IotaJsonValue::new(json!(created_obj))?,
        IotaJsonValue::new(json!(address2))?,
    ];

    IotaClientCommands::Call {
        package,
        module: "object_basics".to_string(),
        function: "transfer".to_string(),
        type_args: vec![],
        args: args.to_vec(),
        payment: PaymentArgs { gas: vec![gas] },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Try a call with customized gas price.
    let args = vec![
        IotaJsonValue::new(json!("123"))?,
        IotaJsonValue::new(json!(address1))?,
    ];

    let result = IotaClientCommands::Call {
        package,
        module: "object_basics".to_string(),
        function: "create".to_string(),
        type_args: vec![],
        args,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS),
            gas_price: Some(12345),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = result
    {
        let txn_response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert_eq!(
            txn_response.transaction.unwrap().data.gas_data().price,
            12345
        );
    } else {
        panic!("Command failed with unexpected result.")
    };

    Ok(())
}

#[sim_test]
async fn test_package_publish_command() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Check log output contains all object ids.
    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("dummy_modules_publish");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Print it out to CLI/logs
    resp.print(true);

    let obj_ids = if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = resp
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert_eq!(
            response.effects.as_ref().unwrap().gas_object().object_id(),
            gas_obj_id
        );
        response
            .effects
            .as_ref()
            .unwrap()
            .created()
            .iter()
            .map(|refe| refe.reference.object_id)
            .collect::<Vec<_>>()
    } else {
        unreachable!("Invalid response");
    };

    // Check the objects
    for obj_id in obj_ids {
        get_parsed_object_assert_existence(obj_id, context).await;
    }

    Ok(())
}

#[sim_test]
async fn test_package_management_on_publish_command() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Check log output contains all object ids.
    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("dummy_modules_publish");
    let build_config = BuildConfig::new_for_testing().config;
    // Publish the package
    let resp = IotaClientCommands::Publish {
        package_path,
        build_config: build_config.clone(),
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Get Package ID and version
    let ObjectReference {
        object_id: expect_original_id,
        version: expect_version,
        ..
    } = if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = resp
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert_eq!(
            response.effects.as_ref().unwrap().gas_object().object_id(),
            gas_obj_id
        );
        get_new_package_obj_from_response(&response)
            .ok_or_else(|| anyhow::anyhow!("No package object response"))?
    } else {
        unreachable!("Invalid response");
    };

    // Get lock file that recorded Package ID and version
    let lock_file = build_config.lock_file.expect("Lock file for testing");
    let mut lock_file = std::fs::File::open(lock_file).unwrap();
    let envs = ManagedPackage::read(&mut lock_file).unwrap();
    let localnet = envs.get("localnet").unwrap();
    assert_eq!(
        expect_original_id.to_string(),
        localnet.original_published_id,
    );
    assert_eq!(expect_original_id.to_string(), localnet.latest_published_id);
    assert_eq!(expect_version, localnet.version.parse::<u64>().unwrap(),);
    Ok(())
}

#[sim_test]
async fn test_delete_shared_object() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("sod");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let owned_obj_ids =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            assert_eq!(
                response.effects.as_ref().unwrap().gas_object().object_id(),
                gas_obj_id
            );
            let x = response.effects.unwrap();
            x.created().to_vec()
        } else {
            unreachable!("Invalid response");
        };

    // Check the objects
    for OwnedObjectRef { reference, .. } in &owned_obj_ids {
        get_parsed_object_assert_existence(reference.object_id, context).await;
    }

    let package_id = owned_obj_ids
        .into_iter()
        .find(|OwnedObjectRef { owner, .. }| owner == &Owner::Immutable)
        .expect("Must find published package ID")
        .reference;

    // Start and then receive the object
    let start_call_result = IotaClientCommands::Call {
        package: package_id.object_id,
        module: "sod".to_string(),
        function: "start".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let shared_id =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = start_call_result
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            response.effects.unwrap().created().to_vec()[0]
                .reference
                .object_id
        } else {
            unreachable!("Invalid response");
        };

    let delete_result = IotaClientCommands::Call {
        package: package_id.object_id,
        module: "sod".to_string(),
        function: "delete".to_string(),
        type_args: vec![],
        args: vec![IotaJsonValue::from_str(&shared_id.to_string()).unwrap()],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = delete_result
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert!(response.effects.unwrap().into_status().is_ok());
    } else {
        unreachable!("Invalid response");
    };

    Ok(())
}

#[sim_test]
async fn test_receive_argument() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("tto");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let owned_obj_ids =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            assert_eq!(
                response.effects.as_ref().unwrap().gas_object().object_id(),
                gas_obj_id
            );
            let x = response.effects.unwrap();
            x.created().to_vec()
        } else {
            unreachable!("Invalid response");
        };

    // Check the objects
    for OwnedObjectRef { reference, .. } in &owned_obj_ids {
        get_parsed_object_assert_existence(reference.object_id, context).await;
    }

    let package_id = owned_obj_ids
        .into_iter()
        .find(|OwnedObjectRef { owner, .. }| owner == &Owner::Immutable)
        .expect("Must find published package ID")
        .reference;

    // Start and then receive the object
    let start_call_result = IotaClientCommands::Call {
        package: package_id.object_id,
        module: "tto".to_string(),
        function: "start".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let (parent, child) =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = start_call_result
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            let created = response.effects.unwrap().created().to_vec();
            let owners: BTreeSet<ObjectId> = created
                .iter()
                .flat_map(|refe| refe.owner.as_opt_address().copied().map(|x| x.into()))
                .collect();
            let child = created
                .iter()
                .find(|refe| !owners.contains(&refe.reference.object_id))
                .unwrap();
            let parent = created
                .iter()
                .find(|refe| owners.contains(&refe.reference.object_id))
                .unwrap();
            (parent.reference, child.reference)
        } else {
            unreachable!("Invalid response");
        };

    let receive_result = IotaClientCommands::Call {
        package: package_id.object_id,
        module: "tto".to_string(),
        function: "receiver".to_string(),
        type_args: vec![],
        args: vec![
            IotaJsonValue::from_str(&parent.object_id.to_string()).unwrap(),
            IotaJsonValue::from_str(&child.object_id.to_string()).unwrap(),
        ],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = receive_result
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert!(response.effects.unwrap().into_status().is_ok());
    } else {
        unreachable!("Invalid response");
    };

    Ok(())
}

#[sim_test]
async fn test_receive_argument_by_immut_ref() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("tto");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let owned_obj_ids =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            assert_eq!(
                response.effects.as_ref().unwrap().gas_object().object_id(),
                gas_obj_id
            );
            let x = response.effects.unwrap();
            x.created().to_vec()
        } else {
            unreachable!("Invalid response");
        };

    // Check the objects
    for OwnedObjectRef { reference, .. } in &owned_obj_ids {
        get_parsed_object_assert_existence(reference.object_id, context).await;
    }

    let package_id = owned_obj_ids
        .into_iter()
        .find(|OwnedObjectRef { owner, .. }| owner == &Owner::Immutable)
        .expect("Must find published package ID")
        .reference;

    // Start and then receive the object
    let start_call_result = IotaClientCommands::Call {
        package: package_id.object_id,
        module: "tto".to_string(),
        function: "start".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let (parent, child) =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = start_call_result
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            let created = response.effects.unwrap().created().to_vec();
            let owners: BTreeSet<ObjectId> = created
                .iter()
                .flat_map(|refe| refe.owner.as_opt_address().copied().map(|x| x.into()))
                .collect();
            let child = created
                .iter()
                .find(|refe| !owners.contains(&refe.reference.object_id))
                .unwrap();
            let parent = created
                .iter()
                .find(|refe| owners.contains(&refe.reference.object_id))
                .unwrap();
            (parent.reference, child.reference)
        } else {
            unreachable!("Invalid response");
        };

    let receive_result = IotaClientCommands::Call {
        package: package_id.object_id,
        module: "tto".to_string(),
        function: "invalid_call_immut_ref".to_string(),
        type_args: vec![],
        args: vec![
            IotaJsonValue::from_str(&parent.object_id.to_string()).unwrap(),
            IotaJsonValue::from_str(&child.object_id.to_string()).unwrap(),
        ],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = receive_result
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert!(response.effects.unwrap().into_status().is_ok());
    } else {
        unreachable!("Invalid response");
    };

    Ok(())
}

#[sim_test]
async fn test_receive_argument_by_mut_ref() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("tto");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        with_unpublished_dependencies: false,
        verify_deps: true,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let owned_obj_ids =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            assert_eq!(
                response.effects.as_ref().unwrap().gas_object().object_id(),
                gas_obj_id
            );
            let x = response.effects.unwrap();
            x.created().to_vec()
        } else {
            unreachable!("Invalid response");
        };

    // Check the objects
    for OwnedObjectRef { reference, .. } in &owned_obj_ids {
        get_parsed_object_assert_existence(reference.object_id, context).await;
    }

    let package_id = owned_obj_ids
        .into_iter()
        .find(|OwnedObjectRef { owner, .. }| owner == &Owner::Immutable)
        .expect("Must find published package ID")
        .reference;

    // Start and then receive the object
    let start_call_result = IotaClientCommands::Call {
        package: package_id.object_id,
        module: "tto".to_string(),
        function: "start".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let (parent, child) =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = start_call_result
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            let created = response.effects.unwrap().created().to_vec();
            let owners: BTreeSet<ObjectId> = created
                .iter()
                .flat_map(|refe| refe.owner.as_opt_address().copied().map(|x| x.into()))
                .collect();
            let child = created
                .iter()
                .find(|refe| !owners.contains(&refe.reference.object_id))
                .unwrap();
            let parent = created
                .iter()
                .find(|refe| owners.contains(&refe.reference.object_id))
                .unwrap();
            (parent.reference, child.reference)
        } else {
            unreachable!("Invalid response");
        };

    let receive_result = IotaClientCommands::Call {
        package: package_id.object_id,
        module: "tto".to_string(),
        function: "invalid_call_mut_ref".to_string(),
        type_args: vec![],
        args: vec![
            IotaJsonValue::from_str(&parent.object_id.to_string()).unwrap(),
            IotaJsonValue::from_str(&child.object_id.to_string()).unwrap(),
        ],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = receive_result
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert!(response.effects.unwrap().into_status().is_ok());
    } else {
        unreachable!("Invalid response");
    };

    Ok(())
}

#[sim_test]
async fn test_package_publish_command_with_unpublished_dependency_succeeds()
-> Result<(), anyhow::Error> {
    let with_unpublished_dependencies = true; // Value under test, results in successful response.

    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object()?.object_id;

    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("module_publish_with_unpublished_dependency");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: false,
        with_unpublished_dependencies,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs::default(),
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Print it out to CLI/logs
    resp.print(true);

    let obj_ids = if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = resp
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert_eq!(
            response.effects.as_ref().unwrap().gas_object().object_id(),
            gas_obj_id
        );
        response
            .effects
            .as_ref()
            .unwrap()
            .created()
            .iter()
            .map(|refe| refe.reference.object_id)
            .collect::<Vec<_>>()
    } else {
        unreachable!("Invalid response");
    };

    // Check the objects
    for obj_id in obj_ids {
        get_parsed_object_assert_existence(obj_id, context).await;
    }

    Ok(())
}

#[sim_test]
async fn test_package_publish_command_with_unpublished_dependency_fails()
-> Result<(), anyhow::Error> {
    let with_unpublished_dependencies = false; // Value under test, results in error response.

    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("module_publish_with_unpublished_dependency");
    let build_config = BuildConfig::new_for_testing().config;
    let result = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    let expect = expect![[r#"
        Err(
            ModulePublishFailure {
                error: "Package dependency \"Unpublished\" does not specify a published address (the Move.toml manifest for \"Unpublished\" does not contain a 'published-at' field, nor is there a 'published-id' in the Move.lock). You can use `iota move manage-package` to record the on-chain address for \"Unpublished\".\nIf this is intentional, you may use the --with-unpublished-dependencies flag to continue publishing these dependencies as part of your package (they won't be linked against existing packages on-chain).",
            },
        )
    "#]];
    expect.assert_debug_eq(&result);
    Ok(())
}

#[sim_test]
async fn test_package_publish_command_non_zero_unpublished_dep_fails() -> Result<(), anyhow::Error>
{
    let with_unpublished_dependencies = true; // Value under test, incompatible with dependencies that specify non-zero
    // address.

    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
        .get_owned_objects(address, None, None, None)
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("module_publish_with_unpublished_dependency_with_non_zero_address");
    let build_config = BuildConfig::new_for_testing().config;
    let result = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    let expect = expect![[r#"
        Err(
            ModulePublishFailure {
                error: "The following modules in package dependencies set a non-zero self-address:\n - 0000000000000000000000000000000000000000000000000000000000000bad::non_zero in dependency UnpublishedNonZeroAddress\nIf these packages really are unpublished, their self-addresses should be set to \"0x0\" in the [addresses] section of the manifest when publishing. If they are already published, ensure they specify the address in the `published-at` of their Move.toml manifest.",
            },
        )
    "#]];
    expect.assert_debug_eq(&result);
    Ok(())
}

#[sim_test]
async fn test_package_publish_command_failure_invalid() -> Result<(), anyhow::Error> {
    let with_unpublished_dependencies = true; // Invalid packages should fail to publish, even if we allow unpublished
    // dependencies.

    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("module_publish_failure_invalid");
    let build_config = BuildConfig::new_for_testing().config;
    let result = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    let expect = expect![[r#"
        Err(
            ModulePublishFailure {
                error: "Package dependency \"Invalid\" does not specify a valid published address: could not parse value \"mystery\" for 'published-at' field in Move.toml or 'published-id' in Move.lock file.",
            },
        )
    "#]];
    expect.assert_debug_eq(&result);
    Ok(())
}

#[sim_test]
async fn test_package_publish_nonexistent_dependency() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
        .get_owned_objects(address, None, None, None)
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("module_publish_with_nonexistent_dependency");
    let build_config = BuildConfig::new_for_testing().config;
    let result = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("Failed to fetch package Nonexistent"),
        "{}",
        err
    );
    Ok(())
}

#[sim_test]
async fn test_package_publish_test_flag() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
        .get_owned_objects(address, None, None, None)
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("module_publish_with_nonexistent_dependency");
    let mut build_config: MoveBuildConfig = BuildConfig::new_for_testing().config;
    // this would have been the result of calling `iota client publish --test`
    build_config.test_mode = true;

    let result = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    let expect = expect![[r#"
        Err(
            ModulePublishFailure {
                error: "The `publish` subcommand should not be used with the `--test` flag\n\nCode in published packages must not depend on test code.\nIn order to fix this and publish the package without `--test`, remove any non-test dependencies on test-only code.\nYou can ensure all test-only dependencies have been removed by compiling the package normally with `iota move build`.",
            },
        )
    "#]];
    expect.assert_debug_eq(&result);
    Ok(())
}

#[sim_test]
async fn test_package_publish_empty() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new().build().await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Check log output contains all object ids.
    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("empty");
    let build_config = BuildConfig::new_for_testing().config;
    let result = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    // should return error
    let expect = expect![[r#"
        Err(
            ModulePublishFailure {
                error: "No modules found in the package",
            },
        )
    "#]];

    expect.assert_debug_eq(&result);
    Ok(())
}

#[sim_test]
async fn test_package_upgrade_command() -> Result<(), anyhow::Error> {
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Check log output contains all object ids.
    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("dummy_modules_upgrade");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path: package_path.clone(),
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Print it out to CLI/logs
    resp.print(true);

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = resp
    else {
        unreachable!("Invalid response");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");

    let IotaTransactionBlockEffects::V1(effects) = response.effects.unwrap();

    assert!(effects.status.is_ok());
    assert_eq!(effects.gas_object().object_id(), gas_obj_id);
    let package = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Immutable))
        .unwrap();

    let cap = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Address(_)))
        .unwrap();

    // Hacky for now: we need to add the correct `published-at` field to the Move
    // toml file. In the future once we have automated address management
    // replace this logic!
    let tmp_dir = iota_common::tempdir();
    fs_extra::dir::copy(
        &package_path,
        tmp_dir.path(),
        &fs_extra::dir::CopyOptions::default(),
    )
    .unwrap();
    let mut upgrade_pkg_path = tmp_dir.path().to_path_buf();
    upgrade_pkg_path.extend(["dummy_modules_upgrade", "Move.toml"]);
    let mut move_toml = std::fs::File::options()
        .read(true)
        .write(true)
        .open(&upgrade_pkg_path)
        .unwrap();
    upgrade_pkg_path.pop();

    let mut buf = String::new();
    move_toml.read_to_string(&mut buf).unwrap();

    // Add a `published-at = "0x<package_object_id>"` to the Move manifest.
    let mut lines: Vec<String> = buf.split('\n').map(|x| x.to_string()).collect();
    let idx = lines.iter().position(|s| s == "[package]").unwrap();
    lines.insert(
        idx + 1,
        format!(
            "published-at = \"{}\"",
            package.reference.object_id.to_hex()
        ),
    );
    let new = lines.join("\n");

    move_toml.seek(SeekFrom::Start(0))?;
    move_toml.set_len(0)?; // Truncate the file
    move_toml.write_all(new.as_bytes())?;

    // Now run the upgrade
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Upgrade {
        package_path: upgrade_pkg_path,
        upgrade_capability: cap.reference.object_id,
        build_config,
        verify_compatibility: true,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    resp.print(true);

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = resp
    else {
        unreachable!("Invalid response");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    let IotaTransactionBlockEffects::V1(effects) = response.effects.unwrap();

    assert!(effects.status.is_ok());
    assert_eq!(effects.gas_object().object_id(), gas_obj_id);

    let obj_ids = effects
        .created()
        .iter()
        .map(|refe| refe.reference.object_id)
        .collect::<Vec<_>>();

    // Check the objects
    for obj_id in obj_ids {
        get_parsed_object_assert_existence(obj_id, context).await;
    }

    Ok(())
}

#[sim_test]
async fn test_package_management_on_upgrade_command() -> Result<(), anyhow::Error> {
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Check log output contains all object ids.
    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("dummy_modules_upgrade");
    let mut build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path: package_path.clone(),
        build_config: build_config.clone(),
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = resp
    else {
        unreachable!("Invalid response");
    };
    let publish_response =
        iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction");

    let IotaTransactionBlockEffects::V1(effects) = publish_response.clone().effects.unwrap();

    assert!(effects.status.is_ok());
    assert_eq!(effects.gas_object().object_id(), gas_obj_id);
    let cap = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Address(_)))
        .unwrap();

    // We will upgrade the package in a `tmp_dir` using the `Move.lock` resulting
    // from publish, so as not to clobber anything.
    // The `Move.lock` needs to point to the root directory of the
    // package-to-be-upgraded. The core implementation does not use support an
    // arbitrary `lock_file` path specified in `BuildConfig` when the
    // `Move.lock` file is an input for upgrades, so we change the `BuildConfig`
    // `lock_file` to point to the root directory of package-to-be-upgraded.
    let tmp_dir = iota_common::tempdir();
    fs_extra::dir::copy(
        &package_path,
        tmp_dir.path(),
        &fs_extra::dir::CopyOptions::default(),
    )
    .unwrap();
    let mut upgrade_pkg_path = tmp_dir.path().to_path_buf();
    upgrade_pkg_path.extend(["dummy_modules_upgrade", "Move.toml"]);
    upgrade_pkg_path.pop();
    // Place the `Move.lock` after publishing in the tmp dir for upgrading.
    let published_lock_file_path = build_config.lock_file.clone().unwrap();
    let mut upgrade_lock_file_path = upgrade_pkg_path.clone();
    upgrade_lock_file_path.push("Move.lock");
    std::fs::copy(
        published_lock_file_path.clone(),
        upgrade_lock_file_path.clone(),
    )?;
    // Point the `BuildConfig` lock_file to the package root.
    build_config.lock_file = Some(upgrade_pkg_path.join("Move.lock"));

    // Now run the upgrade
    let upgrade_response = IotaClientCommands::Upgrade {
        package_path: upgrade_pkg_path,
        upgrade_capability: cap.reference.object_id,
        build_config: build_config.clone(),
        verify_compatibility: true,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Get Original Package ID and version
    let expect_original_id = get_new_package_obj_from_response(&publish_response)
        .ok_or_else(|| anyhow::anyhow!("No package object response"))?
        .object_id;

    // Get Upgraded Package ID and version
    let ObjectReference {
        object_id: expect_upgrade_latest_id,
        version: expect_upgrade_version,
        ..
    } = if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = upgrade_response
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert_eq!(
            response.effects.as_ref().unwrap().gas_object().object_id(),
            gas_obj_id
        );
        get_new_package_obj_from_response(&response)
            .ok_or_else(|| anyhow::anyhow!("No package object response"))?
    } else {
        unreachable!("Invalid response");
    };

    // Get lock file that recorded Package ID and version
    let lock_file = build_config.lock_file.expect("Lock file for testing");
    let mut lock_file = std::fs::File::open(lock_file).unwrap();
    let envs = ManagedPackage::read(&mut lock_file).unwrap();
    let localnet = envs.get("localnet").unwrap();
    // Original ID should correspond to first published package.
    assert_eq!(
        expect_original_id.to_string(),
        localnet.original_published_id,
    );
    // Upgrade ID should correspond to upgraded package.
    assert_eq!(
        expect_upgrade_latest_id.to_string(),
        localnet.latest_published_id,
    );
    // Version should correspond to upgraded package.
    assert_eq!(
        expect_upgrade_version.as_u64(),
        localnet.version.parse::<u64>().unwrap(),
    );
    Ok(())
}

#[sim_test]
async fn test_package_management_on_upgrade_command_conflict() -> Result<(), anyhow::Error> {
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("dummy_modules_upgrade");
    let build_config_publish = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path: package_path.clone(),
        build_config: build_config_publish.clone(),
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = resp
    else {
        unreachable!("Invalid response");
    };
    let publish_response =
        iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction");

    let IotaTransactionBlockEffects::V1(effects) = publish_response.clone().effects.unwrap();

    assert!(effects.status.is_ok());
    assert_eq!(effects.gas_object().object_id(), gas_obj_id);
    let package = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Immutable))
        .unwrap();

    let cap = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Address(_)))
        .unwrap();

    // Set up a temporary working directory  for upgrading.
    let tmp_dir = iota_common::tempdir();
    fs_extra::dir::copy(
        &package_path,
        tmp_dir.path(),
        &fs_extra::dir::CopyOptions::default(),
    )
    .unwrap();
    let mut upgrade_pkg_path = tmp_dir.path().to_path_buf();
    upgrade_pkg_path.extend(["dummy_modules_upgrade", "Move.toml"]);
    let mut move_toml = std::fs::File::options()
        .read(true)
        .write(true)
        .open(&upgrade_pkg_path)
        .unwrap();
    upgrade_pkg_path.pop();
    let mut buf = String::new();
    move_toml.read_to_string(&mut buf).unwrap();
    let mut lines: Vec<String> = buf.split('\n').map(|x| x.to_string()).collect();
    let idx = lines.iter().position(|s| s == "[package]").unwrap();
    // Purposely add a conflicting `published-at` address to the Move manifest.
    lines.insert(idx + 1, "published-at = \"0xbad\"".to_string());
    let new = lines.join("\n");

    move_toml.seek(SeekFrom::Start(0))?;
    move_toml.set_len(0)?; // Truncate the file
    move_toml.write_all(new.as_bytes())?;

    // Create a new build config for the upgrade. Initialize its lock file to the
    // package we published.
    let build_config_upgrade = BuildConfig::new_for_testing().config;
    let mut upgrade_lock_file_path = upgrade_pkg_path.clone();
    upgrade_lock_file_path.push("Move.lock");
    let publish_lock_file_path = build_config_publish.lock_file.unwrap();
    std::fs::copy(
        publish_lock_file_path.clone(),
        upgrade_lock_file_path.clone(),
    )?;

    // Now run the upgrade
    let upgrade_response = IotaClientCommands::Upgrade {
        package_path: upgrade_pkg_path,
        upgrade_capability: cap.reference.object_id,
        build_config: build_config_upgrade.clone(),
        verify_compatibility: true,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    let err_string = upgrade_response.unwrap_err().to_string();
    let err_string = err_string.replace(&package.object_id().to_string(), "<elided-for-test>");

    let expect = expect![[r#"
Conflicting published package address: `Move.toml` contains published-at address 0x0000000000000000000000000000000000000000000000000000000000000bad but `Move.lock` file contains published-at address <elided-for-test>. You may want to:
 - delete the published-at address in the `Move.toml` if the `Move.lock` address is correct; OR
 - update the `Move.lock` address using the `iota manage-package` command to be the same as the `Move.toml`; OR
 - check that your `iota active-env` (currently localnet) corresponds to the chain on which the package is published (i.e., devnet, testnet, mainnet); OR
 - contact the maintainer if this package is a dependency and request resolving the conflict."#]];
    expect.assert_eq(&err_string);
    Ok(())
}

#[sim_test]
async fn test_native_transfer() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let recipient = Address::random();
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Check log output contains all object ids.
    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;
    let obj_id = object_refs.get(1).unwrap().object().unwrap().object_id;

    let resp = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(recipient),
        object_id: obj_id,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Print it out to CLI/logs
    resp.print(true);

    // Get the mutated objects
    let (mut_obj1, mut_obj2) =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            assert!(
                response.status_ok().unwrap(),
                "Command failed: {response:?}"
            );
            assert_eq!(
                response.effects.as_ref().unwrap().gas_object().object_id(),
                gas_obj_id
            );
            (
                response
                    .effects
                    .as_ref()
                    .unwrap()
                    .mutated()
                    .first()
                    .unwrap()
                    .reference
                    .object_id,
                response
                    .effects
                    .as_ref()
                    .unwrap()
                    .mutated()
                    .get(1)
                    .unwrap()
                    .reference
                    .object_id,
            )
        } else {
            panic!()
        };

    // Check the objects
    let resp = IotaClientCommands::Object {
        id: mut_obj1,
        bcs: false,
    }
    .execute(context)
    .await?;
    let mut_obj1 = if let IotaClientCommandResult::Object(resp, ..) = resp {
        resp
    } else {
        panic!();
    };

    let resp2 = IotaClientCommands::Object {
        id: mut_obj2,
        bcs: false,
    }
    .execute(context)
    .await?;
    let mut_obj2 = if let IotaClientCommandResult::Object(resp2, ..) = resp2 {
        resp2
    } else {
        panic!();
    };

    let (gas, obj) = if *mut_obj1.owner().address_or_object().unwrap() == address {
        (mut_obj1, mut_obj2)
    } else {
        (mut_obj2, mut_obj1)
    };

    assert_eq!(*gas.owner().address_or_object().unwrap(), address);
    assert_eq!(*obj.owner().address_or_object().unwrap(), recipient);

    let object_refs = client
        .read_api()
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

    // Check log output contains all object ids.
    let obj_id = object_refs.data.get(1).unwrap().object().unwrap().object_id;

    let resp = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(recipient),
        object_id: obj_id,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Print it out to CLI/logs
    resp.print(true);

    // Get the mutated objects
    let (_mut_obj1, _mut_obj2) =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let response =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            (
                response
                    .effects
                    .as_ref()
                    .unwrap()
                    .mutated()
                    .first()
                    .unwrap()
                    .reference
                    .object_id,
                response
                    .effects
                    .as_ref()
                    .unwrap()
                    .mutated()
                    .get(1)
                    .unwrap()
                    .reference
                    .object_id,
            )
        } else {
            panic!()
        };

    Ok(())
}

#[test]
// Test for issue https://github.com/iotaledger/iota/issues/1078
fn test_bug_1078() {
    let move_object = iota_sdk_types::MoveStruct::new(
        iota_sdk_types::MoveObjectType::new(StructTag::new_gas_coin()),
        iota_sdk_types::Version::from_u64(1),
        vec![0u8; 40],
    )
    .unwrap();
    let object = iota_sdk_types::Object::new(
        iota_sdk_types::ObjectData::Struct(move_object),
        Owner::Immutable,
        iota_sdk_types::TransactionDigest::new([0u8; 32]),
        0,
    );
    let read = IotaClientCommandResult::Object(object, None, None);
    let mut writer = String::new();
    // fmt ObjectRead should not fail.
    write!(writer, "{read}").unwrap();
    write!(writer, "{read:?}").unwrap();
}

#[sim_test]
async fn test_switch_command() -> Result<(), anyhow::Error> {
    let mut cluster = TestClusterBuilder::new().build().await;
    let addr2 = cluster.get_address_1();
    let context = cluster.wallet_mut();

    // Get the active address
    let addr1 = context.active_address()?;

    // Run a command with address omitted
    let os = IotaClientCommands::Objects { address: None }
        .execute(context)
        .await?;

    let cmd_objs = if let IotaClientCommandResult::Objects(v) = os {
        v
    } else {
        panic!("Command failed")
    };

    // Check that we indeed fetched for addr1
    let client = context.get_client().await?;
    let actual_objs = client
        .read_api()
        .get_owned_objects(
            addr1,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::full_content(),
            )),
            None,
            None,
        )
        .await
        .unwrap()
        .data;
    let mut cmd_ids = cmd_objs
        .iter()
        .map(|obj| obj.object.id().to_string())
        .collect::<Vec<_>>();
    let mut actual_ids = actual_objs
        .iter()
        .map(|obj| obj.object().unwrap().object_id.to_string())
        .collect::<Vec<_>>();
    cmd_ids.sort();
    actual_ids.sort();
    assert_eq!(cmd_ids, actual_ids);

    // Switch the address
    let resp = IotaClientCommands::Switch {
        address: Some(KeyIdentity::Address(addr2)),
        env: None,
    }
    .execute(context)
    .await?;
    assert_eq!(addr2, context.active_address()?);
    assert_ne!(addr1, context.active_address()?);
    assert_eq!(
        format!("{resp}"),
        format!(
            "{}",
            IotaClientCommandResult::Switch(SwitchResponse {
                address: Some(addr2.to_string()),
                env: None
            })
        )
    );

    // Wipe all the address info
    context.config_mut().set_active_address(None);

    // Create a new address
    let os = IotaClientCommands::NewAddress {
        key_scheme: SignatureScheme::Ed25519,
        alias: None,
        derivation_path: None,
        word_length: None,
    }
    .execute(context)
    .await?;
    let new_addr = if let IotaClientCommandResult::NewAddress(x) = os {
        x.address
    } else {
        panic!("Command failed")
    };

    // Check that we can switch to this address
    // Switch the address
    let resp = IotaClientCommands::Switch {
        address: Some(KeyIdentity::Address(new_addr)),
        env: None,
    }
    .execute(context)
    .await?;
    assert_eq!(new_addr, context.active_address()?);
    assert_eq!(
        format!("{resp}"),
        format!(
            "{}",
            IotaClientCommandResult::Switch(SwitchResponse {
                address: Some(new_addr.to_string()),
                env: None
            })
        )
    );
    Ok(())
}

#[sim_test]
async fn test_new_address_command_by_flag() -> Result<(), anyhow::Error> {
    let mut cluster = TestClusterBuilder::new().build().await;
    let context = cluster.wallet_mut();

    // keypairs loaded from config are Ed25519
    assert_eq!(
        context
            .config()
            .keystore()
            .keys()
            .iter()
            .filter(|k| k.public().flag() == SignatureScheme::Ed25519.to_u8())
            .count(),
        5
    );

    IotaClientCommands::NewAddress {
        key_scheme: SignatureScheme::Secp256k1,
        alias: None,
        derivation_path: None,
        word_length: None,
    }
    .execute(context)
    .await?;

    // new keypair generated is Secp256k1
    assert_eq!(
        context
            .config()
            .keystore()
            .keys()
            .iter()
            .filter(|k| k.public().flag() == SignatureScheme::Secp256k1.to_u8())
            .count(),
        1
    );

    Ok(())
}

#[sim_test]
async fn test_remove_address_command() -> Result<(), anyhow::Error> {
    let mut cluster = TestClusterBuilder::new().build().await;
    let context = cluster.wallet_mut();

    let address = context
        .config()
        .keystore()
        .addresses()
        .get(1)
        .cloned()
        .unwrap();

    IotaClientCommands::RemoveAddress {
        address: address.into(),
    }
    .execute(context)
    .await?;

    assert_eq!(
        context
            .config()
            .keystore()
            .addresses()
            .iter()
            .filter(|k| *k == &address)
            .count(),
        0
    );

    Ok(())
}

#[sim_test]
async fn test_active_address_command() -> Result<(), anyhow::Error> {
    let mut cluster = TestClusterBuilder::new().build().await;
    let context = cluster.wallet_mut();

    // Get the active address
    let addr1 = context.active_address()?;

    // Run a command with address omitted
    let os = IotaClientCommands::ActiveAddress {}
        .execute(context)
        .await?;

    let a = if let IotaClientCommandResult::ActiveAddress(Some(v)) = os {
        v
    } else {
        panic!("Command failed")
    };
    assert_eq!(a, addr1);

    let addr2 = context
        .config()
        .keystore()
        .addresses()
        .get(1)
        .cloned()
        .unwrap();
    let resp = IotaClientCommands::Switch {
        address: Some(KeyIdentity::Address(addr2)),
        env: None,
    }
    .execute(context)
    .await?;
    assert_eq!(
        format!("{resp}"),
        format!(
            "{}",
            IotaClientCommandResult::Switch(SwitchResponse {
                address: Some(addr2.to_string()),
                env: None
            })
        )
    );

    // switch back to addr1 by using its alias
    let alias1 = context
        .config()
        .keystore()
        .get_alias_by_address(&addr1)
        .unwrap();
    let resp = IotaClientCommands::Switch {
        address: Some(KeyIdentity::Alias(alias1)),
        env: None,
    }
    .execute(context)
    .await?;
    assert_eq!(
        format!("{resp}"),
        format!(
            "{}",
            IotaClientCommandResult::Switch(SwitchResponse {
                address: Some(addr1.to_string()),
                env: None
            })
        )
    );

    Ok(())
}

fn get_gas_value(o: &IotaObjectData) -> u64 {
    GasCoin::try_from(o).unwrap().value()
}

async fn get_object(id: ObjectId, context: &WalletContext) -> Option<IotaObjectData> {
    let client = context.get_client().await.unwrap();
    let response = client
        .read_api()
        .get_object_with_options(id, IotaObjectDataOptions::full_content())
        .await
        .unwrap();
    response.data
}

async fn get_parsed_object_assert_existence(
    object_id: ObjectId,
    context: &WalletContext,
) -> IotaObjectData {
    get_object(object_id, context)
        .await
        .unwrap_or_else(|| panic!("Object {object_id} does not exist."))
}

#[sim_test]
async fn test_merge_coin() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Check log output contains all object ids.
    let gas = object_refs.first().unwrap().object().unwrap().object_id;
    let primary_coin = object_refs.get(1).unwrap().object().unwrap().object_id;
    let coin_to_merge = object_refs.get(2).unwrap().object().unwrap().object_id;

    let total_value = get_gas_value(&get_object(primary_coin, context).await.unwrap())
        + get_gas_value(&get_object(coin_to_merge, context).await.unwrap());

    // Test with gas specified
    let resp = IotaClientCommands::MergeCoin {
        primary_coin,
        coin_to_merge,
        payment: PaymentArgs { gas: vec![gas] },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_GENERIC),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;
    let g = if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = resp
    {
        let r = iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction");
        assert!(r.status_ok().unwrap(), "Command failed: {r:?}");
        assert_eq!(r.effects.as_ref().unwrap().gas_object().object_id(), gas);
        let object_id = r
            .effects
            .as_ref()
            .unwrap()
            .mutated_excluding_gas()
            .into_iter()
            .next()
            .unwrap()
            .reference
            .object_id;
        get_parsed_object_assert_existence(object_id, context).await
    } else {
        panic!("Command failed")
    };

    // Check total value is expected
    assert_eq!(get_gas_value(&g), total_value);

    // Check that old coin is deleted
    assert_eq!(get_object(coin_to_merge, context).await, None);

    let object_refs = client
        .read_api()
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

    let primary_coin = object_refs.data.get(1).unwrap().object()?.object_id;
    let coin_to_merge = object_refs.data.get(2).unwrap().object()?.object_id;

    let total_value = get_gas_value(&get_object(primary_coin, context).await.unwrap())
        + get_gas_value(&get_object(coin_to_merge, context).await.unwrap());

    // Test with no gas specified
    let resp = IotaClientCommands::MergeCoin {
        primary_coin,
        coin_to_merge,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_GENERIC),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let g = if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = resp
    {
        let r = iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction");
        let object_id = r
            .effects
            .as_ref()
            .unwrap()
            .mutated_excluding_gas()
            .into_iter()
            .next()
            .unwrap()
            .reference
            .object_id;
        get_parsed_object_assert_existence(object_id, context).await
    } else {
        panic!("Command failed")
    };

    // Check total value is expected
    assert_eq!(get_gas_value(&g), total_value);

    // Check that old coin is deleted
    assert_eq!(get_object(coin_to_merge, context).await, None);

    Ok(())
}

#[sim_test]
async fn test_split_coin() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let address_1 = test_cluster.get_address_1();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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

    // Check log output contains all object ids.
    let gas = object_refs.data.first().unwrap().object()?.object_id;
    let mut coin = object_refs.data.get(1).unwrap().object()?.object_id;

    let orig_value = get_gas_value(&get_object(coin, context).await.unwrap());

    // Test with gas specified
    let resp = IotaClientCommands::SplitCoin {
        coin_id: coin,
        amounts: Some(vec![1000, 10]),
        count: None,
        payment: PaymentArgs { gas: vec![gas] },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_SPLIT_COIN),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let (updated_coin, new_coins) =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let r =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            assert!(r.status_ok().unwrap(), "Command failed: {r:?}");
            assert_eq!(r.effects.as_ref().unwrap().gas_object().object_id(), gas);
            let updated_object_id = r
                .effects
                .as_ref()
                .unwrap()
                .mutated_excluding_gas()
                .into_iter()
                .next()
                .unwrap()
                .reference
                .object_id;
            let updated_obj = get_parsed_object_assert_existence(updated_object_id, context).await;
            let new_object_refs = r.effects.unwrap().created().to_vec();
            let mut new_objects = Vec::with_capacity(new_object_refs.len());
            for obj_ref in new_object_refs {
                new_objects.push(
                    get_parsed_object_assert_existence(obj_ref.reference.object_id, context).await,
                );
            }
            (updated_obj, new_objects)
        } else {
            panic!("Command failed")
        };

    // Check values expected
    assert_eq!(get_gas_value(&updated_coin) + 1000 + 10, orig_value);
    assert!((get_gas_value(&new_coins[0]) == 1000) || (get_gas_value(&new_coins[0]) == 10));
    assert!((get_gas_value(&new_coins[1]) == 1000) || (get_gas_value(&new_coins[1]) == 10));
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Get another coin
    for c in object_refs {
        let coin_data = c.into_object().unwrap();
        if get_gas_value(&get_object(coin_data.object_id, context).await.unwrap()) > 2000 {
            coin = coin_data.object_id;
        }
    }
    let orig_value = get_gas_value(&get_object(coin, context).await.unwrap());

    // Test split coin into equal parts
    let resp = IotaClientCommands::SplitCoin {
        coin_id: coin,
        amounts: None,
        count: Some(3),
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_SPLIT_COIN),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let (updated_coin, new_coins) =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let r =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            assert!(r.status_ok().unwrap(), "Command failed: {r:?}");
            let updated_object_id = r
                .effects
                .as_ref()
                .unwrap()
                .mutated_excluding_gas()
                .into_iter()
                .next()
                .unwrap()
                .reference
                .object_id;
            let updated_obj = get_parsed_object_assert_existence(updated_object_id, context).await;
            let new_object_refs = r.effects.unwrap().created().to_vec();
            let mut new_objects = Vec::with_capacity(new_object_refs.len());
            for obj_ref in new_object_refs {
                new_objects.push(
                    get_parsed_object_assert_existence(obj_ref.reference.object_id, context).await,
                );
            }
            (updated_obj, new_objects)
        } else {
            panic!("Command failed")
        };

    // Check values expected
    assert_eq!(
        get_gas_value(&updated_coin),
        orig_value / 3 + orig_value % 3
    );
    assert_eq!(get_gas_value(&new_coins[0]), orig_value / 3);
    assert_eq!(get_gas_value(&new_coins[1]), orig_value / 3);

    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Get another coin
    for c in object_refs {
        let coin_data = c.into_object().unwrap();
        if get_gas_value(&get_object(coin_data.object_id, context).await.unwrap()) > 2000 {
            coin = coin_data.object_id;
        }
    }
    let orig_value = get_gas_value(&get_object(coin, context).await.unwrap());

    // Test with no gas specified
    let resp = IotaClientCommands::SplitCoin {
        coin_id: coin,
        amounts: Some(vec![1000, 10]),
        count: None,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_SPLIT_COIN),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let (updated_coin, new_coins) =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let r =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            assert!(r.status_ok().unwrap(), "Command failed: {r:?}");
            let updated_object_id = r
                .effects
                .as_ref()
                .unwrap()
                .mutated_excluding_gas()
                .into_iter()
                .next()
                .unwrap()
                .reference
                .object_id;
            let updated_obj = get_parsed_object_assert_existence(updated_object_id, context).await;
            let new_object_refs = r.effects.unwrap().created().to_vec();
            let mut new_objects = Vec::with_capacity(new_object_refs.len());
            for obj_ref in new_object_refs {
                new_objects.push(
                    get_parsed_object_assert_existence(obj_ref.reference.object_id, context).await,
                );
            }
            (updated_obj, new_objects)
        } else {
            panic!("Command failed")
        };

    // Check values expected
    assert_eq!(get_gas_value(&updated_coin) + 1000 + 10, orig_value);
    assert!((get_gas_value(&new_coins[0]) == 1000) || (get_gas_value(&new_coins[0]) == 10));
    assert!((get_gas_value(&new_coins[1]) == 1000) || (get_gas_value(&new_coins[1]) == 10));

    // Test with single gas coin
    context.config_mut().set_active_address(Some(address_1));
    let object_refs = client
        .coin_read_api()
        .get_coins(address_1, None, None, None)
        .await?;
    // First merge all coins so we only have a single one left
    let resp = IotaClientCommands::PayAllIota {
        input_coins: object_refs.data.iter().map(|o| o.coin_object_id).collect(),
        recipient: KeyIdentity::Address(address_1),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;
    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = resp
    {
        let r = iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction");
        assert!(r.status_ok().unwrap(), "Command PayAllIota failed: {r:?}");
    } else {
        panic!("Command PayAllIota failed")
    };

    let object_refs = client
        .coin_read_api()
        .get_coins(address_1, None, None, None)
        .await?;
    assert_eq!(object_refs.data.len(), 1, "More than one coin");

    let gas = object_refs.data.first().unwrap().coin_object_id;
    let resp = IotaClientCommands::SplitCoin {
        coin_id: gas,
        amounts: Some(vec![10, 1000]),
        count: None,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_SPLIT_COIN),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let new_coins =
        if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
            executed,
            ..
        }) = resp
        {
            let r =
                iota::executed_transaction_response::executed_transaction_to_response(&executed)
                    .expect("converting executed transaction");
            assert!(r.status_ok().unwrap(), "Command SplitCoin failed: {r:?}");
            let effects = r.effects.as_ref().unwrap();
            assert_eq!(effects.gas_object().object_id(), gas);

            let new_object_refs = effects.created().to_vec();
            let mut new_objects = Vec::with_capacity(new_object_refs.len());
            for obj_ref in new_object_refs {
                new_objects.push(
                    get_parsed_object_assert_existence(obj_ref.reference.object_id, context).await,
                );
            }
            new_objects
        } else {
            panic!("Command SplitCoin failed")
        };
    assert!((get_gas_value(&new_coins[0]) == 10) || (get_gas_value(&new_coins[0]) == 1000));
    assert!((get_gas_value(&new_coins[1]) == 1000) || (get_gas_value(&new_coins[1]) == 10));
    Ok(())
}

#[sim_test]
async fn test_signature_flag() -> Result<(), anyhow::Error> {
    assert_eq!(SignatureScheme::from_byte(0), Ok(SignatureScheme::Ed25519));
    assert_eq!(
        SignatureScheme::from_byte(1),
        Ok(SignatureScheme::Secp256k1)
    );
    assert_eq!(
        SignatureScheme::from_byte(2),
        Ok(SignatureScheme::Secp256r1)
    );
    assert!(SignatureScheme::from_byte(0x05).is_err());
    Ok(())
}

#[sim_test]
async fn test_execute_signed_tx() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let context = &mut test_cluster.wallet;
    let mut txns = batch_make_transfer_transactions(context, 1).await;
    let txn = txns.swap_remove(0);

    let (tx_data, signatures) = txn.to_tx_bytes_and_signatures();
    IotaClientCommands::ExecuteSignedTx {
        tx_bytes: tx_data.encoded(),
        signatures: signatures.into_iter().map(|s| s.encoded()).collect(),
    }
    .execute(context)
    .await?;
    Ok(())
}

#[sim_test]
async fn test_serialize_tx() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let address1 = test_cluster.get_address_1();
    let context = &mut test_cluster.wallet;
    let alias1 = context
        .config()
        .keystore()
        .get_alias_by_address(&address1)
        .unwrap();
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;
    let coin = object_refs.get(1).unwrap().object().unwrap().object_id;

    IotaClientCommands::PayIota {
        input_coins: Some(vec![coin]),
        recipients: vec![KeyIdentity::Address(address1)],
        amounts: vec![1],
        gas_data: GasDataArgs::default(),
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    IotaClientCommands::PayIota {
        input_coins: Some(vec![coin]),
        recipients: vec![KeyIdentity::Address(address1)],
        amounts: vec![1],
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // use alias for transfer
    IotaClientCommands::PayIota {
        input_coins: Some(vec![coin]),
        recipients: vec![KeyIdentity::Alias(alias1)],
        amounts: vec![1],
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let ptb_args = vec![
        "--split-coins".to_string(),
        "gas".to_string(),
        "[1000]".to_string(),
        "--assign".to_string(),
        "new_coin".to_string(),
        "--transfer-objects".to_string(),
        "[new_coin]".to_string(),
        format!("@{}", address1),
        "--gas-budget".to_string(),
        "50000000".to_string(),
    ];
    let mut args = ptb_args.clone();
    args.push("--serialize-signed-transaction".to_string());
    let ptb = PTB {
        args,
        display: HashSet::new(),
    };
    IotaClientCommands::PTB(ptb).execute(context).await.unwrap();
    let mut args = ptb_args.clone();
    args.push("--serialize-unsigned-transaction".to_string());
    let ptb = PTB {
        args,
        display: HashSet::new(),
    };
    IotaClientCommands::PTB(ptb).execute(context).await.unwrap();

    Ok(())
}

#[tokio::test]
async fn test_stake_with_none_amount() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let coins = client
        .coin_read_api()
        .get_coins(address, None, None, None)
        .await?
        .data;

    let config_path = test_cluster.swarm.dir().join(IOTA_CLIENT_CONFIG);

    // Here we test the staking transaction to a committee member.
    let committee_member_addr = client
        .governance_api()
        .get_latest_iota_system_state()
        .await?
        .iter_committee_members()
        .next()
        .unwrap()
        .iota_address;

    test_with_iota_binary(&[
        "client",
        "--client.config",
        config_path.to_str().unwrap(),
        "call",
        "--package",
        "0x3",
        "--module",
        "iota_system",
        "--function",
        "request_add_stake_mul_coin",
        "--args",
        "0x5",
        &format!("[{}]", coins.first().unwrap().coin_object_id),
        "[]",
        &committee_member_addr.to_string(),
        "--gas-budget",
        "1000000000",
    ])
    .await?;

    let stake = client.governance_api().get_stakes(address).await?;

    assert_eq!(1, stake.len());
    assert_eq!(
        coins.first().unwrap().balance,
        stake.first().unwrap().stakes.first().unwrap().principal
    );
    Ok(())
}

#[tokio::test]
async fn test_stake_with_u64_amount() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let coins = client
        .coin_read_api()
        .get_coins(address, None, None, None)
        .await?
        .data;

    let config_path = test_cluster.swarm.dir().join(IOTA_CLIENT_CONFIG);

    // Here we test the staking transaction to a committee member.
    let committee_member_addr = client
        .governance_api()
        .get_latest_iota_system_state()
        .await?
        .iter_committee_members()
        .next()
        .unwrap()
        .iota_address;

    test_with_iota_binary(&[
        "client",
        "--client.config",
        config_path.to_str().unwrap(),
        "call",
        "--package",
        "0x3",
        "--module",
        "iota_system",
        "--function",
        "request_add_stake_mul_coin",
        "--args",
        "0x5",
        &format!("[{}]", coins.first().unwrap().coin_object_id),
        "[1000000000]",
        &committee_member_addr.to_string(),
        "--gas-budget",
        "1000000000",
    ])
    .await?;

    let stake = client.governance_api().get_stakes(address).await?;

    assert_eq!(1, stake.len());
    assert_eq!(
        1000000000,
        stake.first().unwrap().stakes.first().unwrap().principal
    );
    Ok(())
}

async fn test_with_iota_binary(args: &[&str]) -> Result<(), anyhow::Error> {
    let mut cmd = assert_cmd::Command::cargo_bin("iota").unwrap();
    let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // test cluster will not response if this call is in the same thread
    let out = thread::spawn(move || cmd.args(args).assert());
    while !out.is_finished() {
        sleep(Duration::from_millis(100)).await;
    }
    out.join().unwrap().success();
    Ok(())
}

#[sim_test]
async fn test_get_owned_objects_owned_by_address_and_check_pagination() -> Result<(), anyhow::Error>
{
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let client = context.get_client().await?;
    let object_responses = client
        .read_api()
        .get_owned_objects(
            address,
            Some(IotaObjectResponseQuery::new(
                Some(IotaObjectDataFilter::StructType(StructTag::new_gas_coin())),
                Some(
                    IotaObjectDataOptions::new()
                        .with_type()
                        .with_owner()
                        .with_previous_transaction(),
                ),
            )),
            None,
            None,
        )
        .await?;

    // assert that all the objects_returned are owned by the address
    for resp in &object_responses.data {
        let obj_owner = resp.object().unwrap().owner.unwrap();
        assert_eq!(*obj_owner.address_or_object().unwrap(), address)
    }
    // assert that has next page is false
    assert!(!object_responses.has_next_page);

    // Pagination check
    let response_data = PagedFn::collect::<Vec<_>>(async |cursor| {
        client
            .read_api()
            .get_owned_objects(
                address,
                Some(IotaObjectResponseQuery::new(
                    Some(IotaObjectDataFilter::StructType(StructTag::new_gas_coin())),
                    Some(
                        IotaObjectDataOptions::new()
                            .with_type()
                            .with_owner()
                            .with_previous_transaction(),
                    ),
                )),
                cursor,
                Some(1),
            )
            .await
    })
    .await?;

    assert_eq!(&response_data, &object_responses.data);

    Ok(())
}

#[tokio::test]
async fn test_linter_suppression_stats() -> Result<(), anyhow::Error> {
    const LINTER_MSG: &str = "Total number of linter warnings suppressed: 5 (unique lints: 3)";
    let mut cmd = assert_cmd::Command::cargo_bin("iota").unwrap();
    let args = vec!["move", "test", "--path", "tests/data/linter"];
    let output = cmd
        .args(&args)
        .output()
        .expect("failed to run 'iota move test'");
    let out_str = str::from_utf8(&output.stderr).unwrap();
    assert!(
        out_str.contains(LINTER_MSG),
        "Expected to match {LINTER_MSG}, got: {out_str}"
    );
    // test no-lint suppresses
    let args = vec!["move", "test", "--no-lint", "--path", "tests/data/linter"];
    let output = cmd
        .args(&args)
        .output()
        .expect("failed to run 'iota move test'");
    let out_str = str::from_utf8(&output.stderr).unwrap();
    assert!(
        !out_str.contains(LINTER_MSG),
        "Expected _not to_ match {LINTER_MSG}, got: {out_str}"
    );
    Ok(())
}

#[tokio::test]
async fn key_identity_test() {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let alias = context
        .config()
        .keystore()
        .get_alias_by_address(&address)
        .unwrap();

    // by alias
    assert_eq!(
        address,
        get_identity_address(Some(KeyIdentity::Alias(alias)), context)
            .await
            .unwrap()
    );
    // by address
    assert_eq!(
        address,
        get_identity_address(Some(KeyIdentity::Address(address)), context)
            .await
            .unwrap()
    );
    // alias does not exist
    assert!(
        get_identity_address(Some(KeyIdentity::Alias("alias".to_string())), context)
            .await
            .is_err()
    );

    // get active address instead when no alias/address is given
    assert_eq!(
        context.active_address().unwrap(),
        get_identity_address(None, context).await.unwrap()
    );
}

fn assert_dry_run(dry_run: IotaClientCommandResult, object_id: ObjectId, command: &str) {
    if let IotaClientCommandResult::DryRun(DryRunResult {
        simulated: response,
        ..
    }) = dry_run
    {
        let effects = response
            .executed_transaction()
            .and_then(|e| e.effects())
            .and_then(|e| e.effects())
            .expect("dry run effects");
        assert!(
            matches!(effects.status(), iota_sdk_types::ExecutionStatus::Success),
            "{command} dry run test effects is not success"
        );
        assert_eq!(
            *effects.gas_object().reference().object_id(),
            object_id,
            "{command} dry run test failed, gas object used is not the expected one"
        );
    } else {
        panic!("{command} dry run failed");
    }
}

#[sim_test]
async fn test_dry_run() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
        .get_owned_objects(
            address,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::full_content(),
            )),
            None,
            None,
        )
        .await?;

    let object_id = object_refs
        .data
        .first()
        .unwrap()
        .object()
        .unwrap()
        .object_id;
    let object_to_send = object_refs.data.get(1).unwrap().object().unwrap().object_id;

    // === TRANSFER === //
    let transfer_dry_run = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(Address::random()),
        object_id: object_to_send,
        payment: PaymentArgs {
            gas: vec![object_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs {
            dry_run: true,
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    assert_dry_run(transfer_dry_run, object_id, "Transfer");

    // === PAY === //
    let pay_dry_run = IotaClientCommands::Pay {
        input_coins: vec![object_id],
        recipients: vec![KeyIdentity::Address(Address::random())],
        amounts: vec![1],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs {
            dry_run: true,
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    if let IotaClientCommandResult::DryRun(DryRunResult {
        simulated: response,
        ..
    }) = pay_dry_run
    {
        let effects = response
            .executed_transaction()
            .and_then(|e| e.effects())
            .and_then(|e| e.effects())
            .expect("dry run effects");
        assert!(matches!(
            effects.status(),
            iota_sdk_types::ExecutionStatus::Success
        ));
        assert_ne!(*effects.gas_object().reference().object_id(), object_id);
    } else {
        panic!("Pay dry run failed");
    }

    // specify which gas object to use
    let gas_coin_id = object_refs.data.last().unwrap().object().unwrap().object_id;
    let pay_dry_run = IotaClientCommands::Pay {
        input_coins: vec![object_id],
        recipients: vec![KeyIdentity::Address(Address::random())],
        amounts: vec![1],
        payment: PaymentArgs {
            gas: vec![gas_coin_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs {
            dry_run: true,
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    assert_dry_run(pay_dry_run, gas_coin_id, "Pay");

    // === PAY IOTA === //
    let pay_iota_dry_run = IotaClientCommands::PayIota {
        input_coins: Some(vec![object_id]),
        recipients: vec![KeyIdentity::Address(Address::random())],
        amounts: vec![1],
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs {
            dry_run: true,
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    assert_dry_run(pay_iota_dry_run, object_id, "PayIota");

    // === PAY ALL IOTA === //
    let pay_all_iota_dry_run = IotaClientCommands::PayAllIota {
        input_coins: vec![object_id],
        recipient: KeyIdentity::Address(Address::random()),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs {
            dry_run: true,
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    assert_dry_run(pay_all_iota_dry_run, object_id, "PayAllIota");

    Ok(())
}

#[cfg(not(msim))]
fn dry_run(local: bool) -> TxProcessingArgs {
    TxProcessingArgs {
        dry_run: true,
        local,
        ..Default::default()
    }
}

#[cfg(not(msim))]
fn gas_budget(budget: u64) -> GasDataArgs {
    GasDataArgs {
        gas_budget: Some(budget),
        ..Default::default()
    }
}

#[cfg(not(msim))]
fn transfer(
    to: KeyIdentity,
    object_id: ObjectId,
    gas: Vec<ObjectId>,
    gas_data: GasDataArgs,
    processing: TxProcessingArgs,
) -> IotaClientCommands {
    IotaClientCommands::Transfer {
        to,
        object_id,
        payment: PaymentArgs { gas },
        gas_data,
        processing,
    }
}

#[cfg(not(msim))]
fn publish(
    package: &str,
    gas_id: ObjectId,
    rgp: u64,
    processing: TxProcessingArgs,
) -> IotaClientCommands {
    IotaClientCommands::Publish {
        package_path: PathBuf::from(TEST_DATA_DIR).join(package),
        build_config: BuildConfig::new_for_testing().config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs { gas: vec![gas_id] },
        gas_data: gas_budget(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
        processing,
    }
}

#[cfg(not(msim))]
fn call(
    package: ObjectId,
    module: &str,
    function: &str,
    args: &[ObjectId],
    gas_id: ObjectId,
    rgp: u64,
    processing: TxProcessingArgs,
) -> IotaClientCommands {
    IotaClientCommands::Call {
        package,
        module: module.to_string(),
        function: function.to_string(),
        type_args: vec![],
        args: args
            .iter()
            .map(|id| IotaJsonValue::from_str(&id.to_string()).unwrap())
            .collect(),
        payment: PaymentArgs { gas: vec![gas_id] },
        gas_data: gas_budget(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
        processing,
    }
}

/// Execute `command` on the node, returning the objects it created.
#[cfg(not(msim))]
async fn created_by(
    command: IotaClientCommands,
    context: &mut WalletContext,
) -> Result<Vec<OwnedObjectRef>, anyhow::Error> {
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = command.execute(context).await?
    else {
        panic!("expected a TransactionBlock result");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    Ok(response.effects.unwrap().created().to_vec())
}

#[cfg(not(msim))]
fn published_package_id(created: &[OwnedObjectRef]) -> ObjectId {
    created
        .iter()
        .find(|OwnedObjectRef { owner, .. }| owner == &Owner::Immutable)
        .expect("must find the published package")
        .reference
        .object_id
}

/// Dry run `command` on the node and then locally, returning both responses.
///
/// This and everything gated the same way stay off under the simulator:
/// resolving an object blocks the calling thread, which needs a real
/// multi-threaded runtime.
#[cfg(not(msim))]
async fn dry_run_on_both_backends(
    context: &mut WalletContext,
    command: impl Fn(bool) -> IotaClientCommands,
) -> Result<iota_json_rpc_types::DryRunTransactionBlockResponse, anyhow::Error> {
    let node = command(false).execute(context).await?;
    let local = command(true).execute(context).await?;
    let IotaClientCommandResult::DryRun(DryRunResult {
        simulated: node,
        transaction,
    }) = node
    else {
        panic!("expected a node DryRun result");
    };
    let IotaClientCommandResult::DryRunLocal(output) = local else {
        panic!("expected a local DryRun result");
    };
    let local = output.response;
    // The node runs the dry run over gRPC and the local backend over the Move
    // VM, so their representations differ. Check that both reach the same
    // execution status, then return the local response for the detailed checks.
    let node_success = node
        .executed_transaction()
        .and_then(|executed| executed.effects())
        .and_then(|effects| effects.effects())
        .map(|effects| matches!(effects.status(), iota_sdk_types::ExecutionStatus::Success))
        .unwrap_or(false);
    let local_success = matches!(local.effects.status(), IotaExecutionStatus::Success);
    assert_eq!(
        node_success, local_success,
        "node and local dry runs disagree on execution success"
    );
    // The node's `--json` dry run assembles its response through
    // `simulated_to_dry_run_response` (gas-filled input and digest), a path the
    // local backend does not exercise. Run it here and confirm it reports the
    // same input gas budget as the local response.
    let node_response =
        iota::executed_transaction_response::simulated_to_dry_run_response(&node, &transaction)?;
    assert_eq!(
        node_response.input.gas_data().budget,
        local.input.gas_data().budget,
        "node and local dry runs must report the same input gas budget"
    );
    Ok(local)
}

#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_dry_run_matches_node_dry_run() -> Result<(), anyhow::Error> {
    /// Above the protocol's minimum budget, so the transaction is
    /// accepted, but too little to complete a transfer, so execution
    /// runs out of gas instead.
    const GAS_BUDGET_TOO_LOW_TO_TRANSFER: u64 = 1_000_000;

    let (mut test_cluster, _, rgp, [gas_id, object_to_send, _], [recipient, _], _) =
        test_cluster_helper().await;
    let context = &mut test_cluster.wallet;

    let local = dry_run_on_both_backends(context, |local| {
        transfer(
            recipient.clone(),
            object_to_send,
            vec![gas_id],
            gas_budget(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            dry_run(local),
        )
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);
    // No mutable shared input, so both paths suggest the reference gas price.
    assert_eq!(local.suggested_gas_price, Some(rgp));

    // A run that fails for want of gas: the error source must read the same
    // either way.
    let local = dry_run_on_both_backends(context, |local| {
        transfer(
            recipient.clone(),
            object_to_send,
            vec![gas_id],
            gas_budget(GAS_BUDGET_TOO_LOW_TO_TRANSFER),
            dry_run(local),
        )
    })
    .await?;
    assert!(matches!(
        local.effects.status(),
        IotaExecutionStatus::Failure { .. }
    ));

    Ok(())
}

// A receive loads the received object during execution, so it reaches the
// effects without being one of the transaction's inputs. Both dry-run paths
// must still report the same changes for it.
#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_dry_run_matches_node_dry_run_for_received_object() -> Result<(), anyhow::Error>
{
    let (mut test_cluster, _, rgp, [gas_id, _, _], _, _) = test_cluster_helper().await;
    let context = &mut test_cluster.wallet;

    let package_id = published_package_id(
        &created_by(
            publish("tto", gas_id, rgp, TxProcessingArgs::default()),
            context,
        )
        .await?,
    );
    let created = created_by(
        call(
            package_id,
            "tto",
            "start",
            &[],
            gas_id,
            rgp,
            Default::default(),
        ),
        context,
    )
    .await?;
    let parents: BTreeSet<ObjectId> = created
        .iter()
        .flat_map(|refe| refe.owner.as_opt_address().copied().map(ObjectId::from))
        .collect();
    let object_id = |is_parent: bool| {
        created
            .iter()
            .find(|refe| parents.contains(&refe.reference.object_id) == is_parent)
            .unwrap()
            .reference
            .object_id
    };
    let (parent, child) = (object_id(true), object_id(false));

    let local = dry_run_on_both_backends(context, |local| {
        call(
            package_id,
            "tto",
            "receiver",
            &[parent, child],
            gas_id,
            rgp,
            dry_run(local),
        )
    })
    .await?;
    assert_eq!(
        *local.effects.status(),
        IotaExecutionStatus::Success,
        "the receive must succeed for this comparison to mean anything"
    );

    Ok(())
}

// The budget a run reports when the caller leaves it unset, or sets it to
// zero, or brings no gas coin at all.
#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_dry_run_reports_the_same_gas_budget() -> Result<(), anyhow::Error> {
    let (mut test_cluster, _, _, [gas_id, object_to_send, _], [recipient, _], _) =
        test_cluster_helper().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    // Without a budget both paths report the gas the run used.
    let local = dry_run_on_both_backends(context, |local| {
        transfer(
            recipient.clone(),
            object_to_send,
            vec![gas_id],
            GasDataArgs::default(),
            dry_run(local),
        )
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);
    assert_eq!(
        local.input.gas_data().budget,
        local.effects.gas_cost_summary().gas_used(),
        "an unset budget must be reported as the gas the run used"
    );

    // A budget of zero asks both paths to report the gas the run used.
    let local = dry_run_on_both_backends(context, |local| {
        transfer(
            recipient.clone(),
            object_to_send,
            vec![gas_id],
            gas_budget(0),
            dry_run(local),
        )
    })
    .await?;
    assert_eq!(
        local.input.gas_data().budget,
        local.effects.gas_cost_summary().gas_used(),
        "a zero budget must be reported as the gas the run used"
    );

    // `pay-iota` without input coins estimates a budget to select coins with,
    // from a dry run on the same backend, so both paths pick the same coins.
    let local = dry_run_on_both_backends(context, |local| IotaClientCommands::PayIota {
        input_coins: None,
        recipients: vec![recipient.clone()],
        amounts: vec![1],
        gas_data: GasDataArgs::default(),
        processing: dry_run(local),
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);

    // With no gas coin of its own each path funds the run with a coin of
    // its own making, and must still report the same run.
    let local = dry_run_on_both_backends(context, |local| {
        transfer(
            recipient.clone(),
            object_to_send,
            vec![],
            GasDataArgs::default(),
            TxProcessingArgs {
                sender: Some(address),
                ..dry_run(local)
            },
        )
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);

    Ok(())
}

// `pay-iota` with input coins below the maximum budget has nothing left to pay
// with when the budget is unset, and is told to set one.
#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_dry_run_without_gas_budget_reserves_the_gas_coins() -> Result<(), anyhow::Error> {
    let (mut test_cluster, _, rgp, [gas_id, _, _], [recipient, _], _) = test_cluster_helper().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let small_coin = IotaClientCommands::PayIota {
        input_coins: Some(vec![gas_id]),
        recipients: vec![KeyIdentity::Address(address)],
        amounts: vec![1_000_000_000],
        gas_data: gas_budget(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = small_coin
    else {
        panic!("expected a TransactionBlock result");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    let small_coin = response.effects.unwrap().created()[0].reference.object_id;
    let pay_from_small_coin = |local, gas_data| IotaClientCommands::PayIota {
        input_coins: Some(vec![small_coin]),
        recipients: vec![recipient.clone()],
        amounts: vec![1],
        gas_data,
        processing: dry_run(local),
    };
    for local in [false, true] {
        let result = pay_from_small_coin(local, GasDataArgs::default())
            .execute(context)
            .await?;
        assert!(budget_took_the_gas_coins(&result, None, true), "{result}");
    }
    let local = dry_run_on_both_backends(context, |local| {
        pay_from_small_coin(local, gas_budget(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER))
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);

    Ok(())
}

// A mutable shared input is what makes a node price in congestion, and a
// package published by the run itself is the one case whose types cannot be
// resolved from the store.
#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_dry_run_matches_node_dry_run_for_shared_object_and_publish()
-> Result<(), anyhow::Error> {
    let (mut test_cluster, _, rgp, [gas_id, _, _], _, _) = test_cluster_helper().await;
    let context = &mut test_cluster.wallet;

    // A dry run leaves the package it publishes uncommitted, so its types
    // resolve only through the run's own output.
    let local =
        dry_run_on_both_backends(context, |local| publish("sod", gas_id, rgp, dry_run(local)))
            .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);

    let package_id = published_package_id(
        &created_by(publish("sod", gas_id, rgp, Default::default()), context).await?,
    );
    let shared_id = created_by(
        call(
            package_id,
            "sod",
            "start",
            &[],
            gas_id,
            rgp,
            Default::default(),
        ),
        context,
    )
    .await?[0]
        .reference
        .object_id;

    // `delete` takes the shared object by value, so the transaction has a
    // mutable shared input.
    let local = dry_run_on_both_backends(context, |local| {
        call(
            package_id,
            "sod",
            "delete",
            &[shared_id],
            gas_id,
            rgp,
            dry_run(local),
        )
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);
    // An uncongested chain suggests the reference gas price either way.
    assert_eq!(local.suggested_gas_price, Some(rgp));

    Ok(())
}

#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_dry_run_matches_node_dry_run_for_move_abort() -> Result<(), anyhow::Error> {
    let (mut test_cluster, _, rgp, [gas_id, _, _], _, _) = test_cluster_helper().await;
    let context = &mut test_cluster.wallet;

    let package_id = published_package_id(
        &created_by(
            publish("clever_errors", gas_id, rgp, Default::default()),
            context,
        )
        .await?,
    );

    for function in [
        "aborter",
        "aborter_line_no",
        "clever_aborter",
        "clever_aborter_not_a_string",
        "clever_aborter_with_code",
    ] {
        let local = dry_run_on_both_backends(context, |local| {
            call(
                package_id,
                "clever_errors",
                function,
                &[],
                gas_id,
                rgp,
                dry_run(local),
            )
        })
        .await?;
        assert!(
            matches!(local.effects.status(), IotaExecutionStatus::Failure { .. }),
            "{function} must abort"
        );
        // Equal effects alone would also pass if neither path rendered.
        if function == "clever_aborter" {
            let IotaExecutionStatus::Failure { error } = local.effects.status() else {
                unreachable!();
            };
            assert!(error.contains("Element not found in vector"), "{error}");
        }
    }

    Ok(())
}

// A local run needs only gRPC, rendering a Move abort included.
#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_dry_run_renders_move_abort_without_json_rpc() -> Result<(), anyhow::Error> {
    let (mut test_cluster, _, rgp, [gas_id, _, _], _, _) = test_cluster_helper().await;
    let package_id = published_package_id(
        &created_by(
            publish("clever_errors", gas_id, rgp, Default::default()),
            &mut test_cluster.wallet,
        )
        .await?,
    );

    // A fresh context, so no JSON-RPC client is cached. Nothing listens on
    // port 1.
    let config_path = test_cluster.swarm.dir().join(IOTA_CLIENT_CONFIG);
    let mut context = WalletContext::new(&config_path)?.with_env_override("no-rpc".into());
    context.config_mut().add_env(
        iota_sdk::iota_client_config::IotaEnv::new("no-rpc", "http://127.0.0.1:1")
            .with_grpc(test_cluster.grpc_url()),
    );

    // `iota client call` builds its transaction over JSON-RPC; a PTB builds
    // it over gRPC.
    let ptb = iota::client_ptb::ptb::PTB {
        args: shlex::split(&format!(
            "--move-call {package_id}::clever_errors::clever_aborter \
             --gas-budget {} --dry-run --local",
            rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        ))
        .unwrap(),
        display: HashSet::new(),
    };
    let IotaClientCommandResult::DryRunLocal(output) =
        IotaClientCommands::PTB(ptb).execute(&mut context).await?
    else {
        panic!("expected a local DryRun result");
    };
    let response = output.response;
    let IotaExecutionStatus::Failure { error } = response.effects.status() else {
        panic!("clever_aborter must abort");
    };
    assert!(error.contains("Element not found in vector"), "{error}");

    Ok(())
}

// `std::hash::sha3_256(b"abc")`, from `std::hash`'s own tests.
#[cfg(not(msim))]
const SHA3_256_OF_ABC: [u8; 32] = [
    0x3a, 0x98, 0x5d, 0xa7, 0x4f, 0xe2, 0x25, 0xb2, 0x04, 0x5c, 0x17, 0x2d, 0x6b, 0xd3, 0x90, 0xbd,
    0x85, 0x5f, 0x08, 0x6e, 0x3e, 0x9d, 0x52, 0x5b, 0x46, 0xbf, 0xe2, 0x45, 0x11, 0x43, 0x15, 0x32,
];

#[cfg(not(msim))]
fn dev_inspect(local: bool) -> TxProcessingArgs {
    TxProcessingArgs {
        dev_inspect: true,
        local,
        ..Default::default()
    }
}

#[cfg(not(msim))]
fn move_call(
    package: ObjectId,
    module: &str,
    function: &str,
    args: Vec<IotaJsonValue>,
    gas: Vec<ObjectId>,
    gas_data: GasDataArgs,
    processing: TxProcessingArgs,
) -> IotaClientCommands {
    IotaClientCommands::Call {
        package,
        module: module.to_string(),
        function: function.to_string(),
        type_args: vec![],
        args,
        payment: PaymentArgs { gas },
        gas_data,
        processing,
    }
}

/// Dev inspect `command` on the node and then locally, returning both
/// results. Everything above it gated `#[cfg(not(msim))]` for the same reason
/// as the dry-run helpers: the local path resolves objects on the calling
/// thread, which needs a real multi-threaded runtime.
#[cfg(not(msim))]
async fn dev_inspect_on_both_backends(
    context: &mut WalletContext,
    command: impl Fn(bool) -> IotaClientCommands,
) -> Result<iota_json_rpc_types::DevInspectResults, anyhow::Error> {
    let node = command(false).execute(context).await?;
    let local = command(true).execute(context).await?;
    let IotaClientCommandResult::DevInspect(node) = node else {
        panic!("expected a node DevInspect result");
    };
    let IotaClientCommandResult::DevInspectLocal(output) = local else {
        panic!("expected a local DevInspect result");
    };
    let local = output.response;
    // The node runs dev inspect over gRPC and the local backend over the Move
    // VM, so their representations differ. Check that both reach the same
    // execution status, then return the local results for the detailed checks.
    let node_success = node
        .executed_transaction()
        .and_then(|executed| executed.effects())
        .and_then(|effects| effects.effects())
        .map(|effects| matches!(effects.status(), iota_sdk_types::ExecutionStatus::Success))
        .unwrap_or(false);
    let local_success = matches!(local.effects.status(), IotaExecutionStatus::Success);
    assert_eq!(
        node_success, local_success,
        "node and local dev inspects disagree on execution success"
    );
    // The node's `--json` dev inspect assembles its results through
    // `simulated_to_dev_inspect_results`, a path the local backend does not
    // exercise. Run it here (a missing read-mask field would fail the
    // conversion) and confirm it agrees on the execution status.
    let node_results =
        iota::executed_transaction_response::simulated_to_dev_inspect_results(&node)?;
    assert_eq!(
        *node_results.effects.status(),
        *local.effects.status(),
        "node and local dev inspects must agree on status in the --json shape"
    );
    Ok(local)
}

// Dev inspects differ from dry runs in what they report, so this compares
// the full results of both backends. A framework call with a return value
// exercises the per-command results; a run that aborts exercises the error
// string and the missing results; a stake request and a package's `init`
// exercise the event type layouts, from the store and from the run's own
// published package.
#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_dev_inspect_matches_node_dev_inspect() -> Result<(), anyhow::Error> {
    let (mut test_cluster, _, rgp, [gas_id, stake_id, _], _, _) = test_cluster_helper().await;
    let context = &mut test_cluster.wallet;

    // No gas coin of its own, so each path funds the run with a coin of its
    // own making. The input is `abc`, whose sha3_256 is known from
    // `std::hash`'s own tests.
    let local = dev_inspect_on_both_backends(context, |local| {
        move_call(
            ObjectId::STD,
            "hash",
            "sha3_256",
            vec![IotaJsonValue::from_str("0x616263").unwrap()],
            vec![],
            GasDataArgs::default(),
            dev_inspect(local),
        )
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);
    // The return value must be the actual hash, which proves the per-command
    // results survived the round trip to both backends.
    let results = local
        .results
        .as_ref()
        .expect("a successful dev inspect must report results");
    let [(bytes, tag)] = results[0].return_values.as_slice() else {
        panic!("expected exactly one return value");
    };
    assert_eq!(tag.as_ref(), "vector<u8>");
    assert_eq!(bcs::from_bytes::<Vec<u8>>(bytes)?, SHA3_256_OF_ABC);

    // A real gas coin and no budget: both backends must fill in the same
    // budget.
    let local = dev_inspect_on_both_backends(context, |local| {
        move_call(
            ObjectId::STD,
            "hash",
            "sha3_256",
            vec![IotaJsonValue::from_str("0x616263").unwrap()],
            vec![gas_id],
            GasDataArgs::default(),
            dev_inspect(local),
        )
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);

    // A run that aborts: the error must read the same either way, and the
    // missing results must be missing either way.
    let package_id = published_package_id(
        &created_by(
            publish("clever_errors", gas_id, rgp, TxProcessingArgs::default()),
            context,
        )
        .await?,
    );
    let local = dev_inspect_on_both_backends(context, |local| {
        move_call(
            package_id,
            "clever_errors",
            "aborter",
            vec![],
            vec![],
            GasDataArgs::default(),
            dev_inspect(local),
        )
    })
    .await?;
    assert!(matches!(
        *local.effects.status(),
        IotaExecutionStatus::Failure { .. }
    ));

    let validator = context
        .get_client()
        .await?
        .governance_api()
        .get_latest_iota_system_state()
        .await?
        .iter_committee_members()
        .next()
        .unwrap()
        .iota_address;
    let local = dev_inspect_on_both_backends(context, |local| {
        move_call(
            ObjectId::SYSTEM,
            "iota_system",
            "request_add_stake",
            vec![
                IotaJsonValue::new(json!(ObjectId::SYSTEM_STATE)).unwrap(),
                IotaJsonValue::new(json!(stake_id)).unwrap(),
                IotaJsonValue::new(json!(validator)).unwrap(),
            ],
            vec![],
            GasDataArgs::default(),
            dev_inspect(local),
        )
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);
    assert_eq!(local.events.data.len(), 1);

    // A dev inspect commits nothing, so the event's type resolves only from
    // the package the run itself publishes.
    let local = dev_inspect_on_both_backends(context, |local| {
        publish("init_event", gas_id, rgp, dev_inspect(local))
    })
    .await?;
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);
    let [event] = local.events.data.as_slice() else {
        panic!("expected the event `init` emits");
    };
    assert_eq!(event.parsed_json, json!({ "value": "42" }));

    Ok(())
}

#[test]
fn local_requires_a_simulation_mode() {
    use clap::{Parser, error::ErrorKind};

    let parse = |flags: &[&str]| {
        let argv = "iota client call --package 0x2 --module m --function f"
            .split_whitespace()
            .chain(flags.iter().copied());
        IotaCommand::try_parse_from(argv).map(|_| ())
    };
    assert_eq!(
        parse(&["--local"]).unwrap_err().kind(),
        ErrorKind::MissingRequiredArgument
    );
    for flags in [
        &["--local", "--dry-run"][..],
        &["--local", "--dev-inspect"],
        &["--dry-run", "--dev-inspect"],
    ] {
        assert!(parse(flags).is_ok(), "{flags:?}");
    }
}

// The PTB command reaches the local path through its own parser rather than
// clap, so the guards on `--local` are checked here rather than by clap.
#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ptb_local_dry_run() -> Result<(), anyhow::Error> {
    let (mut test_cluster, _, rgp, _, _, _) = test_cluster_helper().await;
    let context = &mut test_cluster.wallet;

    // One recipient for every run, so the transactions only differ in how
    // they are simulated.
    let recipient = Address::random();
    let ptb = |extra: &str| {
        let args = shlex::split(&format!(
            "--split-coins gas [1000] --assign coins --transfer-objects [coins.0] @{recipient} \
             --gas-budget {} {extra}",
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        ))
        .unwrap();
        iota::client_ptb::ptb::PTB {
            args,
            display: HashSet::new(),
        }
    };

    let PTBCommandResult::CommandResult(node_result) = ptb("--dry-run").execute(context).await?
    else {
        panic!("expected a dry-run result");
    };
    let PTBCommandResult::CommandResult(local_result) =
        ptb("--dry-run --local").execute(context).await?
    else {
        panic!("expected a dry-run result");
    };
    let (
        IotaClientCommandResult::DryRun(DryRunResult {
            simulated: node, ..
        }),
        IotaClientCommandResult::DryRunLocal(local_output),
    ) = (*node_result, *local_result)
    else {
        panic!("expected DryRun results");
    };
    let local = local_output.response;
    let node_success = node
        .executed_transaction()
        .and_then(|executed| executed.effects())
        .and_then(|effects| effects.effects())
        .map(|effects| matches!(effects.status(), iota_sdk_types::ExecutionStatus::Success))
        .unwrap_or(false);
    assert!(node_success, "node dry run must succeed");
    assert_eq!(*local.effects.status(), IotaExecutionStatus::Success);

    // The parser accepts --local anywhere; the command only takes it with a
    // simulation mode.
    let Err(err) = ptb("--local").execute(context).await else {
        panic!("--local alone must be rejected");
    };
    assert!(err.to_string().contains("--local"), "{err}");

    Ok(())
}

// The same PTB dev inspects on both backends: the Move call's return value
// must survive both paths unchanged.
#[cfg(not(msim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ptb_local_dev_inspect_matches_node_dev_inspect() -> Result<(), anyhow::Error> {
    let (mut test_cluster, _, _, _, _, _) = test_cluster_helper().await;
    let context = &mut test_cluster.wallet;

    let ptb = |extra: &str| {
        let args = shlex::split(&format!(
            "--assign hello_option \"some('Hello')\" \
             --move-call std::option::borrow <std::string::String> hello_option {extra}"
        ))
        .unwrap();
        iota::client_ptb::ptb::PTB {
            args,
            display: HashSet::new(),
        }
    };

    let PTBCommandResult::DevInspect(node) = ptb("--dev-inspect").execute(context).await? else {
        panic!("expected a dev-inspect result");
    };
    let PTBCommandResult::DevInspectLocal(local) =
        ptb("--dev-inspect --local").execute(context).await?
    else {
        panic!("expected a local dev-inspect result");
    };
    let node_success = node
        .executed_transaction()
        .and_then(|executed| executed.effects())
        .and_then(|effects| effects.effects())
        .map(|effects| matches!(effects.status(), iota_sdk_types::ExecutionStatus::Success))
        .unwrap_or(false);
    assert!(node_success, "node dev inspect must succeed");
    assert!(local.local);

    let results = local
        .response
        .results
        .as_ref()
        .expect("a successful dev inspect must report results");
    assert!(results.iter().any(|res| {
        res.return_values.iter().any(|(bytes, tag)| {
            tag.as_ref() == "0x1::string::String" && bytes == &[5, 72, 101, 108, 108, 111]
        })
    }));

    Ok(())
}

async fn test_cluster_helper() -> (
    TestCluster,
    IotaClient,
    u64,
    [ObjectId; 3],
    [KeyIdentity; 2],
    [Address; 2],
) {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address1 = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await.unwrap();
    let object_refs = client
        .read_api()
        .get_owned_objects(
            address1,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::full_content(),
            )),
            None,
            None,
        )
        .await
        .unwrap();

    let object_id1 = object_refs
        .data
        .first()
        .unwrap()
        .object()
        .unwrap()
        .object_id;
    let object_id2 = object_refs.data.get(1).unwrap().object().unwrap().object_id;
    let object_id3 = object_refs.data.get(2).unwrap().object().unwrap().object_id;
    let address2 = Address::random();
    let address3 = Address::random();
    let recipient1 = KeyIdentity::Address(address2);
    let recipient2 = KeyIdentity::Address(address3);

    (
        test_cluster,
        client,
        rgp,
        [object_id1, object_id2, object_id3],
        [recipient1, recipient2],
        [address2, address3],
    )
}

#[sim_test]
async fn test_pay() -> Result<(), anyhow::Error> {
    let (mut test_cluster, client, rgp, objects, recipients, addresses) =
        test_cluster_helper().await;
    let (object_id1, object_id2, object_id3) = (objects[0], objects[1], objects[2]);
    let (recipient1, recipient2) = (&recipients[0], &recipients[1]);
    let (address2, address3) = (addresses[0], addresses[1]);
    let context = &mut test_cluster.wallet;
    let pay = IotaClientCommands::Pay {
        input_coins: vec![object_id1, object_id2],
        recipients: vec![recipient1.clone(), recipient2.clone()],
        amounts: vec![5000, 10000],
        payment: PaymentArgs {
            gas: vec![object_id1],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    // we passed the gas object to be one of the input coins, which should fail
    assert!(pay.is_err());

    let amounts = [5000, 10000];
    // we expect this to be the gas coin used
    let pay = IotaClientCommands::Pay {
        input_coins: vec![object_id1, object_id2],
        recipients: vec![recipient1.clone(), recipient2.clone()],
        amounts: amounts.into(),
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Pay command takes the input coins and transfers the given amounts from each
    // input coin (in order) to the recipients
    // this test checks if the recipients have received the objects, and if the gas
    // object used is the right one (not one of the input coins, and in this
    // setup it's the 3rd coin of sender) we also check if the balances are
    // right!
    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = pay
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        // check tx status
        assert!(response.status_ok().unwrap());
        // check gas coin used
        assert_eq!(
            response.effects.as_ref().unwrap().gas_object().object_id(),
            object_id3
        );
        let objs_refs = client
            .read_api()
            .get_owned_objects(
                address2,
                Some(IotaObjectResponseQuery::new_with_options(
                    IotaObjectDataOptions::full_content(),
                )),
                None,
                None,
            )
            .await?;
        assert!(!objs_refs.has_next_page);
        assert_eq!(objs_refs.data.len(), 1);
        assert_eq!(
            client
                .coin_read_api()
                .get_balance(address2, None)
                .await?
                .total_balance,
            amounts[0] as u128
        );
        let objs_refs = client
            .read_api()
            .get_owned_objects(
                address3,
                Some(IotaObjectResponseQuery::new_with_options(
                    IotaObjectDataOptions::full_content(),
                )),
                None,
                None,
            )
            .await?;
        assert!(response.status_ok().unwrap());
        assert!(!objs_refs.has_next_page);
        assert_eq!(objs_refs.data.len(), 1);
        assert_eq!(
            client
                .coin_read_api()
                .get_balance(address3, None)
                .await?
                .total_balance,
            amounts[1] as u128
        );
    } else {
        panic!("Pay test failed");
    }

    Ok(())
}

#[sim_test]
async fn test_pay_iota() -> Result<(), anyhow::Error> {
    let (mut test_cluster, client, rgp, objects, recipients, addresses) =
        test_cluster_helper().await;
    let (object_id1, object_id2) = (objects[0], objects[1]);
    let (recipient1, recipient2) = (&recipients[0], &recipients[1]);
    let (address2, address3) = (addresses[0], addresses[1]);
    let context = &mut test_cluster.wallet;
    let amounts = [1000, 5000];
    let pay_iota = IotaClientCommands::PayIota {
        input_coins: Some(vec![object_id1, object_id2]),
        recipients: vec![recipient1.clone(), recipient2.clone()],
        amounts: amounts.into(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // pay iota takes the input coins and transfers from each of them (in order) the
    // amounts to the respective recipients.
    // check if each recipient has one object, if the tx status is success,
    // and if the gas object used was the first object in the input coins
    // we also check if the balances of each recipient are right!
    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = pay_iota
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert!(response.status_ok().unwrap());
        // check gas coin used
        assert_eq!(
            response.effects.as_ref().unwrap().gas_object().object_id(),
            object_id1
        );
        let objs_refs = client
            .read_api()
            .get_owned_objects(
                address2,
                Some(IotaObjectResponseQuery::new_with_options(
                    IotaObjectDataOptions::full_content(),
                )),
                None,
                None,
            )
            .await?;
        assert!(!objs_refs.has_next_page);
        assert_eq!(objs_refs.data.len(), 1);
        assert_eq!(
            client
                .coin_read_api()
                .get_balance(address2, None)
                .await?
                .total_balance,
            amounts[0] as u128
        );
        let objs_refs = client
            .read_api()
            .get_owned_objects(
                address3,
                Some(IotaObjectResponseQuery::new_with_options(
                    IotaObjectDataOptions::full_content(),
                )),
                None,
                None,
            )
            .await?;
        assert!(response.status_ok().unwrap());
        assert!(!objs_refs.has_next_page);
        assert_eq!(objs_refs.data.len(), 1);
        assert_eq!(
            client
                .coin_read_api()
                .get_balance(address3, None)
                .await?
                .total_balance,
            amounts[1] as u128
        );
    } else {
        panic!("PayIota test failed");
    }
    Ok(())
}

#[sim_test]
async fn test_pay_all_iota() -> Result<(), anyhow::Error> {
    let (mut test_cluster, client, rgp, objects, recipients, addresses) =
        test_cluster_helper().await;
    let (object_id1, object_id2) = (objects[0], objects[1]);
    let recipient1 = &recipients[0];
    let address2 = addresses[0];
    let context = &mut test_cluster.wallet;
    let pay_all_iota = IotaClientCommands::PayAllIota {
        input_coins: vec![object_id1, object_id2],
        recipient: recipient1.clone(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // pay all iota will take the input coins and smash them into one coin and
    // transfer that coin to the recipient, so we check that the recipient has
    // one object, if the tx status is success, and if the gas object used was
    // the first object in the input coins
    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = pay_all_iota
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        let objs_refs = client
            .read_api()
            .get_owned_objects(
                address2,
                Some(IotaObjectResponseQuery::new_with_options(
                    IotaObjectDataOptions::full_content(),
                )),
                None,
                None,
            )
            .await?;
        assert!(response.status_ok().unwrap());
        assert!(!objs_refs.has_next_page);
        assert_eq!(objs_refs.data.len(), 1);
        assert_eq!(
            response.effects.unwrap().gas_object().object_id(),
            object_id1
        );
    } else {
        panic!("PayAllIota test failed");
    }

    Ok(())
}

#[sim_test]
async fn test_transfer() -> Result<(), anyhow::Error> {
    let (mut test_cluster, client, rgp, objects, recipients, addresses) =
        test_cluster_helper().await;
    let (object_id1, object_id2) = (objects[0], objects[1]);
    let recipient1 = &recipients[0];
    let address2 = addresses[0];
    let context = &mut test_cluster.wallet;
    let transfer = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(address2),
        object_id: object_id1,
        payment: PaymentArgs {
            gas: vec![object_id1],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    // passed the gas object to be the object to transfer, which should fail
    assert!(transfer.is_err());

    let transfer = IotaClientCommands::Transfer {
        to: recipient1.clone(),
        object_id: object_id1,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;
    // transfer command will transfer the object_id1 to address2, and use object_id2
    // as gas we check if object1 is owned by address 2 and if the gas object
    // used is object_id2
    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = transfer
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert!(response.status_ok().unwrap());
        assert_eq!(
            response.effects.as_ref().unwrap().gas_object().object_id(),
            object_id2
        );
        let objs_refs = client
            .read_api()
            .get_owned_objects(
                address2,
                Some(IotaObjectResponseQuery::new_with_options(
                    IotaObjectDataOptions::full_content(),
                )),
                None,
                None,
            )
            .await?;
        assert!(!objs_refs.has_next_page);
        assert_eq!(objs_refs.data.len(), 1);
        assert_eq!(
            objs_refs.data.first().unwrap().object().unwrap().object_id,
            object_id1
        );
    } else {
        panic!("Transfer test failed");
    }
    Ok(())
}

#[sim_test]
async fn test_transfer_gas_smash() -> Result<(), anyhow::Error> {
    // Like `test_transfer` but using multiple gas objects.
    let (mut test_cluster, client, rgp, objects, recipients, addresses) =
        test_cluster_helper().await;
    let (object_id0, object_id1, object_id2) = (objects[0], objects[1], objects[2]);
    let recipient1 = &recipients[0];
    let address2 = addresses[0];
    let context = &mut test_cluster.wallet;
    let transfer = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(address2),
        object_id: object_id1,
        payment: PaymentArgs {
            gas: vec![object_id0, object_id1],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await;

    // Overlap between the object being transferred and the gas objects should fail.
    assert!(transfer.is_err());

    let transfer = IotaClientCommands::Transfer {
        to: recipient1.clone(),
        object_id: object_id2,
        payment: PaymentArgs {
            gas: vec![object_id0, object_id1],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // transfer command will transfer the object_id2 to address2, and use
    // object_id0, and object_id1 as gas we check if object1 is owned by address
    // 2 and the gas object used.
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = transfer
    else {
        panic!("Transfer test failed");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");

    assert!(response.status_ok().unwrap());
    assert_eq!(
        response.effects.as_ref().unwrap().gas_object().object_id(),
        object_id0
    );
    let objs_refs = client
        .read_api()
        .get_owned_objects(
            address2,
            Some(IotaObjectResponseQuery::new_with_options(
                IotaObjectDataOptions::full_content(),
            )),
            None,
            None,
        )
        .await?;
    assert!(!objs_refs.has_next_page);
    assert_eq!(objs_refs.data.len(), 1);
    assert_eq!(
        objs_refs.data.first().unwrap().object().unwrap().object_id,
        object_id2
    );

    Ok(())
}

#[sim_test]
async fn test_transfer_sponsored() -> Result<(), anyhow::Error> {
    // Like `test_transfer` but the gas is sponsored by the recipient.
    let (mut cluster, _, rgp, o, _, _) = test_cluster_helper().await;
    let a0 = cluster.get_address_0();
    let a1 = cluster.get_address_1();
    let context = &mut cluster.wallet;

    // A0 sends O1 to A1
    let transfer = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(a1),
        object_id: o[1],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = transfer
    else {
        panic!("Failed to set-up test")
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");

    assert_eq!(response.status_ok(), Some(true));

    // A1 sends 01 back to A0, but sponsored by A0.
    let transfer_back = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(a0),
        object_id: o[1],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            gas_sponsor: Some(a0),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = transfer_back
    else {
        panic!("Failed to run sponsored transfer")
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");

    let Some(tx) = &response.transaction else {
        panic!("TransactionBlock response should contain a transaction");
    };

    assert_eq!(response.status_ok(), Some(true));
    assert_eq!(tx.data.gas_data().owner, a0);
    assert_eq!(tx.data.sender(), &a1);

    Ok(())
}

#[sim_test]
async fn test_transfer_serialized_data() -> Result<(), anyhow::Error> {
    // Like `test_transfer` but the transaction is pre-generated and serialized into
    // a Base64 string containing a Base64-encoded Transaction.
    let (mut cluster, client, rgp, o, _, a) = test_cluster_helper().await;
    let context = &mut cluster.wallet;

    // Build the transaction without running it.
    let transfer = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(a[1]),
        object_id: o[0],
        payment: PaymentArgs { gas: vec![o[1]] },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs {
            serialize_unsigned_transaction: true,
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::SerializedUnsignedTransaction(tx_data) = transfer else {
        panic!("Expected SerializedUnsignedTransaction result");
    };

    let tx_bytes = tx_data.to_base64();
    let transfer_serialized = IotaClientCommands::SerializedTx {
        tx_bytes,
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = transfer_serialized
    else {
        panic!("Expected TransactionBlock result");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");

    let Some(effects) = &response.effects else {
        panic!("TransactionBlock response should contain effects");
    };

    assert!(effects.status().is_ok());
    assert_eq!(effects.gas_object().object_id(), o[1]);

    let a1_objs = client
        .read_api()
        .get_owned_objects(a[1], None, None, None)
        .await?;

    assert!(!a1_objs.has_next_page);

    let page = a1_objs.data;
    assert_eq!(page.len(), 1);
    assert_eq!(page.first().unwrap().object().unwrap().object_id, o[0]);

    Ok(())
}

#[sim_test]
async fn test_transfer_serialized_kind() -> Result<(), anyhow::Error> {
    // Like `test_transfer` but the transaction is pre-generated and serialized into
    // a Base64 string containing a Base64-encoded TransactionKind.
    let (mut cluster, client, rgp, o, _, a) = test_cluster_helper().await;
    let context = &mut cluster.wallet;

    // Build the transaction without running it.
    let transfer = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(a[1]),
        object_id: o[0],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs::default(),
        processing: TxProcessingArgs {
            serialize_unsigned_transaction: true,
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::SerializedUnsignedTransaction(tx_data) = transfer else {
        panic!("Expected SerializedUnsignedTransaction result");
    };

    let tx_bytes = tx_data.kind().to_base64();
    let transfer_serialized = IotaClientCommands::SerializedTxKind {
        tx_bytes,
        payment: PaymentArgs { gas: vec![o[1]] },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = transfer_serialized
    else {
        panic!("Expected TransactionBlock result");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");

    let Some(effects) = &response.effects else {
        panic!("TransactionBlock response should contain effects");
    };

    assert!(effects.status().is_ok());
    assert_eq!(effects.gas_object().object_id(), o[1]);

    let a1_objs = client
        .read_api()
        .get_owned_objects(a[1], None, None, None)
        .await?;

    assert!(!a1_objs.has_next_page);

    let page = a1_objs.data;
    assert_eq!(page.len(), 1);
    assert_eq!(page.first().unwrap().object().unwrap().object_id, o[0]);

    Ok(())
}

#[sim_test]
async fn test_gas_estimation() -> Result<(), anyhow::Error> {
    let (mut test_cluster, client, rgp, objects, _, addresses) = test_cluster_helper().await;
    let object_id1 = objects[0];
    let address2 = addresses[0];
    let context = &mut test_cluster.wallet;
    let amount = 1000;
    let sender = context.active_address().unwrap();
    let tx_builder = client.transaction_builder();
    let tx_kind = tx_builder.transfer_iota_tx_kind(address2, Some(amount));
    let gas_estimate = estimate_gas_budget(context, sender, tx_kind, rgp, vec![], None).await;
    assert!(gas_estimate.is_ok());

    let pay_iota_cmd = IotaClientCommands::PayIota {
        recipients: vec![KeyIdentity::Address(address2)],
        input_coins: Some(vec![object_id1]),
        amounts: vec![amount],
        gas_data: GasDataArgs::default(),
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await
    .unwrap();
    if let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        ..
    }) = pay_iota_cmd
    {
        let response =
            iota::executed_transaction_response::executed_transaction_to_response(&executed)
                .expect("converting executed transaction");
        assert!(response.status_ok().unwrap());
        let gas_used = response.effects.as_ref().unwrap().gas_object().object_id();
        assert_eq!(gas_used, object_id1);
        assert!(
            response
                .effects
                .as_ref()
                .unwrap()
                .gas_cost_summary()
                .gas_used()
                <= gas_estimate.unwrap()
        );
    } else {
        panic!("PayIota failed in gas estimation test");
    }
    Ok(())
}

#[sim_test]
async fn test_clever_errors() -> Result<(), anyhow::Error> {
    // Publish the package
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    // Check log output contains all object ids.
    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("clever_errors");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path: package_path.clone(),
        build_config,
        skip_dependency_verification: false,
        verify_deps: true,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Print it out to CLI/logs
    resp.print(true);

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = resp
    else {
        unreachable!("Invalid response");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");

    let IotaTransactionBlockEffects::V1(effects) = response.effects.unwrap();

    assert!(effects.status.is_ok());
    assert_eq!(effects.gas_object().object_id(), gas_obj_id);
    let package = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Immutable))
        .unwrap();

    let elide_transaction_digest = |s: String| -> String {
        let mut x = s.splitn(5, '\'').collect::<Vec<_>>();
        x[1] = "ELIDED_TRANSACTION_DIGEST";
        let tmp = format!("ELIDED_ADDRESS{}", &x[3][66..]);
        x[3] = &tmp;
        x.join("'")
    };

    // Normal abort
    let non_clever_abort = IotaClientCommands::Call {
        package: package.reference.object_id,
        module: "clever_errors".to_string(),
        function: "aborter".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await
    .unwrap_err();

    // Line-only abort
    let line_only_abort = IotaClientCommands::Call {
        package: package.reference.object_id,
        module: "clever_errors".to_string(),
        function: "aborter_line_no".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await
    .unwrap_err();

    // Full clever error with utf-8 string
    let clever_error_utf8 = IotaClientCommands::Call {
        package: package.reference.object_id,
        module: "clever_errors".to_string(),
        function: "clever_aborter".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await
    .unwrap_err();

    // Full clever error with non-utf-8 string
    let clever_error_non_utf8 = IotaClientCommands::Call {
        package: package.reference.object_id,
        module: "clever_errors".to_string(),
        function: "clever_aborter_not_a_string".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await
    .unwrap_err();

    // Clever error with an error code
    let clever_error_with_code = IotaClientCommands::Call {
        package: package.reference.object_id,
        module: "clever_errors".to_string(),
        function: "clever_aborter_with_code".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await
    .unwrap_err();

    let error_string = format!(
        "Non-clever-abort\n---\n{}\n---\nLine-only-abort\n---\n{}\n---\nClever-error-utf8\n---\n{}\n---\nClever-error-non-utf8\n---\n{}\n---\n\nClever-error-with-code\n---\n{}\n---\n",
        elide_transaction_digest(non_clever_abort.to_string()),
        elide_transaction_digest(line_only_abort.to_string()),
        elide_transaction_digest(clever_error_utf8.to_string()),
        elide_transaction_digest(clever_error_non_utf8.to_string()),
        elide_transaction_digest(clever_error_with_code.to_string())
    );

    insta::assert_snapshot!(error_string);
    Ok(())
}

#[sim_test]
async fn test_balance() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;

    let context = &mut test_cluster.wallet;

    let balance_result = IotaClientCommands::Balance {
        address: None,
        coin_type: None,
        with_coins: false,
    }
    .execute(context)
    .await?;

    if let IotaClientCommandResult::Balance(ordered_coins_iota_first, with_coins) = balance_result {
        // The address has by default one coin object
        assert_eq!(ordered_coins_iota_first.len(), 1);
        assert!(!with_coins, "response should be without coins");
    } else {
        unreachable!("Invalid response");
    }

    Ok(())
}

#[sim_test]
async fn test_faucet() -> Result<(), anyhow::Error> {
    let test_cluster = TestClusterBuilder::new()
        .with_fullnode_rpc_port(9000)
        .build()
        .await;

    let fullnode_grpc_url = test_cluster.grpc_url();
    let context = test_cluster.wallet;

    let tmp_dir = iota_common::tempdir();
    let prom_registry = prometheus_filtered::Registry::new();
    let config = iota_faucet::FaucetConfig {
        fullnode_grpc_url,
        ..Default::default()
    };

    let prometheus_registry = prometheus_filtered::Registry::new();
    let app_state = std::sync::Arc::new(iota_faucet::AppState {
        faucet: iota_faucet::SimpleFaucet::new(
            context,
            &prometheus_registry,
            &tmp_dir.path().join("faucet.wal"),
            config.clone(),
        )
        .await
        .unwrap(),
        config,
    });
    tokio::spawn(async move { iota_faucet::start_faucet(app_state, 10, &prom_registry).await });

    // Wait for the faucet to be up
    sleep(Duration::from_secs(1)).await;
    let wallet_config = test_cluster.swarm.dir().join(IOTA_CLIENT_CONFIG);
    let mut context = WalletContext::new(&wallet_config)?;

    let address = Address::random();

    let faucet_result = IotaClientCommands::Faucet {
        address: Some(KeyIdentity::Address(address)),
        url: Some("http://127.0.0.1:5003/gas".to_string()),
    }
    .execute(&mut context)
    .await?;

    if let IotaClientCommandResult::NoOutput = faucet_result {
    } else {
        unreachable!("Invalid response");
    };

    sleep(Duration::from_secs(5)).await;

    let gas_objects_after = context
        .get_gas_objects_owned_by_address(address, None)
        .await
        .unwrap()
        .len();
    assert_eq!(gas_objects_after, 1);

    Ok(())
}

#[sim_test]
async fn test_faucet_batch() -> Result<(), anyhow::Error> {
    let test_cluster = TestClusterBuilder::new()
        .with_fullnode_rpc_port(9000)
        .build()
        .await;

    let fullnode_grpc_url = test_cluster.grpc_url();
    let context = test_cluster.wallet;

    let tmp_dir = iota_common::tempdir();
    let prom_registry = prometheus_filtered::Registry::new();
    let config = iota_faucet::FaucetConfig {
        batch_enabled: true,
        fullnode_grpc_url,
        ..Default::default()
    };

    let prometheus_registry = prometheus_filtered::Registry::new();
    let app_state = std::sync::Arc::new(iota_faucet::AppState {
        faucet: iota_faucet::SimpleFaucet::new(
            context,
            &prometheus_registry,
            &tmp_dir.path().join("faucet.wal"),
            config.clone(),
        )
        .await
        .unwrap(),
        config,
    });
    tokio::spawn(async move { iota_faucet::start_faucet(app_state, 10, &prom_registry).await });

    // Wait for the faucet to be up
    sleep(Duration::from_secs(1)).await;
    let wallet_config = test_cluster.swarm.dir().join(IOTA_CLIENT_CONFIG);
    let mut context = WalletContext::new(&wallet_config)?;

    let address_1 = Address::random();
    let address_2 = Address::random();
    let address_3 = Address::random();

    assert_ne!(address_1, address_2);
    assert_ne!(address_1, address_3);
    assert_ne!(address_2, address_3);

    for address in [address_1, address_2, address_3].iter() {
        let gas_objects_after = context
            .get_gas_objects_owned_by_address(*address, None)
            .await
            .unwrap()
            .len();
        assert_eq!(gas_objects_after, 0);
    }

    for address in [address_1, address_2, address_3].iter() {
        let faucet_result = IotaClientCommands::Faucet {
            address: Some(KeyIdentity::Address(*address)),
            url: Some("http://127.0.0.1:5003/v1/gas".to_string()),
        }
        .execute(&mut context)
        .await?;

        if let IotaClientCommandResult::NoOutput = faucet_result {
        } else {
            unreachable!("Invalid response");
        };
    }

    // we need to wait a minimum of 10 seconds for gathering the batch + some time
    // for transaction to be sequenced
    sleep(Duration::from_secs(15)).await;

    for address in [address_1, address_2, address_3].iter() {
        let gas_objects_after = context
            .get_gas_objects_owned_by_address(*address, None)
            .await
            .unwrap()
            .len();
        assert_eq!(gas_objects_after, 1);
    }

    // try with a new batch
    let address_4 = Address::random();
    let address_5 = Address::random();
    let address_6 = Address::random();

    assert_ne!(address_4, address_5);
    assert_ne!(address_4, address_6);
    assert_ne!(address_5, address_6);

    for address in [address_4, address_5, address_6].iter() {
        let gas_objects_after = context
            .get_gas_objects_owned_by_address(*address, None)
            .await
            .unwrap()
            .len();
        assert_eq!(gas_objects_after, 0);
    }

    for address in [address_4, address_5, address_6].iter() {
        let faucet_result = IotaClientCommands::Faucet {
            address: Some(KeyIdentity::Address(*address)),
            url: Some("http://127.0.0.1:5003/v1/gas".to_string()),
        }
        .execute(&mut context)
        .await?;

        if let IotaClientCommandResult::NoOutput = faucet_result {
        } else {
            unreachable!("Invalid response");
        };
    }

    // we need to wait a minimum of 10 seconds for gathering the batch + some time
    // for transaction to be sequenced
    sleep(Duration::from_secs(15)).await;

    for address in [address_4, address_5, address_6].iter() {
        let gas_objects_after = context
            .get_gas_objects_owned_by_address(*address, None)
            .await
            .unwrap()
            .len();
        assert_eq!(gas_objects_after, 1);
    }

    Ok(())
}

#[sim_test]
async fn test_faucet_batch_concurrent_requests() -> Result<(), anyhow::Error> {
    let test_cluster = TestClusterBuilder::new()
        .with_fullnode_rpc_port(9000)
        .build()
        .await;

    let fullnode_grpc_url = test_cluster.grpc_url();
    let context = test_cluster.wallet;

    let tmp_dir = iota_common::tempdir();
    let prom_registry = prometheus_filtered::Registry::new();
    let config = iota_faucet::FaucetConfig {
        batch_enabled: true,
        fullnode_grpc_url,
        ..Default::default()
    };

    let prometheus_registry = prometheus_filtered::Registry::new();
    let app_state = std::sync::Arc::new(iota_faucet::AppState {
        faucet: iota_faucet::SimpleFaucet::new(
            context,
            &prometheus_registry,
            &tmp_dir.path().join("faucet.wal"),
            config.clone(),
        )
        .await
        .unwrap(),
        config,
    });
    tokio::spawn(async move { iota_faucet::start_faucet(app_state, 10, &prom_registry).await });

    // Wait for the faucet to be up
    sleep(Duration::from_secs(1)).await;

    let wallet_config = test_cluster.swarm.dir().join(IOTA_CLIENT_CONFIG);
    let context = WalletContext::new(&wallet_config)?; // Use immutable context

    // Generate multiple addresses
    let addresses: Vec<_> = (0..6).map(|_| Address::random()).collect::<Vec<Address>>();

    // Ensure all addresses have zero gas objects initially
    for address in &addresses {
        assert_eq!(
            context
                .get_gas_objects_owned_by_address(*address, None)
                .await
                .unwrap()
                .len(),
            0
        );
    }

    // First batch: send faucet requests concurrently for all addresses
    let first_batch_results: Vec<_> = futures::future::join_all(addresses.iter().map(|address| {
        let wallet_config = wallet_config.clone();
        async move {
            let mut context = WalletContext::new(&wallet_config)?; // Use mutable context (for faucet requests)
            IotaClientCommands::Faucet {
                address: Some(KeyIdentity::Address(*address)),
                url: Some("http://127.0.0.1:5003/v1/gas".to_string()),
            }
            .execute(&mut context)
            .await
        }
    }))
    .await;

    // Ensure all results are `NoOutput` indicating requests were batched
    for result in first_batch_results {
        assert!(matches!(result, Ok(IotaClientCommandResult::NoOutput)));
    }

    // Wait for the first batch to complete
    sleep(Duration::from_secs(15)).await;

    // Validate gas objects after the first batch
    for address in &addresses {
        assert_eq!(
            context
                .get_gas_objects_owned_by_address(*address, None)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    // Second batch: send faucet requests again for all addresses
    let second_batch_results: Vec<_> = futures::future::join_all(addresses.iter().map(|address| {
        let wallet_config = wallet_config.clone();
        async move {
            let mut context = WalletContext::new(&wallet_config)?; // Use mutable context
            IotaClientCommands::Faucet {
                address: Some(KeyIdentity::Address(*address)),
                url: Some("http://127.0.0.1:5003/v1/gas".to_string()),
            }
            .execute(&mut context)
            .await
        }
    }))
    .await;

    // Ensure all results are `NoOutput` for the second batch
    for result in second_batch_results {
        assert!(matches!(result, Ok(IotaClientCommandResult::NoOutput)));
    }

    // Wait for the second batch to complete
    sleep(Duration::from_secs(15)).await;

    // Validate gas objects after the second batch
    for address in &addresses {
        assert_eq!(
            context
                .get_gas_objects_owned_by_address(*address, None)
                .await
                .unwrap()
                .len(),
            2
        );
    }

    Ok(())
}

#[tokio::test]
async fn test_move_new() -> Result<(), anyhow::Error> {
    let current_dir = std::env::current_dir()?;
    let package_name = "test_move_new";
    IotaCommand::Move {
        package_path: None,
        config: IotaEnvConfig {
            config: None,
            env: None,
        },
        build_config: move_package::BuildConfig::default(),
        cmd: iota_move::Command::New(iota_move::new::New {
            new: move_cli::base::new::New {
                name: package_name.to_string(),
            },
        }),
    }
    .execute()
    .await?;

    // Get all the new file names
    let files = read_dir(package_name)?
        .flat_map(|r| r.map(|file| file.file_name().to_str().unwrap().to_owned()))
        .collect::<Vec<_>>();

    assert_eq!(4, files.len());
    for name in ["sources", "tests", "Move.toml", ".gitignore"] {
        assert!(files.contains(&name.to_string()));
    }
    assert!(std::path::Path::new(&format!("{package_name}/sources/{package_name}.move")).exists());
    assert!(
        std::path::Path::new(&format!("{package_name}/tests/{package_name}_tests.move")).exists()
    );

    // Test if the generated files are valid to build a package
    IotaCommand::Move {
        package_path: Some(package_name.parse()?),
        config: IotaEnvConfig {
            config: None,
            env: None,
        },
        build_config: move_package::BuildConfig::default(),
        cmd: iota_move::Command::Build(iota_move::build::Build {
            chain_id: None,
            ignore_chain: false,
            dump_bytecode_as_base64: false,
            generate_struct_layouts: false,
            with_unpublished_dependencies: false,
            package_info: false,
            protocol_build_config_args: Default::default(),
        }),
    }
    .execute()
    .await?;

    // iota_move::Command::Build changes the current dir, so we have to switch back
    // here
    std::env::set_current_dir(&current_dir)?;

    IotaCommand::Move {
        package_path: Some(package_name.parse()?),
        config: IotaEnvConfig {
            config: None,
            env: None,
        },
        build_config: move_package::BuildConfig::default(),
        cmd: iota_move::Command::Test(iota_move::unit_test::Test {
            test: move_cli::base::test::Test {
                compute_coverage: false,
                filter: None,
                gas_limit: None,
                list: false,
                num_threads: 1,
                report_statistics: None,
                verbose_mode: false,
                seed: None,
                rand_num_iters: None,
                trace_execution: None,
            },
        }),
    }
    .execute()
    .await?;

    // iota_move::Command::Test changes the current dir, so we have to switch back
    // here
    std::env::set_current_dir(current_dir)?;
    std::fs::remove_dir_all(package_name)?;
    Ok(())
}

/// Render the human-readable display of an `ExecutedTransaction` result,
/// honoring the `--display` sections it carries.
fn render_display_sections(result: &IotaClientCommandResult) -> String {
    let IotaClientCommandResult::ExecutedTransaction(out) = result else {
        panic!("Expected ExecutedTransaction response");
    };
    iota::displays::ExecutedTransactionDisplay {
        executed: out.executed.as_ref(),
        sections: &out.sections,
    }
    .to_string()
}

#[sim_test]
async fn test_call_command_display_args() -> Result<(), anyhow::Error> {
    // Publish the package
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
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
        .await?
        .data;

    let gas_obj_id = object_refs.first().unwrap().object().unwrap().object_id;

    // Provide path to well formed package sources
    let mut package_path = PathBuf::from(TEST_DATA_DIR);
    package_path.push("dummy_modules_upgrade");
    let build_config = BuildConfig::new_for_testing().config;
    let resp = IotaClientCommands::Publish {
        package_path: package_path.clone(),
        build_config,
        skip_dependency_verification: false,
        verify_deps: false,
        with_unpublished_dependencies: false,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = resp
    else {
        panic!("Expected ExecutedTransaction response");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    let effects = response.effects.unwrap();

    let package = effects
        .created()
        .iter()
        .find(|refe| matches!(refe.owner, Owner::Immutable))
        .unwrap();

    let start_call_result = IotaClientCommands::Call {
        package: package.reference.object_id,
        module: "trusted_coin".to_string(),
        function: "f".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs {
            display: HashSet::from([DisplayOption::BalanceChanges]),
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    // `--display balance_changes` renders only the Balance Changes section.
    let rendered = render_display_sections(&start_call_result);
    assert!(rendered.contains("Balance Changes"));
    assert!(!rendered.contains("Transaction Data"));
    assert!(!rendered.contains("Transaction Effects"));
    assert!(!rendered.contains("Object Changes"));

    // Make another call, this time with multiple display args
    let start_call_result = IotaClientCommands::Call {
        package: package.reference.object_id,
        module: "trusted_coin".to_string(),
        function: "f".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs {
            display: HashSet::from([
                DisplayOption::BalanceChanges,
                DisplayOption::Effects,
                DisplayOption::ObjectChanges,
            ]),
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    start_call_result.print(true);

    // The three selected sections render; the unselected Transaction Data
    // (input) section does not.
    let rendered = render_display_sections(&start_call_result);
    assert!(rendered.contains("Balance Changes"));
    assert!(rendered.contains("Transaction Effects"));
    assert!(rendered.contains("Object Changes"));
    assert!(!rendered.contains("Transaction Data"));

    // Make another call, this time without display args. This should return the
    // full response
    let start_call_result = IotaClientCommands::Call {
        package: package.reference.object_id,
        module: "trusted_coin".to_string(),
        function: "f".to_string(),
        type_args: vec![],
        args: vec![],
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_PUBLISH),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // The default `--display` renders every section, including Transaction Data.
    let rendered = render_display_sections(&start_call_result);
    assert!(rendered.contains("Transaction Data"));
    assert!(rendered.contains("Transaction Effects"));
    assert!(rendered.contains("Object Changes"));
    assert!(rendered.contains("Balance Changes"));

    Ok(())
}

#[sim_test]
async fn test_ptb_dev_inspect() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let context = &mut test_cluster.wallet;

    let publish_ptb_string = r#"
        --assign hello_option "some('Hello')" \
        --move-call std::option::borrow "<std::string::String>" hello_option \
        --dev-inspect
        "#;
    let args = shlex::split(publish_ptb_string).unwrap();
    let PTBCommandResult::DevInspect(res) = iota::client_ptb::ptb::PTB {
        args,
        display: HashSet::new(),
    }
    .execute(context)
    .await?
    else {
        panic!("unexpected PTB result");
    };
    let command_results = res.command_results().expect("missing results");
    assert!(command_results.results.iter().any(|result| {
        result.return_values().is_ok_and(|outputs| {
            outputs.outputs.iter().any(|output| {
                output
                    .type_tag()
                    .is_ok_and(|tag| tag.to_string() == "0x1::string::String")
                    && output
                        .output_bcs()
                        .is_ok_and(|bytes| bytes == [5, 72, 101, 108, 108, 111].as_slice())
            })
        })
    }));
    Ok(())
}

#[sim_test]
async fn test_ptb_display_args() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let context = &mut test_cluster.wallet;

    let ptb_string = r#"
    --make-move-vec <u8> "[1]"
    "#;
    let args = shlex::split(ptb_string).unwrap();
    let PTBCommandResult::CommandResult(res) = iota::client_ptb::ptb::PTB {
        args,
        display: HashSet::from([DisplayOption::Input]),
    }
    .execute(context)
    .await?
    else {
        panic!("unexpected PTB result");
    };
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        sections,
    }) = *res
    else {
        panic!("unexpected PTB result");
    };
    let res = iota::executed_transaction_response::narrow_response(
        iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction"),
        &sections,
    );

    assert!(res.transaction.is_some());
    // `DisplayOption::Effects` wasn't provided, so there are no effects
    assert!(res.effects.is_none());

    let ptb_string = r#"
        --make-move-vec <u8> "[1]"
        "#;
    let args = shlex::split(ptb_string).unwrap();
    let PTBCommandResult::CommandResult(res) = iota::client_ptb::ptb::PTB {
        args,
        display: HashSet::from([DisplayOption::Events]),
    }
    .execute(context)
    .await?
    else {
        panic!("unexpected PTB result");
    };
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        sections,
    }) = *res
    else {
        panic!("unexpected PTB result");
    };
    let res = iota::executed_transaction_response::narrow_response(
        iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction"),
        &sections,
    );
    // `DisplayOption::Input` wasn't provided, so there is no `Transaction Data`
    assert!(res.transaction.is_none());
    assert!(res.effects.is_none());

    let ptb_string = r#"
        --make-move-vec <u8> "[1]"
        "#;
    let args = shlex::split(ptb_string).unwrap();
    let PTBCommandResult::CommandResult(res) = iota::client_ptb::ptb::PTB {
        args,
        display: HashSet::from([DisplayOption::Effects]),
    }
    .execute(context)
    .await?
    else {
        panic!("unexpected PTB result");
    };
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed,
        sections,
    }) = *res
    else {
        panic!("unexpected PTB result");
    };
    let res = iota::executed_transaction_response::narrow_response(
        iota::executed_transaction_response::executed_transaction_to_response(&executed)
            .expect("converting executed transaction"),
        &sections,
    );
    // `DisplayOption::Effects` was provided, so the effects are present
    assert!(res.transaction.is_none());
    assert!(res.effects.is_some());

    // The summary is derived from the effects, so it works even when the
    // display selection excludes them
    let ptb_string = r#"
        --make-move-vec <u8> "[1]"
        --summary
        "#;
    let args = shlex::split(ptb_string).unwrap();
    let PTBCommandResult::Summary(summary) = iota::client_ptb::ptb::PTB {
        args,
        display: HashSet::from([DisplayOption::Input]),
    }
    .execute(context)
    .await?
    else {
        panic!("unexpected PTB result");
    };
    assert_eq!(summary.status, IotaExecutionStatus::Success);

    Ok(())
}

#[tokio::test]
async fn test_new_env() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .with_fullnode_rpc_port(9009)
        .build()
        .await;
    let context = &mut test_cluster.wallet;

    let alias = "network-alias".to_string();
    let rpc = "http://127.0.0.1:9009".to_string();
    let graphql = Some("http://127.0.0.1:8000".to_string());
    let grpc = Some("http://127.0.0.1:9000".to_string());
    let basic_auth = Some("username:password".to_string());
    let faucet = Some("http://127.0.0.1:9123/v1/gas".to_string());

    IotaClientCommands::NewEnv {
        alias: alias.clone(),
        rpc: rpc.clone(),
        graphql: graphql.clone(),
        grpc: grpc.clone(),
        basic_auth: basic_auth.clone(),
        faucet: faucet.clone(),
    }
    .execute(context)
    .await
    .unwrap();

    let res: IotaClientCommandResult = IotaClientCommands::Envs.execute(context).await?;

    let IotaClientCommandResult::Envs(envs, _active_env) = res else {
        unreachable!("Invalid response");
    };
    assert!(envs.len() == 2);
    let new_env = &envs[1];
    assert_eq!(*new_env.alias(), alias);
    assert_eq!(*new_env.rpc(), rpc);
    assert_eq!(*new_env.graphql(), graphql);
    assert_eq!(*new_env.grpc(), grpc);
    assert_eq!(*new_env.basic_auth(), basic_auth);
    assert_eq!(*new_env.faucet(), faucet);

    Ok(())
}

#[sim_test]
async fn test_ptb_sender() -> Result<(), anyhow::Error> {
    // Hardcoded multisig address (generated with `iota keytool multi-sig-address
    // --pks ADtqJ7zOtqQtYqOo0CpvDXNlMhV3HeJDpjrASKGLWdop --weights 1 --threshold
    // 1` where the pubKey is for the privKey with all zeros)
    let multisig_address =
        Address::from_str("0xdbcd4c41bd078067c1fed6382ce014771529f37087d02a48f927d678f96064fa")
            .unwrap();
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let address = test_cluster.get_address_0();
    let rgp = test_cluster.get_reference_gas_price().await;
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
        .get_owned_objects(address, None, None, None)
        .await?
        .data;
    let obj_id = object_refs.get(1).unwrap().object().unwrap().object_id;
    // Send funds to the multisig address
    IotaClientCommands::Transfer {
        to: KeyIdentity::Address(multisig_address),
        object_id: obj_id,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_budget: Some(rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER),
            ..Default::default()
        },
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;
    // Now do a PTB with --sender
    let ptb_string = format!(
        r#"
        --split-coins gas [1]
        --assign s
        --transfer-objects [s.0] @{multisig_address}
        --sender @{multisig_address}
        --gas-budget 10000000
        --serialize-unsigned-transaction
        "#
    );
    let args = shlex::split(&ptb_string).unwrap();
    let ptb = PTB {
        args,
        display: HashSet::new(),
    };
    let ptb_res = ptb.execute(context).await?;
    let PTBCommandResult::CommandResult(res) = ptb_res else {
        unreachable!("Invalid result");
    };
    let IotaClientCommandResult::SerializedUnsignedTransaction(tx_data) = *res else {
        panic!("unexpected PTB result");
    };
    assert_eq!(tx_data.sender(), multisig_address);

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_with_unpublished_deps() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await.unwrap();
    // A package and with unpublished deps
    let (package_id, _) = test.publish_package("H", true).await.unwrap();

    // set with_unpublished_dependencies to true and publish package H
    let linkage_table_h = test.fetch_linkage_table(package_id).await;
    // H depends on G, which is unpublished, so the linkage table should be empty as
    // G will be included in H during publishing
    assert!(linkage_table_h.is_empty());

    // try publish package H but `with_unpublished_dependencies` is false. Should
    // error
    let resp = test.publish_package("H", false).await;
    assert!(resp.is_err());

    Ok(())
}

#[sim_test]
#[ignore] // TODO: DVX-786
async fn test_tree_shaking_package_with_bytecode_deps() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;
    let with_unpublished_dependencies = false;

    // bytecode deps without source code
    let (package_a_id, _) = test
        .publish_package("A", with_unpublished_dependencies)
        .await?;

    // make pkg a to be a bytecode dep for package F
    // set published-at field to package id and addresses a to package id
    let package_path = test.package_path("A");
    add_ids_to_manifest(&package_path, &package_a_id, Some(package_a_id))?;

    // delete the sources folder from pkg A to setup A as bytecode dep for package F
    fs::remove_file(package_path.join("Move.lock"))?;
    let build_folder = package_path.join("build");
    if build_folder.exists() {
        fs::remove_dir_all(&build_folder)?;
    }
    move_package::package_hooks::register_package_hooks(Box::new(IotaPackageHooks));
    // now build the package which will create the build folder and a new Move.lock
    // file
    BuildConfig::new_for_testing().build(&package_path).unwrap();
    fs::remove_dir_all(package_path.join("sources"))?;

    let (package_f_id, _) = test
        .publish_package("F", with_unpublished_dependencies)
        .await?;
    let linkage_table_f = test.fetch_linkage_table(package_f_id).await;
    // F depends on A as a bytecode dep, so the linkage table should not be empty
    assert!(
        linkage_table_f.contains_key(&package_a_id),
        "Package F should depend on A"
    );

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_without_dependencies() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;

    // Publish package A and verify empty linkage table
    let (package_a_id, _) = test.publish_package("A", false).await?;
    let move_pkg_a = fetch_move_packages(&test.client, vec![package_a_id]).await;
    let linkage_table_a = move_pkg_a.first().unwrap().linkage_table();
    assert!(
        linkage_table_a.is_empty(),
        "Package A should have no dependencies"
    );

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_with_direct_dependency() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;

    // First publish package A
    let (package_a_id, _) = test.publish_package("A", false).await?;

    // Then publish B which depends on A
    let (package_b_id, _) = test.publish_package("B_A", false).await?;
    let linkage_table_b = test.fetch_linkage_table(package_b_id).await;
    assert!(
        linkage_table_b.contains_key(&package_a_id),
        "Package B should depend on A"
    );

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_with_unused_dependency() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;

    // First publish package A
    let (_, _) = test.publish_package("A", false).await?;

    // Then publish B which declares but doesn't use A
    let (package_b_id, _) = test.publish_package("B_A1", false).await?;
    let linkage_table_b = test.fetch_linkage_table(package_b_id).await;
    assert!(
        linkage_table_b.is_empty(),
        "Package B should have empty linkage table when not using A"
    );

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_with_transitive_dependencies1() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;

    // Publish packages A and B
    let (package_a_id, _) = test.publish_package("A", false).await?;
    let (package_b_id, _) = test.publish_package("B_A", false).await?;

    // Publish C which depends on B (which depends on A)
    let (package_c_id, _) = test.publish_package("C_B_A", false).await?;
    let linkage_table_c = test.fetch_linkage_table(package_c_id).await;

    assert!(
        linkage_table_c.contains_key(&package_a_id),
        "Package C should depend on A"
    );
    assert!(
        linkage_table_c.contains_key(&package_b_id),
        "Package C should depend on B"
    );
    assert_eq!(
        linkage_table_c.len(),
        2,
        "Package C should have exactly two dependencies"
    );

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_with_transitive_dependencies_and_no_code_references()
-> Result<(), anyhow::Error> {
    // Publish package C_B and check the linkage
    // table we use here the package B published in TEST 3
    let mut test = TreeShakingTest::new().await?;

    // Publish packages A and B
    let (_, _) = test.publish_package("A", false).await?;
    let (_, _) = test.publish_package("B_A1", false).await?;

    // Publish C which depends on B
    let (package_c_id, _) = test.publish_package("C_B", false).await?;
    let linkage_table_c = test.fetch_linkage_table(package_c_id).await;

    assert!(
        linkage_table_c.is_empty(),
        "Package C should have no dependencies"
    );

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_deps_on_pkg_upgrade() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;

    // Publish package A and B
    let (package_a_id, cap) = test.publish_package("A", false).await?;
    let (_, _) = test.publish_package("B_A", false).await?;

    // Upgrade package A (named A_v1)
    std::fs::copy(
        test.package_path("A").join("Move.lock"),
        test.package_path("A_v1").join("Move.lock"),
    )?;
    let package_a_v1_id = test.upgrade_package("A_v1", cap).await?;

    // Publish D which depends on A_v1 but no code references A
    let (package_d_id, _) = test.publish_package("D_A", false).await?;
    let linkage_table_d = test.fetch_linkage_table(package_d_id).await;

    assert!(
        linkage_table_d.is_empty(),
        "Package D should have no dependencies"
    );

    // Publish D which depends on A_v1 and code references it
    let (package_d_id, _) = test.publish_package("D_A_v1", false).await?;
    let linkage_table_d = test.fetch_linkage_table(package_d_id).await;

    assert!(
        linkage_table_d.contains_key(&package_a_id),
        "Package D should depend on A"
    );
    assert!(
        linkage_table_d
            .get(&package_a_id)
            .is_some_and(|x| x.upgraded_id == package_a_v1_id),
        "Package D should depend on A_v1 after upgrade, and the UpgradeInfo should have matching ids"
    );

    let (package_e_id, _) = test.publish_package("E_A_v1", false).await?;

    let linkage_table_e = test.fetch_linkage_table(package_e_id).await;
    assert!(
        linkage_table_e.is_empty(),
        "Package E should have no dependencies"
    );

    let (package_e_id, _) = test.publish_package("E", false).await?;

    let linkage_table_e = test.fetch_linkage_table(package_e_id).await;
    assert!(
        linkage_table_e.contains_key(&package_a_id),
        "Package E should depend on A"
    );

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_deps_on_pkg_upgrade_1() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;

    // Publish package A and D_A
    let (package_a_id, cap) = test.publish_package("A", false).await?;
    let package_path = test.package_path("A");
    add_ids_to_manifest(&package_path, &package_a_id, None)?;
    // Upgrade package A (named A_v1)
    std::fs::copy(
        test.package_path("A").join("Move.lock"),
        test.package_path("A_v1").join("Move.lock"),
    )?;
    let package_a_v1_id = test.upgrade_package("A_v1", cap).await?;

    let package_path = test.package_path("A_v1");
    add_ids_to_manifest(&package_path, &package_a_v1_id, None)?;

    let package_d_id = test.publish_package_without_tree_shaking("D_A").await;
    let linkage_table_d = test.fetch_linkage_table(package_d_id).await;
    assert!(
        linkage_table_d.contains_key(&package_a_id),
        "Package D should depend on A"
    );

    // published package D with the old stuff that isn't aware of automated address
    // mgmt, so need to update the published-at field in the manifest
    add_ids_to_manifest(&test.package_path("D_A"), &package_d_id, None)?;

    // Upgrade package A (named A_v2)
    std::fs::copy(
        test.package_path("A_v1").join("Move.lock"),
        test.package_path("A_v2").join("Move.lock"),
    )?;
    let package_a_v2_id = test.upgrade_package("A_v2", cap).await?;

    // the old code for publishing a package from iota-test-transaction-builder does
    // not know about move.lock and so on, so we need to add manually the
    // published-at address.
    let package_path = test.package_path("A_v2");
    add_ids_to_manifest(&package_path, &package_a_v2_id, None)?;

    let (package_i_id, _) = test.publish_package("I", false).await?;
    let linkage_table_i = test.fetch_linkage_table(package_i_id).await;
    assert!(
        linkage_table_i.contains_key(&package_a_id),
        "Package I linkage table should have A"
    );
    assert!(
        linkage_table_i
            .get(&package_a_id)
            .is_some_and(|x| x.upgraded_id == package_a_v2_id),
        "Package I should depend on A_v2 after upgrade, and the UpgradeInfo should have matching ids"
    );

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_deps_on_pkg_upgrade_2() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;

    // Publish package K
    let (package_k_id, cap) = test.publish_package("K", false).await?;
    let package_path = test.package_path("K");
    add_ids_to_manifest(&package_path, &package_k_id, None)?;
    // Upgrade package K (named K_v2)
    std::fs::copy(
        test.package_path("K").join("Move.lock"),
        test.package_path("K_v2").join("Move.lock"),
    )?;
    let package_k_v2_id = test.upgrade_package("K_v2", cap).await?;

    let package_path = test.package_path("K_v2");
    add_ids_to_manifest(&package_path, &package_k_v2_id, None)?;

    let (package_l_id, _) = test.publish_package("L", false).await?;
    let linkage_table_l = test.fetch_linkage_table(package_l_id).await;
    assert!(
        linkage_table_l.contains_key(&package_k_id),
        "Package L should depend on K"
    );

    add_ids_to_manifest(&test.package_path("L"), &package_l_id, None)?;

    let (package_m_id, _) = test.publish_package("M", false).await?;
    let linkage_table_m = test.fetch_linkage_table(package_m_id).await;
    assert!(
        linkage_table_m.contains_key(&package_k_id),
        "Package M should depend on K"
    );

    assert!(
        linkage_table_m
            .get(&package_k_id)
            .is_some_and(|x| x.upgraded_id == package_k_v2_id),
        "Package I should depend on A_v2 after upgrade, and the UpgradeInfo should have matching ids"
    );

    // publish everything again but without automated address mgmt.

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_deps_on_pkg_upgrade_3() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;

    // This test is identical to #2, except it uses the old test-transaction-builder
    // infrastructure to publish a package without tree shaking. It is also
    // unaware of automated address mgmt, so this test sets up the published-at
    // fields and addresses sections accordingly.

    // Publish package K
    let (package_k_id, cap) = test.publish_package("K", false).await?;
    let package_path = test.package_path("K");
    add_ids_to_manifest(&package_path, &package_k_id, Some(package_k_id))?;
    // Upgrade package K (named K_v2)
    std::fs::copy(
        test.package_path("K").join("Move.lock"),
        test.package_path("K_v2").join("Move.lock"),
    )?;
    let package_k_v2_id = test.upgrade_package("K_v2", cap).await?;
    let package_path = test.package_path("K_v2");
    add_ids_to_manifest(&package_path, &package_k_v2_id, Some(package_k_id))?;

    let package_l_id = test.publish_package_without_tree_shaking("L").await;
    let linkage_table_l = test.fetch_linkage_table(package_l_id).await;
    assert!(
        linkage_table_l.contains_key(&package_k_id),
        "Package L should depend on K"
    );

    add_ids_to_manifest(&test.package_path("L"), &package_l_id, Some(package_l_id))?;

    let (package_m_id, _) = test.publish_package("M", false).await?;
    let linkage_table_m = test.fetch_linkage_table(package_m_id).await;
    assert!(
        linkage_table_m.contains_key(&package_k_id),
        "Package M should depend on K"
    );

    assert!(
        linkage_table_m
            .get(&package_k_id)
            .is_some_and(|x| x.upgraded_id == package_k_v2_id),
        "Package I should depend on A_v2 after upgrade, and the UpgradeInfo should have matching ids"
    );

    Ok(())
}

#[sim_test]
async fn test_tree_shaking_package_system_deps() -> Result<(), anyhow::Error> {
    let mut test = TreeShakingTest::new().await?;

    // Publish package J and verify empty linkage table
    let (package_j_id, _) = test.publish_package("J", false).await?;
    let move_pkg_j = fetch_move_packages(&test.client, vec![package_j_id]).await;
    let linkage_table_j = move_pkg_j.first().unwrap().linkage_table();
    assert!(
        linkage_table_j.is_empty(),
        "Package J should have no dependencies"
    );

    // iota move build --dump-bytecode-as-base64 should also yield a json with no
    // dependencies
    let package_path = test.package_path("J");
    let binary_path = env!("CARGO_BIN_EXE_iota");
    let cmd = std::process::Command::new(binary_path)
        .arg("move")
        .arg("build")
        .arg("--dump-bytecode-as-base64")
        .arg(package_path)
        .output()
        .expect("Failed to execute command");

    let output = String::from_utf8_lossy(&cmd.stdout);
    assert!(!output.contains("dependencies: []"));

    Ok(())
}

#[sim_test]
async fn test_ptb_gas_coin_smashing() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
        .get_owned_objects(address, None, None, None)
        .await?
        .data;

    let gas_coin_ids: Vec<String> = object_refs
        .iter()
        .flat_map(|obj_ref| obj_ref.object().map(|o| format!("@{}", o.object_id)))
        .collect();
    assert!(
        gas_coin_ids.len() > 1,
        "Not enough gas coins to test gas smashing"
    );

    let ptb_string = format!(
        r#"
        --split-coins gas [100]
        --assign c
        --transfer-objects [c.0] @{address}
        --gas-coin {}
        "#,
        gas_coin_ids.join(" ")
    );
    let args = shlex::split(&ptb_string).unwrap();
    let ptb = PTB {
        args,
        display: HashSet::new(),
    };
    let ptb_res = ptb.execute(context).await?;
    let PTBCommandResult::CommandResult(res) = ptb_res else {
        panic!("Command failed, expected CommandResult");
    };

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = *res
    else {
        panic!("Expected TransactionBlock result");
    };
    let tx_block = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    let payment_len = tx_block
        .transaction
        .as_ref()
        .expect("Missing transaction")
        .data
        .gas_data()
        .payment
        .len();
    assert!(
        payment_len > 1,
        "Expected more than one gas payment, got {payment_len}"
    );

    Ok(())
}

// Same as above, just with `gas-coins` instead of `gas-coin`
#[sim_test]
async fn test_ptb_gas_coins_smashing() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;
    let client = context.get_client().await?;
    let object_refs = client
        .read_api()
        .get_owned_objects(address, None, None, None)
        .await?
        .data;

    let gas_coin_ids: Vec<String> = object_refs
        .iter()
        .flat_map(|obj_ref| obj_ref.object().map(|o| format!("@{}", o.object_id)))
        .collect();
    assert!(
        gas_coin_ids.len() > 1,
        "Not enough gas coins to test gas smashing"
    );

    let ptb_string = format!(
        r#"
        --split-coins gas [100]
        --assign c
        --transfer-objects [c.0] @{address}
        --gas-coins {}
        "#,
        gas_coin_ids.join(" ")
    );
    let args = shlex::split(&ptb_string).unwrap();
    let ptb = PTB {
        args,
        display: HashSet::new(),
    };
    let ptb_res = ptb.execute(context).await?;
    let PTBCommandResult::CommandResult(res) = ptb_res else {
        panic!("Command failed, expected CommandResult");
    };

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = *res
    else {
        panic!("Expected TransactionBlock result");
    };
    let tx_block = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    let payment_len = tx_block
        .transaction
        .as_ref()
        .expect("Missing transaction")
        .data
        .gas_data()
        .payment
        .len();
    assert!(
        payment_len > 1,
        "Expected more than one gas payment, got {payment_len}"
    );

    Ok(())
}

/// Publishes a Move-authenticator example package, links its authenticator
/// function, and funds the resulting shared `Account` object with
/// `fund_amount` nanos. Returns the shared `Account`'s `ObjectId`, whose bytes
/// are the abstract-account address.
async fn setup_move_authenticator_account(
    context: &mut WalletContext,
    publisher: Address,
    package_relative_path: &str,
    module: &str,
    function: &str,
    fund_amount: u64,
) -> Result<ObjectId, anyhow::Error> {
    let client = context.get_client().await?;
    let gas_obj_id = client
        .coin_read_api()
        .get_coins(publisher, None, None, None)
        .await?
        .data
        .first()
        .unwrap()
        .coin_object_id;

    let src_pkg = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(package_relative_path);
    let (_temp_dir, package_path) = isolate_test_package(&src_pkg);
    let mut build_config = BuildConfig::new_for_testing().config;
    build_config.lock_file = Some(package_path.join("Move.lock"));

    // Publish the account package
    let resp = IotaClientCommands::Publish {
        package_path,
        build_config,
        skip_dependency_verification: false,
        with_unpublished_dependencies: false,
        verify_deps: true,
        payment: PaymentArgs {
            gas: vec![gas_obj_id],
        },
        gas_data: GasDataArgs::default(),
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Extract IDs from publish response
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = resp
    else {
        anyhow::bail!("Expected TransactionBlock from Publish");
    };
    let response = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    let object_changes = response.object_changes.as_ref().unwrap();
    let account_address = object_changes
        .iter()
        .find_map(|oc| match oc {
            ObjectChange::Created {
                object_type,
                object_id,
                ..
            } if object_type.to_string().ends_with("::account::Account") => Some(*object_id),
            _ => None,
        })
        .expect("account object created");
    let package_id = object_changes
        .iter()
        .find_map(|oc| match oc {
            ObjectChange::Published { package_id, .. } => Some(*package_id),
            _ => None,
        })
        .expect("package published");
    let metadata_id = object_changes
        .iter()
        .find_map(|oc| match oc {
            ObjectChange::Created {
                object_type,
                object_id,
                ..
            } if object_type.to_string() == "0x2::package_metadata::PackageMetadataV1" => {
                Some(*object_id)
            }
            _ => None,
        })
        .expect("package metadata created");

    // Link auth
    IotaClientCommands::Call {
        package: package_id,
        module: module.to_string(),
        function: "link_auth".to_string(),
        type_args: vec![],
        args: vec![
            IotaJsonValue::from_str(&account_address.to_string()).unwrap(),
            IotaJsonValue::from_str(&metadata_id.to_string()).unwrap(),
            IotaJsonValue::from_str(&format!("\"{module}\"")).unwrap(),
            IotaJsonValue::from_str(&format!("\"{function}\"")).unwrap(),
        ],
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs::default(),
        processing: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;

    // Send funds to account
    let transfer_resp = IotaClientCommands::PTB(PTB {
        args: vec![
            "--split-coins".to_string(),
            "gas".to_string(),
            format!("[{fund_amount}]"),
            "--assign".to_string(),
            "coin".to_string(),
            "--transfer-objects".to_string(),
            "[coin]".to_string(),
            format!("@{account_address}"),
        ],
        display: HashSet::new(),
    })
    .execute(context)
    .await?;
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = transfer_resp
    else {
        panic!("expected an ExecutedTransaction result");
    };
    let tx = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    assert!(tx.effects.as_ref().unwrap().status().is_ok());

    // Add the AA to the keystore so the CLI can build `MoveAuthenticator`
    // signatures for it.
    IotaClientCommands::AddAccount {
        alias: None,
        address: account_address.into(),
    }
    .execute(context)
    .await?;

    Ok(account_address)
}

#[sim_test]
async fn test_move_authenticator() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let sender_address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let account_address = setup_move_authenticator_account(
        context,
        sender_address,
        "examples/move/account",
        "account",
        "authenticate",
        2_000_000_000,
    )
    .await?;

    // Switch to the AA so subsequent commands treat it as the active address.
    IotaClientCommands::Switch {
        address: Some(Address::from(account_address).into()),
        env: None,
    }
    .execute(context)
    .await?;

    // Perform auth transaction
    let ptb_resp = IotaClientCommands::PTB(PTB {
        args: vec![
            "--split-coins".to_string(),
            "gas".to_string(),
            "[1]".to_string(),
            "--assign".to_string(),
            "coin".to_string(),
            "--transfer-objects".to_string(),
            "[coin]".to_string(),
            format!("@{account_address}"),
            "--auth-call-args".to_string(),
            "hello".to_string(),
        ],
        display: HashSet::new(),
    })
    .execute(context)
    .await?;
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = ptb_resp
    else {
        panic!("expected an ExecutedTransaction result");
    };
    let tx = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    assert!(tx.effects.as_ref().unwrap().status().is_ok());

    // Perform auth transaction with client sign command
    let ptb_resp = IotaClientCommands::PTB(PTB {
        args: vec![
            "--split-coins".to_string(),
            "gas".to_string(),
            "[1]".to_string(),
            "--assign".to_string(),
            "coin".to_string(),
            "--transfer-objects".to_string(),
            "[coin]".to_string(),
            format!("@{account_address}"),
            "--sender".to_string(),
            format!("@{account_address}"),
            "--serialize-unsigned-transaction".to_string(),
        ],
        display: HashSet::new(),
    })
    .execute(context)
    .await?;
    let tx_data = if let IotaClientCommandResult::SerializedUnsignedTransaction(tx) = ptb_resp {
        tx
    } else {
        panic!("Expected SerializedUnsignedTransaction");
    };

    let sign_result = IotaClientCommands::Sign {
        address: KeyIdentity::Address(account_address.into()),
        data: tx_data.to_base64(),
        intent: None,
        auth_call_args: Some(vec!["hello".to_string()]),
        auth_type_args: None,
    }
    .execute(context)
    .await?;
    let sign_data = if let IotaClientCommandResult::Sign(data) = sign_result {
        data
    } else {
        panic!("Expected Sign result");
    };

    let execute_result = IotaClientCommands::ExecuteSignedTx {
        tx_bytes: sign_data.raw_tx_data,
        signatures: vec![sign_data.iota_signature],
    }
    .execute(context)
    .await?;
    assert!(matches!(
        execute_result,
        IotaClientCommandResult::ExecutedTransaction(ref out)
            if matches!(
                out.executed.effects().unwrap().effects().unwrap().status(),
                iota_sdk_types::ExecutionStatus::Success
            )
    ));

    Ok(())
}

/// Tests that `--auth-call-args` correctly handles multiple argument types
/// including nested vectors (`vector<vector<u8>>`).
///
/// The authenticator function in `account_multi_auth` accepts:
/// - `magic_number: u64` (must be 42)
/// - `secret: vector<u8>` (must be 0xCAFE)
/// - `nested: vector<vector<u8>>` (must be [[0xAA], [0xBB, 0xCC]])
#[sim_test]
async fn test_move_authenticator_nested_vec() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let sender_address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    let account_address = setup_move_authenticator_account(
        context,
        sender_address,
        "examples/move/abstract_iota_accounts/account_multi_auth",
        "account",
        "authenticate",
        2_000_000_000,
    )
    .await?;

    // Switch to the AA so subsequent commands treat it as the active address.
    IotaClientCommands::Switch {
        address: Some(Address::from(account_address).into()),
        env: None,
    }
    .execute(context)
    .await?;

    // Perform auth transaction with multiple arg types:
    // - "42" for u64
    // - "0xCAFE" for vector<u8>
    // - "[0xAA,0xBBCC]" for vector<vector<u8>>
    // - "test" for String
    // - "[0xDEAD]" for Option<vector<u8>> (Some([0xDE, 0xAD]))
    // - "0x6" for &Clock (immutable shared object reference)
    let ptb_resp = IotaClientCommands::PTB(PTB {
        args: vec![
            "--split-coins".to_string(),
            "gas".to_string(),
            "[1]".to_string(),
            "--assign".to_string(),
            "coin".to_string(),
            "--transfer-objects".to_string(),
            "[coin]".to_string(),
            format!("@{account_address}"),
            "--auth-call-args".to_string(),
            "42".to_string(),
            "0xCAFE".to_string(),
            "[0xAA,0xBBCC]".to_string(),
            "test".to_string(),
            "[0xDEAD]".to_string(),
            "0x6".to_string(),
        ],
        display: HashSet::new(),
    })
    .execute(context)
    .await?;
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = ptb_resp
    else {
        panic!("expected an ExecutedTransaction result");
    };
    let tx = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    assert!(
        tx.effects.as_ref().unwrap().status().is_ok(),
        "Auth transaction with nested vector args should succeed"
    );

    Ok(())
}

/// Tests that the CLI can execute a sponsored transaction where the gas
/// sponsor is an abstract account authenticated via a `MoveAuthenticator`.
/// The sender is a regular keystore address; the sponsor's auth args are
/// supplied via the new `--sponsor-auth-call-args` flag.
#[sim_test]
async fn test_move_authenticator_as_sponsor() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let publisher = test_cluster.get_address_0();
    let sender = test_cluster.get_address_1();
    let recipient = test_cluster.get_address_2();
    let context = &mut test_cluster.wallet;

    // Publish the `account` example package and fund the resulting shared
    // Account so it can act as the sponsor.
    let account_address = setup_move_authenticator_account(
        context,
        publisher,
        "examples/move/account",
        "account",
        "authenticate",
        2_000_000_000,
    )
    .await?;

    // Find an object owned by `sender` that we can transfer.
    let sender_obj = context
        .get_client()
        .await?
        .read_api()
        .get_owned_objects(sender, None, None, None)
        .await?
        .data
        .into_iter()
        .next()
        .unwrap()
        .object()
        .unwrap()
        .object_id;

    // Transfer a sender-owned object to `recipient`, sponsored by the AA.
    // The sender signs with a regular key; the sponsor is authenticated via
    // the new `--sponsor-auth-call-args` flag.
    let transfer_resp = IotaClientCommands::Transfer {
        to: KeyIdentity::Address(recipient),
        object_id: sender_obj,
        payment: PaymentArgs::default(),
        gas_data: GasDataArgs {
            gas_sponsor: Some(account_address.into()),
            ..Default::default()
        },
        processing: TxProcessingArgs {
            sender: Some(sender),
            sponsor_auth_call_args: Some(vec!["hello".to_string()]),
            ..Default::default()
        },
    }
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = transfer_resp
    else {
        panic!("Expected TransactionBlock result, got {transfer_resp:?}");
    };
    let tx = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    let effects = tx.effects.as_ref().unwrap();
    assert!(
        effects.status().is_ok(),
        "Sponsored transfer with MoveAuthenticator sponsor should succeed: {:?}",
        effects.status()
    );
    let tx_block = tx.transaction.as_ref().expect("transaction block");
    assert_eq!(tx_block.data.gas_data().owner, account_address.into());
    assert_eq!(tx_block.data.sender(), &sender);

    Ok(())
}

/// Tests that the CLI can execute a sponsored transaction where both the
/// sender AND the gas sponsor are abstract accounts authenticated via a
/// `MoveAuthenticator`. The sender's auth args are supplied via
/// `--auth-call-args` and the sponsor's via `--sponsor-auth-call-args`.
#[sim_test]
async fn test_move_authenticator_sender_and_sponsor() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let publisher = test_cluster.get_address_0();
    let recipient = test_cluster.get_address_1();
    let context = &mut test_cluster.wallet;

    // Publish the `account` example package twice — each publication produces
    // a distinct shared `Account` with its own authenticator function ref.
    let sender_aa = setup_move_authenticator_account(
        context,
        publisher,
        "examples/move/account",
        "account",
        "authenticate",
        2_000_000_000,
    )
    .await?;
    let sponsor_aa = setup_move_authenticator_account(
        context,
        publisher,
        "examples/move/account",
        "account",
        "authenticate",
        2_000_000_000,
    )
    .await?;
    assert_ne!(sender_aa, sponsor_aa);

    // Sponsored PTB splitting a nano off the sponsor's gas and transferring it
    // to `recipient`. Sender is authenticated via `--auth-call-args`, sponsor
    // via `--sponsor-auth-call-args`.
    let ptb_resp = IotaClientCommands::PTB(PTB {
        args: vec![
            "--split-coins".to_string(),
            "gas".to_string(),
            "[1]".to_string(),
            "--assign".to_string(),
            "coin".to_string(),
            "--transfer-objects".to_string(),
            "[coin]".to_string(),
            format!("@{recipient}"),
            "--sender".to_string(),
            format!("@{sender_aa}"),
            "--gas-sponsor".to_string(),
            format!("@{sponsor_aa}"),
            "--auth-call-args".to_string(),
            "hello".to_string(),
            "--sponsor-auth-call-args".to_string(),
            "hello".to_string(),
        ],
        display: HashSet::new(),
    })
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = ptb_resp
    else {
        panic!("Expected TransactionBlock result, got {ptb_resp:?}");
    };
    let tx = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    let effects = tx.effects.as_ref().unwrap();
    assert!(
        effects.status().is_ok(),
        "Sponsored tx with MoveAuthenticator sender and sponsor should succeed: {:?}",
        effects.status()
    );
    let tx_block = tx.transaction.as_ref().expect("transaction block");
    assert_eq!(tx_block.data.sender(), &Address::from(sender_aa));
    assert_eq!(tx_block.data.gas_data().owner, Address::from(sponsor_aa));

    Ok(())
}

/// Tests that the CLI can sign for an abstract account whose authenticator
/// function takes no user-facing inputs, without supplying `--auth-call-args`
/// or `--auth-type-args`.
#[sim_test]
async fn test_move_authenticator_no_user_args() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let sender_address = test_cluster.get_address_0();
    let context = &mut test_cluster.wallet;

    // Bind the AA to `account::authenticate_no_args`, which has no
    // user-facing parameters (only `&Account`, `&AuthContext`, `&TxContext`).
    let account_address = setup_move_authenticator_account(
        context,
        sender_address,
        "examples/move/account",
        "account",
        "authenticate_no_args",
        2_000_000_000,
    )
    .await?;

    // Switch to the AA so subsequent commands treat it as the active address.
    IotaClientCommands::Switch {
        address: Some(Address::from(account_address).into()),
        env: None,
    }
    .execute(context)
    .await?;

    // Submit a PTB with NO `--auth-call-args` / `--auth-type-args`.
    let ptb_resp = IotaClientCommands::PTB(PTB {
        args: vec![
            "--split-coins".to_string(),
            "gas".to_string(),
            "[1]".to_string(),
            "--assign".to_string(),
            "coin".to_string(),
            "--transfer-objects".to_string(),
            "[coin]".to_string(),
            format!("@{account_address}"),
        ],
        display: HashSet::new(),
    })
    .execute(context)
    .await?;
    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = ptb_resp
    else {
        panic!("expected an ExecutedTransaction result");
    };
    let tx = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    assert!(tx.effects.as_ref().unwrap().status().is_ok());

    Ok(())
}

/// Tests that the CLI can submit a sponsored transaction where the sender is
/// an abstract account with a 1-argument authenticator and the sponsor is an
/// abstract account whose authenticator takes no user-facing inputs: passing
/// `--auth-call-args` for the sender but omitting `--sponsor-auth-call-args`
/// entirely.
#[sim_test]
async fn test_move_authenticator_sender_and_sponsor_no_sponsor_args() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let publisher = test_cluster.get_address_0();
    let recipient = test_cluster.get_address_1();
    let context = &mut test_cluster.wallet;

    // Sender AA: authenticator requires the literal "hello" as its only user arg.
    let sender_aa = setup_move_authenticator_account(
        context,
        publisher,
        "examples/move/account",
        "account",
        "authenticate",
        2_000_000_000,
    )
    .await?;

    // Sponsor AA: authenticator takes no user-facing args.
    let sponsor_aa = setup_move_authenticator_account(
        context,
        publisher,
        "examples/move/account",
        "account",
        "authenticate_no_args",
        2_000_000_000,
    )
    .await?;
    assert_ne!(sender_aa, sponsor_aa);

    // Sponsored PTB splitting a nano off the sponsor's gas and transferring it
    // to `recipient`. Sender is authenticated via `--auth-call-args hello`;
    // sponsor has no user-facing inputs, so `--sponsor-auth-call-args` is
    // omitted and the CLI must still route the sponsor through the
    // `MoveAuthenticator` path with an empty call-args vector.
    let ptb_resp = IotaClientCommands::PTB(PTB {
        args: vec![
            "--split-coins".to_string(),
            "gas".to_string(),
            "[1]".to_string(),
            "--assign".to_string(),
            "coin".to_string(),
            "--transfer-objects".to_string(),
            "[coin]".to_string(),
            format!("@{recipient}"),
            "--sender".to_string(),
            format!("@{sender_aa}"),
            "--gas-sponsor".to_string(),
            format!("@{sponsor_aa}"),
            "--auth-call-args".to_string(),
            "hello".to_string(),
        ],
        display: HashSet::new(),
    })
    .execute(context)
    .await?;

    let IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
        executed, ..
    }) = ptb_resp
    else {
        panic!("Expected TransactionBlock result, got {ptb_resp:?}");
    };
    let tx = iota::executed_transaction_response::executed_transaction_to_response(&executed)
        .expect("converting executed transaction");
    let effects = tx.effects.as_ref().unwrap();
    assert!(
        effects.status().is_ok(),
        "Sponsored tx with a no-user-args sponsor authenticator should succeed: {:?}",
        effects.status()
    );
    let tx_block = tx.transaction.as_ref().expect("transaction block");
    assert_eq!(tx_block.data.sender(), &Address::from(sender_aa));
    assert_eq!(tx_block.data.gas_data().owner, Address::from(sponsor_aa));

    Ok(())
}

/// Parses `iota move build <extra_args>` through the real CLI and returns the
/// resulting `Build` command, so the flattened `ProtocolBuildConfigArgs` is
/// exercised exactly as it is on the command line.
fn parse_move_build(extra_args: &[&str]) -> iota_move::build::Build {
    use clap::Parser;

    let argv = ["iota", "move", "build"]
        .into_iter()
        .chain(extra_args.iter().copied());
    match IotaCommand::try_parse_from(argv).unwrap() {
        IotaCommand::Move {
            cmd: iota_move::Command::Build(build),
            ..
        } => build,
        _ => panic!("expected `iota move build`"),
    }
}

#[test]
fn move_build_allow_view_function_flag_is_optional() {
    assert_eq!(
        parse_move_build(&[])
            .protocol_build_config_args
            .allow_view_function,
        None,
    );
    assert_eq!(
        parse_move_build(&["--allow-view-function", "true"])
            .protocol_build_config_args
            .allow_view_function,
        Some(true),
    );
    assert_eq!(
        parse_move_build(&["--allow-view-function", "false"])
            .protocol_build_config_args
            .allow_view_function,
        Some(false),
    );
}

#[test]
fn protocol_build_config_args_resolve_to_protocol_build_config() {
    use iota_move::build::ProtocolBuildConfigArgs;
    use iota_move_build::ProtocolBuildConfig;

    // An unset override resolves to `ProtocolBuildConfig::default()`, which
    // allows view functions.
    assert!(ProtocolBuildConfig::from(ProtocolBuildConfigArgs::default()).allow_view_function);
    // An explicit override wins over the default.
    assert!(
        ProtocolBuildConfig::from(ProtocolBuildConfigArgs {
            allow_view_function: Some(true),
            max_move_package_size: None,
            max_move_system_package_size: None,
        })
        .allow_view_function
    );
    assert!(
        !ProtocolBuildConfig::from(ProtocolBuildConfigArgs {
            allow_view_function: Some(false),
            max_move_package_size: None,
            max_move_system_package_size: None,
        })
        .allow_view_function
    );
}

#[test]
fn protocol_build_config_args_fill_unset_from_keeps_user_overrides() {
    use iota_move::build::ProtocolBuildConfigArgs;
    use iota_move_build::ProtocolBuildConfig;

    // An unset override is populated from the provided defaults.
    let mut args = ProtocolBuildConfigArgs::default();
    args.fill_unset_from(&ProtocolBuildConfig {
        allow_view_function: true,
        max_move_package_size: Some(1234),
        max_move_system_package_size: Some(5678),
    });
    assert_eq!(args.allow_view_function, Some(true));
    assert_eq!(args.max_move_package_size, Some(1234));
    assert_eq!(args.max_move_system_package_size, Some(5678));

    // A command-line override is preserved even when the default differs.
    let mut args = ProtocolBuildConfigArgs {
        allow_view_function: Some(false),
        max_move_package_size: None,
        max_move_system_package_size: None,
    };
    args.fill_unset_from(&ProtocolBuildConfig {
        allow_view_function: true,
        max_move_package_size: Some(1234),
        max_move_system_package_size: Some(5678),
    });
    assert_eq!(args.allow_view_function, Some(false));
    assert_eq!(args.max_move_package_size, Some(1234));
    assert_eq!(args.max_move_system_package_size, Some(5678));
}
