// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    ffi::OsString,
    net::SocketAddr,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::future::join_all;
use iota_common::fatal;
use iota_config::{
    Config, ExecutionCacheConfig, IOTA_CLIENT_CONFIG, IOTA_KEYSTORE_FILENAME, IOTA_NETWORK_CONFIG,
    NodeConfig, PersistedConfig,
    genesis::Genesis,
    node::{AuthorityOverloadConfig, GrpcApiConfig, RunWithRange, StateSnapshotConfig},
    transaction_deny_config::TransactionDenyConfig,
};
use iota_core::{
    authority_aggregator::AuthorityAggregator,
    authority_client::{NetworkAuthorityClient, validator_v2::ValidatorV2API},
};
use iota_grpc_client::read_mask_fields::TransactionField;
use iota_json_rpc_api::{IndexerApiClient, TransactionBuilderClient, WriteApiClient};
use iota_json_rpc_types::{
    IotaObjectDataOptions, IotaObjectResponse, IotaObjectResponseQuery,
    IotaTransactionBlockEffectsAPI, IotaTransactionBlockResponse,
    IotaTransactionBlockResponseOptions,
};
use iota_keys::keystore::{AccountKeystore, FileBasedKeystore, Keystore};
use iota_node::IotaNodeHandle;
use iota_protocol_config::{BaseOverrideGuard, Chain, ProtocolConfig, ProtocolVersion};
use iota_sdk::{
    IotaClient, IotaClientBuilder,
    apis::QuorumDriverApi,
    iota_client_config::{IotaClientConfig, IotaEnv},
    wallet_context::WalletContext,
};
use iota_sdk_crypto::simple::SimpleKeypair;
use iota_sdk_transaction_builder::TransactionBuilder;
use iota_sdk_types::{
    Address, ExecutionStatus, ObjectId, ObjectReference, Transaction, TransactionDigest,
    TransactionEffects, TransactionEvents,
};
use iota_swarm::memory::{Swarm, SwarmBuilder};
use iota_swarm_config::{
    genesis_config::{AccountConfig, DEFAULT_GAS_AMOUNT, GenesisConfig, ValidatorGenesisConfig},
    network_config::{NetworkConfig, NetworkConfigLight},
    network_config_builder::{
        GlobalStateHashV1EnabledCallback, GlobalStateHashV1EnabledConfig, ProtocolVersionsConfig,
        SupportedProtocolVersionsCallback,
    },
    node_config_builder::{FullnodeConfigBuilder, ValidatorConfigBuilder},
    node_config_override::NodeConfigOverride,
};
use iota_test_transaction_builder::TestTransactionBuilder;
use iota_types::{
    base_types::{AuthorityName, ConciseableName},
    committee::{Committee, CommitteeTrait, EpochId},
    crypto::{AccountPrivateKey, get_key_pair},
    effects::TransactionEffectsAPI,
    error::{IotaError, IotaResult},
    iota_system_state::{
        IotaSystemState, IotaSystemStateTrait,
        epoch_start_iota_system_state::EpochStartSystemStateTrait,
    },
    messages_grpc::{HandleCertificateRequestV1, TxStatusUpdate},
    object::Object,
    quorum_driver_types::{ExecuteTransactionRequestType, ExecuteTransactionRequestV1},
    supported_protocol_versions::SupportedProtocolVersions,
    traffic_control::PolicyConfig,
    transaction::{CertifiedTransaction, TransactionEnvelope},
    utils::to_sender_signed_transaction,
};
use jsonrpsee::http_client::{HttpClient, HttpClientBuilder};
use rand::{distr::*, rand_core::UnwrapErr, rngs::SysRng, seq::IndexedRandom};
use tokio::{
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tracing::{error, info};
use typed_store::rocks::disable_fallocate;

const NUM_VALIDATOR: usize = 4;

/// How long the fullnode's gRPC API is asked to wait for an executed
/// transaction to be included in a checkpoint before returning.
const CHECKPOINT_INCLUSION_TIMEOUT_MS: u64 = 60_000;

pub struct FullNodeHandle {
    pub iota_node: IotaNodeHandle,
    pub iota_client: IotaClient,
    pub rpc_client: HttpClient,
    pub rpc_url: String,
}

impl FullNodeHandle {
    pub async fn new(iota_node: IotaNodeHandle, json_rpc_address: SocketAddr) -> Self {
        let rpc_url = format!("http://{json_rpc_address}");
        let rpc_client = HttpClientBuilder::default().build(&rpc_url).unwrap();

        let iota_client = IotaClientBuilder::default().build(&rpc_url).await.unwrap();

        Self {
            iota_node,
            iota_client,
            rpc_client,
            rpc_url,
        }
    }
}

struct Faucet {
    address: Address,
    keypair: Arc<tokio::sync::Mutex<SimpleKeypair>>,
}

pub struct TestCluster {
    pub swarm: Swarm,
    pub wallet: WalletContext,
    pub fullnode_handle: FullNodeHandle,
    faucet: Option<Faucet>,
    _test_speed_overrides: TestSpeedOverridesGuard,
}

/// Sets environment variables while alive, and gives each the value it had
/// before when dropped. So when guards are dropped in the reverse order of
/// their creation, as local variables are, dropping one leaves the others in
/// force.
///
/// [`ProtocolConfig::apply_overrides_for_testing()`] is thread-local and does
/// not reach the tasks a cluster spawns, so tests set protocol config
/// overrides through these environment variables instead, before the cluster
/// is built.
#[must_use = "the override only holds while the guard is alive"]
pub struct ProtocolEnvOverride {
    /// Each variable set, with the value it had before, in the order set.
    previous_values: Vec<(&'static str, Option<OsString>)>,
}

impl ProtocolEnvOverride {
    /// Sets each variable of `overrides` to its value.
    pub fn new(overrides: &[(&'static str, &str)]) -> Self {
        let previous_values = overrides
            .iter()
            .map(|&(key, value)| {
                let previous_value = std::env::var_os(key);
                // SAFETY: called before the cluster is built, on the test
                // thread.
                unsafe { std::env::set_var(key, value) };
                (key, previous_value)
            })
            .collect();

        Self { previous_values }
    }
}

impl Drop for ProtocolEnvOverride {
    fn drop(&mut self) {
        // In reverse order, so a variable set twice gets back the value it
        // had before the first.
        for (key, previous_value) in self.previous_values.iter().rev() {
            // SAFETY: runs on the test thread, outside the cluster's lifetime.
            unsafe {
                match previous_value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

/// Sets the P-COOL protocol flag for every node of a test cluster built while
/// the returned guard is alive. Turning the flow off also turns validator
/// attestation off, since attestation cannot run without the flow.
pub fn override_pcool_flow(enabled: bool) -> ProtocolEnvOverride {
    let flag = enabled.to_string();
    let mut overrides = vec![
        ("IOTA_PROTOCOL_CONFIG_OVERRIDE_ENABLE", "1"),
        (
            "IOTA_PROTOCOL_CONFIG_FEATURE_FLAGS_OVERRIDE_ENABLE_PCOOL_FLOW",
            flag.as_str(),
        ),
    ];
    if !enabled {
        overrides.push((
            "IOTA_PROTOCOL_CONFIG_FEATURE_FLAGS_OVERRIDE_ENABLE_VALIDATOR_ATTESTATION",
            "false",
        ));
    }

    ProtocolEnvOverride::new(&overrides)
}

/// Sets the validator attestation flag for every node of a test cluster built
/// while the returned guard is alive, leaving the P-COOL flow as the protocol
/// version has it.
pub fn override_validator_attestation(enabled: bool) -> ProtocolEnvOverride {
    ProtocolEnvOverride::new(&[
        ("IOTA_PROTOCOL_CONFIG_OVERRIDE_ENABLE", "1"),
        (
            "IOTA_PROTOCOL_CONFIG_FEATURE_FLAGS_OVERRIDE_ENABLE_VALIDATOR_ATTESTATION",
            &enabled.to_string(),
        ),
    ])
}

impl TestCluster {
    pub fn rpc_client(&self) -> &HttpClient {
        &self.fullnode_handle.rpc_client
    }

    pub fn iota_client(&self) -> &IotaClient {
        &self.fullnode_handle.iota_client
    }

    pub fn quorum_driver_api(&self) -> &QuorumDriverApi {
        self.iota_client().quorum_driver_api()
    }

    pub fn rpc_url(&self) -> &str {
        &self.fullnode_handle.rpc_url
    }

    pub fn grpc_url(&self) -> String {
        let grpc_config = self
            .fullnode_handle
            .iota_node
            .with(|node| node.get_config().grpc_api_config.clone());
        format!("http://{}", grpc_config.unwrap_or_default().address)
    }

    /// Create a gRPC client connected to the fullnode's gRPC API.
    pub fn grpc_client(&self) -> iota_grpc_client::GrpcClient {
        iota_grpc_client::GrpcClient::new(self.grpc_url()).expect("failed to create gRPC client")
    }

    /// Create a gRPC-driven [`TransactionBuilder`] for `sender`, resolving
    /// objects and gas through the fullnode's gRPC API.
    pub fn grpc_transaction_builder(
        &self,
        sender: Address,
    ) -> TransactionBuilder<iota_grpc_client::GrpcClient> {
        TransactionBuilder::new(sender).with_client(self.grpc_client())
    }

    pub fn wallet(&mut self) -> &WalletContext {
        &self.wallet
    }

    pub fn wallet_mut(&mut self) -> &mut WalletContext {
        &mut self.wallet
    }

    pub fn get_addresses(&self) -> Vec<Address> {
        self.wallet.get_addresses()
    }

    // Helper function to get the 0th address in WalletContext
    pub fn get_address_0(&self) -> Address {
        self.get_addresses()[0]
    }

    // Helper function to get the 1st address in WalletContext
    pub fn get_address_1(&self) -> Address {
        self.get_addresses()[1]
    }

    // Helper function to get the 2nd address in WalletContext
    pub fn get_address_2(&self) -> Address {
        self.get_addresses()[2]
    }

    pub fn fullnode_config_builder(&self) -> FullnodeConfigBuilder {
        self.swarm.get_fullnode_config_builder()
    }

    pub fn committee(&self) -> Arc<Committee> {
        self.fullnode_handle
            .iota_node
            .with(|node| node.state().epoch_store_for_testing().committee().clone())
    }

    /// Convenience method to start a new fullnode in the test cluster.
    pub async fn spawn_new_fullnode(&mut self) -> FullNodeHandle {
        self.start_fullnode_from_config(
            self.fullnode_config_builder()
                .build(&mut UnwrapErr(SysRng), self.swarm.config()),
        )
        .await
    }

    pub async fn start_fullnode_from_config(&mut self, config: NodeConfig) -> FullNodeHandle {
        let json_rpc_address = config.json_rpc_address;
        let node = self.swarm.spawn_new_node(config).await;
        FullNodeHandle::new(node, json_rpc_address).await
    }

    pub fn all_node_handles(&self) -> Vec<IotaNodeHandle> {
        self.swarm
            .all_nodes()
            .flat_map(|n| n.get_node_handle())
            .collect()
    }

    pub fn all_validator_handles(&self) -> Vec<IotaNodeHandle> {
        self.swarm
            .validator_nodes()
            .map(|n| n.get_node_handle().unwrap())
            .collect()
    }

    pub fn get_validator_pubkeys(&self) -> Vec<AuthorityName> {
        self.swarm.active_validators().map(|v| v.name()).collect()
    }

    pub fn get_genesis(&self) -> Genesis {
        self.swarm.config().genesis.clone()
    }

    pub fn stop_node(&self, name: &AuthorityName) {
        self.swarm.node(name).unwrap().stop();
    }

    pub async fn stop_all_validators(&self) {
        info!("Stopping all validators in the cluster");
        self.swarm.active_validators().for_each(|v| v.stop());
        tokio::time::sleep(Duration::from_secs(3)).await;
    }

    pub async fn start_all_validators(&self) {
        info!("Starting all validators in the cluster");
        for v in self.swarm.validator_nodes() {
            if v.is_running() {
                continue;
            }
            v.start().await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }

    pub async fn start_node(&self, name: &AuthorityName) {
        let node = self.swarm.node(name).unwrap();
        if node.is_running() {
            return;
        }
        node.start().await.unwrap();
    }

    pub async fn spawn_new_validator(
        &mut self,
        genesis_config: ValidatorGenesisConfig,
    ) -> IotaNodeHandle {
        let node_config = ValidatorConfigBuilder::new()
            .build(genesis_config, self.swarm.config().genesis.clone());
        self.swarm.spawn_new_node(node_config).await
    }

    pub fn random_node_restarter(self: &Arc<Self>) -> RandomNodeRestarter {
        RandomNodeRestarter::new(self.clone())
    }

    pub async fn get_reference_gas_price(&self) -> u64 {
        self.iota_client()
            .governance_api()
            .get_reference_gas_price()
            .await
            .expect("failed to get reference gas price")
    }

    pub async fn get_object_from_fullnode_store(&self, object_id: &ObjectId) -> Option<Object> {
        self.fullnode_handle
            .iota_node
            .with(|node| node.state().get_object(object_id))
    }

    pub async fn get_latest_object_ref(&self, object_id: &ObjectId) -> ObjectReference {
        self.get_object_from_fullnode_store(object_id)
            .await
            .unwrap()
            .object_ref()
    }

    pub async fn get_object_or_tombstone_from_fullnode_store(
        &self,
        object_id: ObjectId,
    ) -> ObjectReference {
        self.fullnode_handle
            .iota_node
            .state()
            .get_object_cache_reader()
            .get_latest_object_ref_or_tombstone(object_id)
            .unwrap()
    }

    pub async fn wait_for_run_with_range_shutdown_signal(&self) -> Option<RunWithRange> {
        self.wait_for_run_with_range_shutdown_signal_with_timeout(Duration::from_secs(60))
            .await
    }

    pub async fn wait_for_run_with_range_shutdown_signal_with_timeout(
        &self,
        timeout_dur: Duration,
    ) -> Option<RunWithRange> {
        let mut shutdown_channel_rx = self
            .fullnode_handle
            .iota_node
            .with(|node| node.subscribe_to_shutdown_channel());

        timeout(timeout_dur, async move {
            tokio::select! {
                msg = shutdown_channel_rx.recv() =>
                {
                    match msg {
                        Ok(Some(run_with_range)) => Some(run_with_range),
                        Ok(None) => None,
                        Err(e) => {
                            error!("failed recv from iota-node shutdown channel: {}", e);
                            None
                        },
                    }
                },
            }
        })
            .await
            .expect("timed out waiting for cluster to hit target epoch and recv shutdown signal from iota-node")
    }

    pub async fn wait_for_protocol_version(
        &self,
        target_protocol_version: ProtocolVersion,
    ) -> IotaSystemState {
        self.wait_for_protocol_version_with_timeout(
            target_protocol_version,
            Duration::from_secs(60),
        )
        .await
    }

    pub async fn wait_for_protocol_version_with_timeout(
        &self,
        target_protocol_version: ProtocolVersion,
        timeout_dur: Duration,
    ) -> IotaSystemState {
        timeout(timeout_dur, async move {
            loop {
                let system_state = self.wait_for_epoch(None).await;
                if system_state.protocol_version() >= target_protocol_version.as_u64() {
                    return system_state;
                }
            }
        })
        .await
        .expect("timed out waiting for cluster to target protocol version")
    }

    /// Ask 2f+1 validators to close epoch actively, and wait for the entire
    /// network to reach the next epoch. This requires waiting for both the
    /// fullnode and all validators to reach the next epoch.
    pub async fn force_new_epoch(&self) {
        info!("Starting reconfiguration");
        let start = Instant::now();

        // Close epoch on 2f+1 validators.
        let cur_committee = self
            .fullnode_handle
            .iota_node
            .with(|node| node.state().clone_committee_for_testing());
        let mut cur_stake = 0;
        for node in self.swarm.committee_validators() {
            node.get_node_handle()
                .unwrap()
                .with_async(|node| async {
                    node.close_epoch_for_testing().await.unwrap_or_else(|_| {
                        fatal!(
                            "failed to close epoch for validator {:?}",
                            node.state().name
                        );
                    });
                    cur_stake += cur_committee.weight(&node.state().name);
                })
                .await;
            if cur_stake >= cur_committee.quorum_threshold() {
                break;
            }
        }
        info!("close_epoch complete after {:?}", start.elapsed());

        self.wait_for_epoch(Some(cur_committee.epoch + 1)).await;
        self.wait_for_epoch_all_nodes(cur_committee.epoch + 1).await;

        info!("reconfiguration complete after {:?}", start.elapsed());
    }

    /// To detect whether the network has reached such state, we use the
    /// fullnode as the source of truth, since a fullnode only does epoch
    /// transition when the network has done so.
    /// If target_epoch is specified, wait until the cluster reaches that epoch.
    /// If target_epoch is None, wait until the cluster reaches the next epoch.
    /// Note that this function does not guarantee that every node is at the
    /// target epoch.
    pub async fn wait_for_epoch(&self, target_epoch: Option<EpochId>) -> IotaSystemState {
        self.wait_for_epoch_with_timeout(target_epoch, Duration::from_secs(60))
            .await
    }

    pub async fn wait_for_epoch_on_node(
        &self,
        handle: &IotaNodeHandle,
        target_epoch: Option<EpochId>,
        timeout_dur: Duration,
    ) -> IotaSystemState {
        let mut epoch_rx = handle.with(|node| node.subscribe_to_epoch_change());

        let mut state = None;
        timeout(timeout_dur, async {
            let epoch = handle.with(|node| node.state().epoch_store_for_testing().epoch());
            if Some(epoch) == target_epoch {
                return handle.with(|node| node.state().get_iota_system_state_object_for_testing().unwrap());
            }
            while let Ok(system_state) = epoch_rx.recv().await {
                info!("received epoch {}", system_state.epoch());
                state = Some(system_state.clone());
                match target_epoch {
                    Some(target_epoch) if system_state.epoch() >= target_epoch => {
                        return system_state;
                    }
                    None => {
                        return system_state;
                    }
                    _ => (),
                }
            }
            unreachable!("broken reconfig channel");
        })
            .await
            .unwrap_or_else(|_| {
                error!("timed out waiting for cluster to reach epoch {target_epoch:?}");
                if let Some(state) = state {
                    panic!("timed out waiting for cluster to reach epoch {target_epoch:?}. Current epoch: {}", state.epoch());
                }
                panic!("timed out waiting for cluster to target epoch {target_epoch:?}")
            })
    }

    pub async fn wait_for_epoch_with_timeout(
        &self,
        target_epoch: Option<EpochId>,
        timeout_dur: Duration,
    ) -> IotaSystemState {
        self.wait_for_epoch_on_node(&self.fullnode_handle.iota_node, target_epoch, timeout_dur)
            .await
    }

    pub async fn wait_for_epoch_all_nodes(&self, target_epoch: EpochId) {
        let handles: Vec<_> = self
            .swarm
            .all_nodes()
            .map(|node| node.get_node_handle().unwrap())
            .collect();
        let tasks: Vec<_> = handles
            .iter()
            .map(|handle| {
                handle.with_async(|node| async {
                    let mut retries = 0;
                    loop {
                        let epoch = node.state().epoch_store_for_testing().epoch();
                        if epoch == target_epoch {
                            if let Some(agg) = node.clone_authority_aggregator() {
                                // This is a fullnode, we need to wait for its auth aggregator to reconfigure as well.
                                if agg.committee.epoch() == target_epoch {
                                    break;
                                }
                            } else {
                                // This is a validator, we don't need to check the auth aggregator.
                                break;
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        retries += 1;
                        if retries % 5 == 0 {
                            tracing::warn!(validator=?node.state().name.concise(), "waiting for {retries:?} seconds to reach epoch {target_epoch:?}. Currently at epoch {epoch:?}");
                        }
                    }
                })
            })
            .collect();

        timeout(Duration::from_secs(40), join_all(tasks))
            .await
            .expect("timed out waiting for reconfiguration to complete");
    }

    /// Upgrade the network protocol version, by restarting every validator with
    /// a new supported versions.
    /// Note that we don't restart the fullnode here, and it is assumed that the
    /// fulnode supports the entire version range.
    pub async fn update_validator_supported_versions(
        &self,
        new_supported_versions: SupportedProtocolVersions,
    ) {
        for authority in self.get_validator_pubkeys() {
            self.stop_node(&authority);
            tokio::time::sleep(Duration::from_millis(1000)).await;
            self.swarm
                .node(&authority)
                .unwrap()
                .config()
                .supported_protocol_versions = Some(new_supported_versions);
            self.start_node(&authority).await;
            info!("Restarted validator {}", authority);
        }
    }

    /// Replace one validator's transaction deny config, by restarting it.
    ///
    /// A deny list usually names objects or packages that only exist once the
    /// cluster is running, which is too late for
    /// [`TestClusterBuilder::with_transaction_deny_config`]. The config is read
    /// once, when the node builds its `AuthorityState`, so a restart is the
    /// only way to install a new one — the same procedure an operator follows.
    ///
    /// Restarting leaves the authority clients cached by the fullnode, and so
    /// the ones [`Self::authority_aggregator`] hands out, connected to a node
    /// that is gone. Reach the restarted validator through its node handle
    /// instead, or drive an epoch change first.
    pub async fn update_transaction_deny_config_on(
        &self,
        authority: &AuthorityName,
        transaction_deny_config: TransactionDenyConfig,
    ) {
        self.stop_node(authority);
        tokio::time::sleep(Duration::from_millis(1000)).await;
        self.swarm
            .node(authority)
            .unwrap()
            .config()
            .transaction_deny_config = transaction_deny_config;
        self.start_node(authority).await;
        info!("Restarted validator {}", authority);
    }

    /// Wait for all nodes in the network to upgrade to `protocol_version`.
    pub async fn wait_for_all_nodes_upgrade_to(&self, protocol_version: u64) {
        for h in self.all_node_handles() {
            h.with_async(|node| async {
                while node
                    .state()
                    .epoch_store_for_testing()
                    .epoch_start_state()
                    .protocol_version()
                    .as_u64()
                    != protocol_version
                {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            })
            .await;
        }
    }

    /// Return the highest observed protocol version in the test cluster.
    pub fn highest_protocol_version(&self) -> ProtocolVersion {
        self.all_node_handles()
            .into_iter()
            .map(|h| {
                h.with(|node| {
                    node.state()
                        .epoch_store_for_testing()
                        .epoch_start_state()
                        .protocol_version()
                })
            })
            .max()
            .expect("at least one node must be up to get highest protocol version")
    }

    /// The protocol config for the highest observed protocol version in the
    /// test cluster.
    pub fn protocol_config(&self) -> ProtocolConfig {
        ProtocolConfig::get_for_version(self.highest_protocol_version(), Chain::Unknown)
    }

    pub async fn test_transaction_builder(&self) -> TestTransactionBuilder {
        let (sender, gas) = self.wallet.get_one_gas_object().await.unwrap().unwrap();
        self.test_transaction_builder_with_gas_object(sender, gas)
            .await
    }

    pub async fn test_transaction_builder_with_sender(
        &self,
        sender: Address,
    ) -> TestTransactionBuilder {
        let gas = self
            .wallet
            .get_one_gas_object_owned_by_address(sender)
            .await
            .unwrap()
            .unwrap();
        self.test_transaction_builder_with_gas_object(sender, gas)
            .await
    }

    pub async fn test_transaction_builder_with_gas_object(
        &self,
        sender: Address,
        gas: ObjectReference,
    ) -> TestTransactionBuilder {
        let rgp = self.get_reference_gas_price().await;
        TestTransactionBuilder::new(sender, gas, rgp)
    }

    pub fn sign_transaction(&self, tx: &Transaction) -> TransactionEnvelope {
        self.wallet.sign_transaction(tx)
    }

    pub async fn sign_and_execute_transaction(&self, tx: &Transaction) -> TransactionEffects {
        let tx = self.wallet.sign_transaction(tx);
        self.execute_transaction(tx).await
    }

    /// Execute a transaction via the fullnode's gRPC API and wait for it to be
    /// included in a checkpoint executed by the fullnode, so subsequent reads
    /// on the fullnode observe its outputs. Also expects the effects status to
    /// be `ExecutionStatus::Success`.
    pub async fn execute_transaction(&self, tx: TransactionEnvelope) -> TransactionEffects {
        let executed = self
            .grpc_client()
            .execute_transaction(tx.into())
            .checkpoint_inclusion_timeout_ms(CHECKPOINT_INCLUSION_TIMEOUT_MS)
            .read_mask(TransactionField::EFFECTS_BCS)
            .await
            .unwrap_or_else(|e| panic!("Transaction submission failed: {e}"))
            .into_inner();
        let effects = executed
            .effects()
            .expect("effects are requested in the read mask")
            .effects()
            .expect("effects BCS should deserialize");
        assert!(
            matches!(effects.status(), ExecutionStatus::Success),
            "Transaction failed: {effects:?}"
        );
        effects
    }

    /// Different from `execute_transaction`, this function returns raw
    /// effects and events, and does not check whether the transaction is
    /// executed successfully. It can be used if more details are needed from
    /// the execution results, and if the transaction is expected to fail.
    ///
    /// With the certificate flow, the effects and events are the ones the
    /// validators returned, aggregated manually (without authority
    /// aggregator). To keep the fullnode up-to-date so that latter queries
    /// can read consistent results, the transaction is executed again through
    /// the fullnode's gRPC API.
    ///
    /// With the P-COOL flow there is no certificate to hand to the validators.
    /// The transaction goes through the fullnode's transaction orchestrator,
    /// and the effects are the fullnode's own; they are not compared with the
    /// validators'.
    pub async fn execute_transaction_return_raw_effects(
        &self,
        tx: TransactionEnvelope,
    ) -> anyhow::Result<(TransactionEffects, TransactionEvents)> {
        if self.protocol_config().enable_pcool_flow() {
            return self.execute_transaction_via_orchestrator(tx).await;
        }
        let results = self
            .submit_transaction_to_validators(tx.clone(), &self.get_validator_pubkeys())
            .await?;
        self.grpc_client()
            .execute_transaction(tx.into())
            .checkpoint_inclusion_timeout_ms(CHECKPOINT_INCLUSION_TIMEOUT_MS)
            .read_mask(TransactionField::EFFECTS_BCS)
            .await
            .unwrap();
        Ok(results)
    }

    /// Drives a transaction through the fullnode's transaction orchestrator
    /// and returns the raw effects and events.
    ///
    /// The P-COOL flow has no certificate to hand to individual validators, so
    /// this is the counterpart of `submit_transaction_to_validators` for
    /// callers that only need the raw execution results.
    pub async fn execute_transaction_via_orchestrator(
        &self,
        tx: TransactionEnvelope,
    ) -> anyhow::Result<(TransactionEffects, TransactionEvents)> {
        let orchestrator = self.fullnode_handle.iota_node.with(|node| {
            node.transaction_orchestrator()
                .expect("fullnodes run a transaction orchestrator")
        });
        let (response, _executed_locally) = orchestrator
            .execute_transaction_block(
                ExecuteTransactionRequestV1 {
                    transaction: tx,
                    include_events: true,
                    include_input_objects: false,
                    include_output_objects: false,
                    include_auxiliary_data: false,
                },
                ExecuteTransactionRequestType::WaitForLocalExecution,
                None,
            )
            .await?;
        Ok((
            response.effects.effects,
            response.events.unwrap_or_default(),
        ))
    }

    /// Sends `tx` to one validator with `submit_tx` and returns the single
    /// status update it answers with.
    ///
    /// Opens a new connection to the validator, so it also reaches one that
    /// was restarted, unlike the clients of [`Self::authority_aggregator`].
    pub async fn submit_tx_to_validator(
        &self,
        authority: &AuthorityName,
        tx: TransactionEnvelope,
    ) -> Result<TxStatusUpdate, IotaError> {
        let client = {
            let config = self.swarm.node(authority).unwrap().config();
            NetworkAuthorityClient::connect_lazy(
                &config
                    .network_address
                    .clone()
                    .rewrite_udp_to_tcp()
                    .rewrite_http_to_https(),
                config.network_private_key().public_key(),
            )
        };
        let mut updates = client
            .submit_tx(vec![tx], Some(SocketAddr::new([127, 0, 0, 1].into(), 0)))
            .await?;
        assert_eq!(
            updates.len(),
            1,
            "one transaction gets one status update, got: {updates:?}"
        );
        Ok(updates.remove(0).1)
    }

    /// Sends `tx` to one validator with `submit_tx`, expects the validator to
    /// reject it, and returns the error.
    pub async fn submit_tx_expecting_rejection(
        &self,
        authority: &AuthorityName,
        tx: TransactionEnvelope,
    ) -> IotaError {
        let update = self
            .submit_tx_to_validator(authority, tx)
            .await
            .expect("the submit_tx stream should open");
        let TxStatusUpdate::Rejected { error } = update else {
            panic!("expected the transaction to be rejected, got: {update:?}");
        };
        error
    }

    pub fn authority_aggregator(&self) -> Arc<AuthorityAggregator<NetworkAuthorityClient>> {
        self.fullnode_handle
            .iota_node
            .with(|node| node.clone_authority_aggregator().unwrap())
    }

    pub async fn create_certificate(
        &self,
        tx: TransactionEnvelope,
        client_addr: Option<SocketAddr>,
    ) -> anyhow::Result<CertifiedTransaction> {
        let agg = self.authority_aggregator();
        Ok(agg
            .process_transaction(tx, client_addr)
            .await?
            .into_cert_for_testing())
    }

    /// Execute a transaction on specified list of validators, and bypassing
    /// authority aggregator. This allows us to obtain the return value
    /// directly from validators, so that we can access more information
    /// directly such as the original effects, events and extra objects
    /// returned. This also allows us to control which validator to send
    /// certificates to, which is useful in some tests.
    pub async fn submit_transaction_to_validators(
        &self,
        tx: TransactionEnvelope,
        pubkeys: &[AuthorityName],
    ) -> anyhow::Result<(TransactionEffects, TransactionEvents)> {
        let agg = self.authority_aggregator();
        let certificate = agg
            .process_transaction(tx, None)
            .await?
            .into_cert_for_testing();
        let replies = loop {
            let futures: Vec<_> = agg
                .authority_clients
                .iter()
                .filter_map(|(name, client)| {
                    if pubkeys.contains(name) {
                        Some(client)
                    } else {
                        None
                    }
                })
                .map(|client| {
                    let cert = certificate.clone();
                    async move {
                        client
                            .handle_certificate_v1(
                                HandleCertificateRequestV1::new(cert).with_events(),
                                None,
                            )
                            .await
                    }
                })
                .collect();

            let replies: Vec<_> = futures::future::join_all(futures)
                .await
                .into_iter()
                .filter(|result| match result {
                    Err(e) => !e.to_string().contains("deadline has elapsed"),
                    _ => true,
                })
                .collect();

            if !replies.is_empty() {
                break replies;
            }
        };
        let replies: IotaResult<Vec<_>> = replies.into_iter().collect();
        let replies = replies?;
        let mut all_effects = HashMap::new();
        let mut all_events = HashMap::new();
        for reply in replies {
            let effects = reply.signed_effects.into_data();
            let events = reply.events.unwrap_or_default();
            all_effects.insert(effects.digest(), effects);
            all_events.insert(events.digest(), events);
        }
        assert_eq!(all_effects.len(), 1);
        assert_eq!(all_events.len(), 1);
        Ok((
            all_effects.into_values().next().unwrap(),
            all_events.into_values().next().unwrap(),
        ))
    }

    /// This call sends some funds from the seeded faucet address to the funding
    /// address for the given amount and returns the gas object ref and
    /// transaction digest. This is useful to construct transactions from
    /// the funding address.
    pub async fn fund_address_and_return_gas_and_tx(
        &self,
        rgp: u64,
        amount: Option<u64>,
        funding_address: Address,
    ) -> (ObjectReference, TransactionDigest) {
        let Faucet { address, keypair } = &self
            .faucet
            .as_ref()
            .expect("faucet not initialized: incompatible with `NetworkConfig`.");

        let keypair = &*keypair.lock().await;

        let gas_ref = *self
            .wallet
            .get_gas_objects_owned_by_address(*address, None)
            .await
            .unwrap()
            .first()
            .unwrap();

        let tx_data = TestTransactionBuilder::new(*address, gas_ref, rgp)
            .transfer_iota(amount, funding_address)
            .build();

        let signed_transaction = to_sender_signed_transaction(tx_data, keypair);

        let response = self
            .iota_client()
            .quorum_driver_api()
            .execute_transaction_block(
                signed_transaction,
                IotaTransactionBlockResponseOptions::new().with_effects(),
                Some(ExecuteTransactionRequestType::WaitForLocalExecution),
            )
            .await
            .unwrap();

        let object_ref = response
            .effects
            .as_ref()
            .unwrap()
            .created()
            .first()
            .unwrap()
            .reference;

        let tx_digest = response.digest;

        (object_ref, tx_digest)
    }

    /// This call sends some funds from the seeded faucet address to the funding
    /// address for the given amount and returns the gas object ref. This
    /// is useful to construct transactions from the funding address.
    pub async fn fund_address_and_return_gas(
        &self,
        rgp: u64,
        amount: Option<u64>,
        funding_address: Address,
    ) -> ObjectReference {
        let (object_ref, _tx_digest) = self
            .fund_address_and_return_gas_and_tx(rgp, amount, funding_address)
            .await;
        object_ref
    }

    pub async fn transfer_iota_must_exceed(
        &self,
        sender: Address,
        receiver: Address,
        amount: u64,
    ) -> ObjectId {
        let tx = self
            .test_transaction_builder_with_sender(sender)
            .await
            .transfer_iota(Some(amount), receiver)
            .build();
        let effects = self.sign_and_execute_transaction(&tx).await;
        effects.created().first().unwrap().reference().object_id
    }

    /// Wait to catch up to the given checkpoint sequence
    /// number with a default timeout of 60 sec
    pub async fn wait_for_checkpoint(
        &self,
        checkpoint_sequence_number: u64,
        timeout: Option<Duration>,
    ) {
        let timeout = timeout.unwrap_or(Duration::from_secs(60));
        tokio::time::timeout(timeout, async {
            loop {
                let fullnode_checkpoint = self
                    .fullnode_handle
                    .iota_node
                    .with(|node| {
                        node.state()
                            .get_checkpoint_store()
                            .get_highest_executed_checkpoint_seq_number()
                    })
                    .unwrap();

                match fullnode_checkpoint {
                    Some(c) if c >= checkpoint_sequence_number => break,
                    _ => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        })
        .await
        .expect("timeout waiting for indexer to catchup to checkpoint");
    }

    /// Get all objects owned by an address
    pub async fn get_owned_objects(
        &self,
        address: Address,
        options: Option<IotaObjectDataOptions>,
    ) -> anyhow::Result<Vec<IotaObjectResponse>> {
        let page = self
            .rpc_client()
            .get_owned_objects(
                address,
                options.map(IotaObjectResponseQuery::new_with_options),
                None,
                None,
            )
            .await?;

        Ok(page.data)
    }

    /// Create transactions based on provided object ids
    /// by transferring them from one address to another
    pub async fn transfer_objects(
        &self,
        sender: Address,
        receiver: Address,
        object_ids: Vec<ObjectId>,
        gas: ObjectId,
        options: Option<IotaTransactionBlockResponseOptions>,
    ) -> anyhow::Result<Vec<IotaTransactionBlockResponse>> {
        let mut transaction_block_resp: Vec<IotaTransactionBlockResponse> = Vec::new();

        for id in object_ids {
            let response = self
                .transfer_object(sender, receiver, id, gas, options.clone())
                .await?;

            transaction_block_resp.push(response);
        }

        Ok(transaction_block_resp)
    }

    /// Create a transaction to transfer an object from one address to another.
    /// The object's type must allow public transfers
    pub async fn transfer_object(
        &self,
        sender: Address,
        receiver: Address,
        object_id: ObjectId,
        gas: ObjectId,
        options: Option<IotaTransactionBlockResponseOptions>,
    ) -> anyhow::Result<IotaTransactionBlockResponse> {
        let http_client = self.rpc_client();
        let transaction_bytes = http_client
            .transfer_object(sender, object_id, Some(gas), 10_000_000.into(), receiver)
            .await?;

        let tx = self
            .wallet
            .sign_transaction(&transaction_bytes.to_data().unwrap());

        let (tx_bytes, signatures) = tx.to_tx_bytes_and_signatures();

        let response = http_client
            .execute_transaction_block(
                tx_bytes,
                signatures,
                options,
                Some(ExecuteTransactionRequestType::WaitForLocalExecution.into()),
            )
            .await?;

        Ok(response)
    }

    #[cfg(msim)]
    pub fn set_safe_mode_expected(&self, value: bool) {
        for n in self.all_node_handles() {
            n.with(|node| node.set_safe_mode_expected(value));
        }
    }
}

pub struct RandomNodeRestarter {
    test_cluster: Arc<TestCluster>,

    // How frequently should we kill nodes
    kill_interval: Uniform<Duration>,
    // How long should we wait before restarting them.
    restart_delay: Uniform<Duration>,

    task_handle: Mutex<Option<JoinHandle<()>>>,
}

impl RandomNodeRestarter {
    fn new(test_cluster: Arc<TestCluster>) -> Self {
        Self {
            test_cluster,
            kill_interval: Uniform::new(Duration::from_secs(10), Duration::from_secs(11)).unwrap(),
            restart_delay: Uniform::new(Duration::from_secs(1), Duration::from_secs(2)).unwrap(),
            task_handle: Default::default(),
        }
    }

    pub fn with_kill_interval_secs(mut self, a: u64, b: u64) -> Self {
        self.kill_interval = Uniform::new(Duration::from_secs(a), Duration::from_secs(b)).unwrap();
        self
    }

    pub fn with_restart_delay_secs(mut self, a: u64, b: u64) -> Self {
        self.restart_delay = Uniform::new(Duration::from_secs(a), Duration::from_secs(b)).unwrap();
        self
    }

    pub fn run(&self) {
        let test_cluster = self.test_cluster.clone();
        let kill_interval = self.kill_interval;
        let restart_delay = self.restart_delay;
        let validators = self.test_cluster.get_validator_pubkeys();
        let mut task_handle = self.task_handle.lock().unwrap();
        assert!(task_handle.is_none());
        task_handle.replace(tokio::task::spawn(async move {
            loop {
                let delay = kill_interval.sample(&mut UnwrapErr(SysRng));
                info!("Sleeping {delay:?} before killing a validator");
                sleep(delay).await;

                let validator = validators.choose(&mut UnwrapErr(SysRng)).unwrap();
                info!("Killing validator {:?}", validator.concise());
                test_cluster.stop_node(validator);

                let delay = restart_delay.sample(&mut UnwrapErr(SysRng));
                info!("Sleeping {delay:?} before restarting");
                sleep(delay).await;
                info!("Starting validator {:?}", validator.concise());
                test_cluster.start_node(validator).await;
            }
        }));
    }
}

impl Drop for RandomNodeRestarter {
    fn drop(&mut self) {
        if let Some(handle) = self.task_handle.lock().unwrap().take() {
            handle.abort();
        }
    }
}

/// Replacement protocol config values. Each value replaces the protocol config
/// value only in versions where that value is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TestSpeedOverrides {
    /// Fewer threshold BLS shares make each randomness round cheaper.
    pub random_beacon_reduction_lower_bound: Option<u32>,
    pub random_beacon_min_round_interval_ms: Option<u64>,
}

impl TestSpeedOverrides {
    fn apply(&self, mut cfg: ProtocolConfig) -> ProtocolConfig {
        fn replace<T>(current: Option<T>, value: Option<T>, set: impl FnOnce(T)) {
            if let (Some(_), Some(value)) = (current, value) {
                set(value);
            }
        }
        replace(
            cfg.random_beacon_reduction_lower_bound_as_option(),
            self.random_beacon_reduction_lower_bound,
            |v| cfg.set_random_beacon_reduction_lower_bound_for_testing(v),
        );
        replace(
            cfg.random_beacon_min_round_interval_ms_as_option(),
            self.random_beacon_min_round_interval_ms,
            |v| cfg.set_random_beacon_min_round_interval_ms_for_testing(v),
        );
        cfg
    }
}

/// Protocol config overrides that [`TestClusterBuilder`] applies under the
/// simulator unless [`TestClusterBuilder::with_production_config`] is called.
/// They cut the CPU cost of randomness, which dominates idle simulated
/// networks.
pub const DEFAULT_TEST_SPEED_OVERRIDES: TestSpeedOverrides = TestSpeedOverrides {
    random_beacon_reduction_lower_bound: Some(100),
    random_beacon_min_round_interval_ms: Some(2000),
};

/// The test speed overrides that the test clusters alive in this process run
/// with, and the number of those clusters.
static LIVE_CLUSTERS: Mutex<Option<(Option<TestSpeedOverrides>, usize)>> = Mutex::new(None);

/// Keeps a test cluster's test speed overrides installed while the cluster is
/// alive.
struct TestSpeedOverridesGuard {
    base_override: Option<BaseOverrideGuard>,
}

impl TestSpeedOverridesGuard {
    /// # Panics
    ///
    /// Panics if a test cluster with other test speed overrides is alive in
    /// this process. The overrides apply to every node in the process, so the
    /// nodes of both clusters would run with a mix of both.
    fn install(overrides: Option<TestSpeedOverrides>) -> Self {
        let mut live = LIVE_CLUSTERS
            .lock()
            .expect("no thread panics while holding the live cluster list");
        match &mut *live {
            None => *live = Some((overrides, 1)),
            Some((live_overrides, count)) if *live_overrides == overrides => *count += 1,
            Some((live_overrides, _)) => {
                let live_overrides = *live_overrides;
                drop(live);
                panic!(
                    "a test cluster with test speed overrides {live_overrides:?} is alive in this \
                     process, so a cluster with {overrides:?} cannot be built"
                );
            }
        }
        Self {
            base_override: overrides.map(|overrides| {
                ProtocolConfig::apply_base_overrides_for_testing(move |_, cfg| overrides.apply(cfg))
            }),
        }
    }
}

impl Drop for TestSpeedOverridesGuard {
    fn drop(&mut self) {
        let mut live = LIVE_CLUSTERS
            .lock()
            .expect("no thread panics while holding the live cluster list");
        // Remove the override while holding the lock, so that a cluster built
        // once the count reaches zero never runs with it.
        self.base_override.take();
        if let Some((_, count)) = &mut *live {
            *count -= 1;
            if *count == 0 {
                *live = None;
            }
        }
    }
}

pub struct TestClusterBuilder {
    test_speed_overrides: Option<TestSpeedOverrides>,
    genesis_config: Option<GenesisConfig>,
    network_config: Option<NetworkConfig>,
    additional_objects: Vec<Object>,
    num_validators: Option<usize>,
    fullnode_rpc_port: Option<u16>,
    fullnode_rpc_addr: Option<SocketAddr>,
    enable_fullnode_events: bool,
    disable_fullnode_pruning: bool,
    validator_supported_protocol_versions_config: ProtocolVersionsConfig,
    // Default to validator_supported_protocol_versions_config, but can be overridden.
    fullnode_supported_protocol_versions_config: Option<ProtocolVersionsConfig>,
    num_unpruned_validators: Option<usize>,
    config_dir: Option<PathBuf>,
    authority_overload_config: Option<AuthorityOverloadConfig>,
    transaction_deny_config: Option<TransactionDenyConfig>,
    execution_cache_config: Option<ExecutionCacheConfig>,
    data_ingestion_dir: Option<PathBuf>,
    fullnode_run_with_range: Option<RunWithRange>,
    fullnode_num_epochs_to_retain_for_indexes: Option<u64>,
    fullnode_policy_config: Option<PolicyConfig>,
    fullnode_enable_grpc_api: bool,
    fullnode_state_snapshot_config: Option<StateSnapshotConfig>,
    fullnode_grpc_api_config: Option<GrpcApiConfig>,
    max_submit_position: Option<usize>,
    submit_delay_step_override_millis: Option<u64>,
    validator_global_state_hash_v1_enabled_config: GlobalStateHashV1EnabledConfig,
    disable_address_verification_cooldown: bool,
    chain_override: Option<Chain>,
    node_config_overrides: Vec<NodeConfigOverride>,
}

impl TestClusterBuilder {
    pub fn new() -> Self {
        TestClusterBuilder {
            // Real-time tests keep production timing.
            test_speed_overrides: cfg!(msim).then_some(DEFAULT_TEST_SPEED_OVERRIDES),
            genesis_config: None,
            network_config: None,
            chain_override: None,
            additional_objects: vec![],
            fullnode_rpc_port: None,
            fullnode_rpc_addr: None,
            num_validators: None,
            enable_fullnode_events: false,
            disable_fullnode_pruning: false,
            validator_supported_protocol_versions_config: ProtocolVersionsConfig::Default,
            fullnode_supported_protocol_versions_config: None,
            num_unpruned_validators: None,
            config_dir: None,
            authority_overload_config: None,
            transaction_deny_config: None,
            execution_cache_config: None,
            data_ingestion_dir: None,
            fullnode_run_with_range: None,
            fullnode_num_epochs_to_retain_for_indexes: None,
            fullnode_policy_config: None,
            fullnode_enable_grpc_api: true,
            fullnode_state_snapshot_config: None,
            fullnode_grpc_api_config: None,
            max_submit_position: None,
            submit_delay_step_override_millis: None,
            validator_global_state_hash_v1_enabled_config: GlobalStateHashV1EnabledConfig::Global(
                true,
            ),
            disable_address_verification_cooldown: false,
            node_config_overrides: vec![],
        }
    }

    pub fn with_fullnode_num_epochs_to_retain_for_indexes(mut self, epochs: Option<u64>) -> Self {
        self.fullnode_num_epochs_to_retain_for_indexes = epochs;
        self
    }

    pub fn with_fullnode_run_with_range(mut self, run_with_range: Option<RunWithRange>) -> Self {
        if let Some(run_with_range) = run_with_range {
            self.fullnode_run_with_range = Some(run_with_range);
        }
        self
    }

    pub fn with_fullnode_policy_config(mut self, config: Option<PolicyConfig>) -> Self {
        self.fullnode_policy_config = config;
        self
    }

    pub fn with_fullnode_rpc_port(mut self, rpc_port: u16) -> Self {
        self.fullnode_rpc_port = Some(rpc_port);
        self
    }

    pub fn with_fullnode_rpc_addr(mut self, addr: SocketAddr) -> Self {
        self.fullnode_rpc_addr = Some(addr);
        self
    }

    /// Makes the fullnode publish a formal state snapshot at every epoch
    /// boundary, to the store the config names.
    pub fn with_fullnode_state_snapshot_config(mut self, config: StateSnapshotConfig) -> Self {
        self.fullnode_state_snapshot_config = Some(config);
        self
    }

    /// Enable or disable the fullnode's gRPC API. Enabled by default.
    pub fn with_fullnode_enable_grpc_api(mut self, enable: bool) -> Self {
        self.fullnode_enable_grpc_api = enable;
        self
    }

    pub fn with_fullnode_grpc_api_address(mut self, addr: SocketAddr) -> Self {
        self.fullnode_grpc_api_config
            .get_or_insert_default()
            .address = addr;
        self
    }

    pub fn set_genesis_config(mut self, genesis_config: GenesisConfig) -> Self {
        assert!(self.genesis_config.is_none() && self.network_config.is_none());
        self.genesis_config = Some(genesis_config);
        self
    }

    pub fn set_network_config(mut self, network_config: NetworkConfig) -> Self {
        assert!(self.genesis_config.is_none() && self.network_config.is_none());
        self.network_config = Some(network_config);
        self
    }

    pub fn with_objects<I: IntoIterator<Item = Object>>(mut self, objects: I) -> Self {
        self.additional_objects.extend(objects);
        self
    }

    /// Run with the unmodified protocol config instead of
    /// [`DEFAULT_TEST_SPEED_OVERRIDES`].
    pub fn with_production_config(mut self) -> Self {
        self.test_speed_overrides = None;
        self
    }

    pub fn with_test_speed_overrides(mut self, overrides: TestSpeedOverrides) -> Self {
        self.test_speed_overrides = Some(overrides);
        self
    }

    pub fn with_num_validators(mut self, num: usize) -> Self {
        self.num_validators = Some(num);
        self
    }

    pub fn enable_fullnode_events(mut self) -> Self {
        self.enable_fullnode_events = true;
        self
    }

    pub fn disable_fullnode_pruning(mut self) -> Self {
        self.disable_fullnode_pruning = true;
        self
    }

    pub fn with_epoch_duration_ms(mut self, epoch_duration_ms: u64) -> Self {
        self.get_or_init_genesis_config()
            .parameters
            .epoch_duration_ms = epoch_duration_ms;
        self
    }

    pub fn with_supported_protocol_versions(mut self, c: SupportedProtocolVersions) -> Self {
        self.validator_supported_protocol_versions_config = ProtocolVersionsConfig::Global(c);
        self
    }

    pub fn with_fullnode_supported_protocol_versions_config(
        mut self,
        c: SupportedProtocolVersions,
    ) -> Self {
        self.fullnode_supported_protocol_versions_config = Some(ProtocolVersionsConfig::Global(c));
        self
    }

    pub fn with_protocol_version(mut self, v: ProtocolVersion) -> Self {
        self.get_or_init_genesis_config()
            .parameters
            .protocol_version = v;
        self
    }

    pub fn with_supported_protocol_version_callback(
        mut self,
        func: SupportedProtocolVersionsCallback,
    ) -> Self {
        self.validator_supported_protocol_versions_config =
            ProtocolVersionsConfig::PerValidator(func);
        self
    }

    pub fn with_global_state_hash_v1_enabled_callback(
        mut self,
        func: GlobalStateHashV1EnabledCallback,
    ) -> Self {
        self.validator_global_state_hash_v1_enabled_config =
            GlobalStateHashV1EnabledConfig::PerValidator(func);
        self
    }

    pub fn with_validator_candidates(
        mut self,
        addresses: impl IntoIterator<Item = Address>,
    ) -> Self {
        let min_validator_joining_stake = self
            .get_or_init_genesis_config()
            .protocol_config()
            .min_validator_joining_stake();
        self.get_or_init_genesis_config()
            .accounts
            .extend(addresses.into_iter().map(|address| AccountConfig {
                address: Some(address),
                gas_amounts: vec![DEFAULT_GAS_AMOUNT, min_validator_joining_stake],
            }));
        self
    }

    pub fn with_num_unpruned_validators(mut self, n: usize) -> Self {
        self.num_unpruned_validators = Some(n);
        self
    }

    pub fn with_accounts(mut self, accounts: Vec<AccountConfig>) -> Self {
        self.get_or_init_genesis_config().accounts = accounts;
        self
    }

    pub fn with_additional_accounts(mut self, accounts: Vec<AccountConfig>) -> Self {
        self.get_or_init_genesis_config().accounts.extend(accounts);
        self
    }

    pub fn with_config_dir(mut self, config_dir: PathBuf) -> Self {
        self.config_dir = Some(config_dir);
        self
    }

    pub fn with_authority_overload_config(mut self, config: AuthorityOverloadConfig) -> Self {
        assert!(self.network_config.is_none());
        self.authority_overload_config = Some(config);
        self
    }

    pub fn with_transaction_deny_config(mut self, config: TransactionDenyConfig) -> Self {
        assert!(self.network_config.is_none());
        self.transaction_deny_config = Some(config);
        self
    }

    pub fn with_execution_cache_config(mut self, config: ExecutionCacheConfig) -> Self {
        assert!(self.network_config.is_none());
        self.execution_cache_config = Some(config);
        self
    }

    pub fn with_data_ingestion_dir(mut self, path: PathBuf) -> Self {
        self.data_ingestion_dir = Some(path);
        self
    }

    pub fn with_max_submit_position(mut self, max_submit_position: usize) -> Self {
        self.max_submit_position = Some(max_submit_position);
        self
    }

    pub fn with_submit_delay_step_override_millis(
        mut self,
        submit_delay_step_override_millis: u64,
    ) -> Self {
        self.submit_delay_step_override_millis = Some(submit_delay_step_override_millis);
        self
    }

    /// Disable address verification cooldown for test environments where nodes
    /// frequently restart. This prevents nodes from being blocked from
    /// reconnecting after crashes/restarts.
    pub fn with_disabled_address_verification_cooldown(mut self) -> Self {
        self.disable_address_verification_cooldown = true;
        self
    }

    pub fn with_chain_override(mut self, chain: Chain) -> Self {
        self.chain_override = Some(chain);
        self
    }

    /// Apply the given overrides to every node config the cluster starts with.
    pub fn with_node_config_overrides(
        mut self,
        node_config_overrides: Vec<NodeConfigOverride>,
    ) -> Self {
        self.node_config_overrides = node_config_overrides;
        self
    }

    pub async fn build(mut self) -> TestCluster {
        // Installed before any node starts so that every node sees the same
        // config.
        let test_speed_overrides = TestSpeedOverridesGuard::install(self.test_speed_overrides);

        // We can add a faucet account to the `GenesisConfig` if there was no
        // `NetworkConfig` provided. Only either a `GenesisConfig` or a
        // `NetworkConfig` can be used to configure and build the cluster.
        let faucet = self.network_config.is_none().then(|| {
            let (faucet_address, faucet_key): (Address, AccountPrivateKey) = get_key_pair();
            let accounts = &mut self.get_or_init_genesis_config().accounts;
            accounts.push(AccountConfig {
                address: Some(faucet_address),
                gas_amounts: vec![DEFAULT_GAS_AMOUNT],
            });
            Faucet {
                address: faucet_address,
                keypair: Arc::new(tokio::sync::Mutex::new(SimpleKeypair::from(faucet_key))),
            }
        });

        let swarm = self.start_swarm().await.unwrap();
        let working_dir = swarm.dir();

        let mut wallet_conf: IotaClientConfig =
            PersistedConfig::read(&working_dir.join(IOTA_CLIENT_CONFIG)).unwrap();

        let fullnode = swarm.fullnodes().next().unwrap();
        let json_rpc_address = fullnode.config().json_rpc_address;
        let fullnode_handle =
            FullNodeHandle::new(fullnode.get_node_handle().unwrap(), json_rpc_address).await;

        let mut localnet_env = IotaEnv::new("localnet", fullnode_handle.rpc_url.clone());
        if self.fullnode_enable_grpc_api {
            let grpc_address = fullnode
                .config()
                .grpc_api_config
                .clone()
                .unwrap_or_default()
                .address;
            localnet_env = localnet_env.with_grpc(Some(format!("http://{grpc_address}")));
        }
        wallet_conf.add_env(localnet_env);
        wallet_conf.set_active_env(Some("localnet".to_string()));

        wallet_conf
            .persisted(&working_dir.join(IOTA_CLIENT_CONFIG))
            .save()
            .unwrap();

        let wallet_conf = swarm.dir().join(IOTA_CLIENT_CONFIG);
        let wallet = WalletContext::new(&wallet_conf).unwrap();

        let test_cluster = TestCluster {
            swarm,
            wallet,
            fullnode_handle,
            faucet,
            _test_speed_overrides: test_speed_overrides,
        };
        test_cluster.wait_for_checkpoint(0, None).await;
        test_cluster
    }

    /// Start a Swarm and set up WalletConfig
    async fn start_swarm(&mut self) -> Result<Swarm, anyhow::Error> {
        // Each node opens several databases, and each write-ahead log would
        // otherwise take hundreds of MiB on disk.
        disable_fallocate();

        let mut builder: SwarmBuilder = Swarm::builder()
            .committee_size(
                NonZeroUsize::new(self.num_validators.unwrap_or(NUM_VALIDATOR)).unwrap(),
            )
            .with_objects(self.additional_objects.clone())
            .with_supported_protocol_versions_config(
                self.validator_supported_protocol_versions_config.clone(),
            )
            .with_global_state_hash_v1_enabled_config(
                self.validator_global_state_hash_v1_enabled_config.clone(),
            )
            .with_fullnode_count(1)
            .with_fullnode_supported_protocol_versions_config(
                self.fullnode_supported_protocol_versions_config
                    .clone()
                    .unwrap_or(self.validator_supported_protocol_versions_config.clone()),
            )
            .with_fullnode_run_with_range(self.fullnode_run_with_range)
            .with_fullnode_num_epochs_to_retain_for_indexes(
                self.fullnode_num_epochs_to_retain_for_indexes,
            )
            .with_fullnode_policy_config(self.fullnode_policy_config.clone());

        if let Some(chain) = self.chain_override {
            builder = builder.with_chain_override(chain);
        }

        if let Some(genesis_config) = self.genesis_config.take() {
            builder = builder.with_genesis_config(genesis_config);
        }

        if let Some(network_config) = self.network_config.take() {
            builder = builder.with_network_config(network_config);
        }

        if let Some(authority_overload_config) = self.authority_overload_config.take() {
            builder = builder.with_authority_overload_config(authority_overload_config);
        }

        if let Some(transaction_deny_config) = self.transaction_deny_config.take() {
            builder = builder.with_transaction_deny_config(transaction_deny_config);
        }

        if let Some(execution_cache_config) = self.execution_cache_config.take() {
            builder = builder.with_execution_cache_config(execution_cache_config);
        }

        if let Some(fullnode_rpc_addr) = self.fullnode_rpc_addr {
            builder = builder.with_fullnode_rpc_addr(fullnode_rpc_addr);
        } else if let Some(fullnode_rpc_port) = self.fullnode_rpc_port {
            builder = builder.with_fullnode_rpc_port(fullnode_rpc_port);
        }

        if let Some(num_unpruned_validators) = self.num_unpruned_validators {
            builder = builder.with_num_unpruned_validators(num_unpruned_validators);
        }

        if let Some(config_dir) = self.config_dir.take() {
            builder = builder.dir(config_dir);
        }

        if let Some(data_ingestion_dir) = self.data_ingestion_dir.take() {
            builder = builder.with_data_ingestion_dir(data_ingestion_dir);
        }

        if let Some(max_submit_position) = self.max_submit_position {
            builder = builder.with_max_submit_position(max_submit_position);
        }

        if let Some(submit_delay_step_override_millis) = self.submit_delay_step_override_millis {
            builder =
                builder.with_submit_delay_step_override_millis(submit_delay_step_override_millis);
        }

        if self.disable_fullnode_pruning {
            builder = builder.with_disable_fullnode_pruning();
        }
        builder = builder.with_fullnode_enable_grpc_api(self.fullnode_enable_grpc_api);
        if let Some(config) = self.fullnode_state_snapshot_config.clone() {
            builder = builder.with_fullnode_state_snapshot_config(config);
        }
        if let Some(config) = &self.fullnode_grpc_api_config {
            builder = builder.with_fullnode_grpc_api_config(config.clone());
        }
        if self.disable_address_verification_cooldown {
            builder = builder.with_disabled_address_verification_cooldown();
        }
        if !self.node_config_overrides.is_empty() {
            builder = builder.with_node_config_overrides(self.node_config_overrides.clone());
        }

        let mut swarm = builder.build();
        swarm.launch().await?;

        let dir = swarm.dir();

        let network_path = dir.join(IOTA_NETWORK_CONFIG);
        let wallet_path = dir.join(IOTA_CLIENT_CONFIG);
        let keystore_path = dir.join(IOTA_KEYSTORE_FILENAME);

        // A config directory the swarm was started from already holds the
        // network config its node configs were derived from. Only the tool
        // that wrote that config reads it back.
        if !network_path.exists() {
            let network_config = swarm.config();
            // Create light config to save
            let account_keys = network_config.account_keys.to_vec();
            let network_config_light = NetworkConfigLight::new(
                network_config.validator_configs.clone(),
                account_keys,
                &network_config.genesis,
            );
            network_config_light.save(network_path)?;
        }

        let mut keystore = Keystore::from(FileBasedKeystore::new(&keystore_path)?);
        for key in &swarm.config().account_keys {
            keystore.add_key(None, key.clone())?;
        }

        let active_address = keystore.addresses().first().cloned();

        // Create wallet config with stated authorities port
        IotaClientConfig::new(FileBasedKeystore::new(&keystore_path)?)
            .with_active_address(active_address)
            .save(wallet_path)?;

        // Return network handle
        Ok(swarm)
    }

    fn get_or_init_genesis_config(&mut self) -> &mut GenesisConfig {
        if self.genesis_config.is_none() {
            self.genesis_config = Some(GenesisConfig::for_local_testing());
        }
        self.genesis_config.as_mut().unwrap()
    }
}

impl Default for TestClusterBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_TEST_SPEED_OVERRIDES, TestSpeedOverridesGuard, override_pcool_flow,
        override_validator_attestation,
    };

    /// Test clusters with the same test speed overrides can be alive at the
    /// same time, but not clusters with different ones.
    #[test]
    fn live_clusters_need_the_same_test_speed_overrides() {
        let production = TestSpeedOverridesGuard::install(None);
        let second_production = TestSpeedOverridesGuard::install(None);
        let mixed = std::panic::catch_unwind(|| {
            TestSpeedOverridesGuard::install(Some(DEFAULT_TEST_SPEED_OVERRIDES))
        });
        assert!(mixed.is_err());

        drop(production);
        drop(second_production);
        let _faster = TestSpeedOverridesGuard::install(Some(DEFAULT_TEST_SPEED_OVERRIDES));
    }

    /// Dropping an override leaves an older one that is still alive in force,
    /// also for the variables both of them set.
    #[test]
    fn dropped_override_leaves_older_one_in_force() {
        let read = |key| std::env::var(key).ok();
        let enable = "IOTA_PROTOCOL_CONFIG_OVERRIDE_ENABLE";
        let pcool_flow = "IOTA_PROTOCOL_CONFIG_FEATURE_FLAGS_OVERRIDE_ENABLE_PCOOL_FLOW";
        let attestation =
            "IOTA_PROTOCOL_CONFIG_FEATURE_FLAGS_OVERRIDE_ENABLE_VALIDATOR_ATTESTATION";
        for key in [enable, pcool_flow, attestation] {
            assert_eq!(read(key), None, "the test needs {key} unset");
        }

        let older = override_pcool_flow(false);
        let newer = override_validator_attestation(true);
        assert_eq!(read(attestation).as_deref(), Some("true"));
        drop(newer);
        assert_eq!(read(enable).as_deref(), Some("1"));
        assert_eq!(read(pcool_flow).as_deref(), Some("false"));
        assert_eq!(read(attestation).as_deref(), Some("false"));

        drop(older);
        for key in [enable, pcool_flow, attestation] {
            assert_eq!(read(key), None, "{key} should be unset again");
        }
    }
}
