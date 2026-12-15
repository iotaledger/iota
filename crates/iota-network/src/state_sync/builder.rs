// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, RwLock, atomic::AtomicBool},
};

use anemo::codegen::InboundRequestLayer;
use anemo_tower::{inflight_limit, rate_limit};
use iota_config::{
    node::CheckpointArchiveConfig,
    p2p::{MIN_CHECKPOINT_SUMMARY_SIZE, StateSyncConfig},
};
use iota_types::{messages_checkpoint::VerifiedCheckpoint, storage::WriteStore};
use tap::Pipe;
use tokio::{
    sync::{broadcast, mpsc},
    task::JoinSet,
};

use super::{
    Handle, PeerHeights, StateSyncEventLoop, StateSyncMessage, StateSyncServer,
    metrics::Metrics,
    server::{CheckpointContentsDownloadLimitLayer, Server, SizeLimitLayer},
};

pub struct Builder<S> {
    store: Option<S>,
    config: Option<StateSyncConfig>,
    metrics: Option<Metrics>,
    checkpoint_archive_config: Option<CheckpointArchiveConfig>,
    sync_summaries_to_epoch_end: Arc<AtomicBool>,
}

impl Builder<()> {
    #[expect(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            store: None,
            config: None,
            metrics: None,
            checkpoint_archive_config: None,
            sync_summaries_to_epoch_end: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl<S> Builder<S> {
    pub fn store<NewStore>(self, store: NewStore) -> Builder<NewStore> {
        Builder {
            store: Some(store),
            config: self.config,
            metrics: self.metrics,
            checkpoint_archive_config: self.checkpoint_archive_config,
            sync_summaries_to_epoch_end: self.sync_summaries_to_epoch_end,
        }
    }

    pub fn config(mut self, config: StateSyncConfig) -> Self {
        self.config = Some(config);
        self
    }

    pub fn with_metrics(mut self, registry: &prometheus_filtered::Registry) -> Self {
        self.metrics = Some(Metrics::enabled(registry));
        self
    }

    pub fn checkpoint_archive_config(
        mut self,
        checkpoint_archive_config: Option<CheckpointArchiveConfig>,
    ) -> Self {
        self.checkpoint_archive_config = checkpoint_archive_config;
        self
    }

    /// While `enabled` is set, lets summary sync go past
    /// `max_checkpoints_ahead_of_execution` until the summary that ends the
    /// epoch being executed is stored, and starts content sync for the
    /// checkpoint right above the synced one when its contents are stored.
    /// Its value when state sync starts also decides whether the checkpoints
    /// stored above the verified watermark are verified then.
    /// The node sets it for each epoch in which it waits for its own
    /// checkpoints and so needs that summary to finish an epoch its consensus
    /// can no longer build.
    pub fn sync_summaries_to_epoch_end(mut self, enabled: Arc<AtomicBool>) -> Self {
        self.sync_summaries_to_epoch_end = enabled;
        self
    }
}

impl<S> Builder<S>
where
    S: WriteStore + Clone + Send + Sync + 'static,
{
    /// # Panics
    ///
    /// Panics if `max-checkpoint-summary-size` in the config is below
    /// [`MIN_CHECKPOINT_SUMMARY_SIZE`].
    pub fn build(self) -> (UnstartedStateSync<S>, anemo::Router<anemo::ServicesSealed>) {
        let state_sync_config = self.config.clone().unwrap_or_default();
        let (mut builder, server) = self.build_internal();
        let mut state_sync_server = StateSyncServer::new(server);

        // Apply rate limits from configuration as needed.
        if let Some(limit) = state_sync_config.push_checkpoint_summary_rate_limit {
            state_sync_server = state_sync_server.add_layer_for_push_checkpoint_summary(
                InboundRequestLayer::new(rate_limit::RateLimitLayer::new(
                    governor::Quota::per_second(limit),
                    rate_limit::WaitMode::Block,
                )),
            );
        }
        if let Some(limit) = state_sync_config.get_checkpoint_summary_rate_limit {
            state_sync_server = state_sync_server.add_layer_for_get_checkpoint_summary(
                InboundRequestLayer::new(rate_limit::RateLimitLayer::new(
                    governor::Quota::per_second(limit),
                    rate_limit::WaitMode::Block,
                )),
            );
        }
        if let Some(limit) = state_sync_config.get_checkpoint_contents_rate_limit {
            state_sync_server = state_sync_server.add_layer_for_get_checkpoint_contents(
                InboundRequestLayer::new(rate_limit::RateLimitLayer::new(
                    governor::Quota::per_second(limit),
                    rate_limit::WaitMode::Block,
                )),
            );
        }
        if let Some(limit) = state_sync_config.get_checkpoint_contents_inflight_limit {
            state_sync_server = state_sync_server.add_layer_for_get_checkpoint_contents(
                InboundRequestLayer::new(inflight_limit::InflightLimitLayer::new(
                    limit,
                    inflight_limit::WaitMode::ReturnError,
                )),
            );
        }
        if let Some(limit) = state_sync_config.get_checkpoint_contents_per_checkpoint_limit {
            let layer = CheckpointContentsDownloadLimitLayer::new(limit);
            builder.download_limit_layer = Some(layer.clone());
            state_sync_server = state_sync_server
                .add_layer_for_get_checkpoint_contents(InboundRequestLayer::new(layer));
        }

        let router = anemo::Router::new()
            .add_rpc_service(state_sync_server)
            .route_layer(SizeLimitLayer::new(
                state_sync_config.max_checkpoint_summary_size(),
            ));

        (builder, router)
    }

    /// # Panics
    ///
    /// Panics if `max-checkpoint-summary-size` in the config is below
    /// [`MIN_CHECKPOINT_SUMMARY_SIZE`].
    pub(super) fn build_internal(self) -> (UnstartedStateSync<S>, Server<S>) {
        let Builder {
            store,
            config,
            metrics,
            checkpoint_archive_config,
            sync_summaries_to_epoch_end,
        } = self;
        let store = store.unwrap();
        let config = config.unwrap_or_default();
        let max_checkpoint_summary_size = config.max_checkpoint_summary_size();
        if max_checkpoint_summary_size < MIN_CHECKPOINT_SUMMARY_SIZE {
            panic!(
                "Invalid state sync config: max-checkpoint-summary-size \
                 {max_checkpoint_summary_size} is below the minimum of \
                 {MIN_CHECKPOINT_SUMMARY_SIZE}"
            );
        }
        let metrics = metrics.unwrap_or_else(Metrics::disabled);

        let (sender, mailbox) = mpsc::channel(config.mailbox_capacity());
        let (checkpoint_event_sender, _receiver) =
            broadcast::channel(config.synced_checkpoint_broadcast_channel_capacity());
        let weak_sender = sender.downgrade();
        let handle = Handle {
            sender,
            checkpoint_event_sender: checkpoint_event_sender.clone(),
        };
        let peer_heights = PeerHeights {
            peers: HashMap::new(),
            unprocessed_checkpoints: BTreeMap::new(),
            max_checkpoint_lookahead: config.max_checkpoint_lookahead(),
            max_checkpoint_summary_size: config.max_checkpoint_summary_size(),
            wait_interval_when_no_peer_to_sync_content: config
                .wait_interval_when_no_peer_to_sync_content(),
        }
        .pipe(RwLock::new)
        .pipe(Arc::new);

        let genesis_checkpoint = Arc::new(
            store
                .get_checkpoint_by_sequence_number(0)
                .expect("store should contain genesis checkpoint before building state sync"),
        );

        let server = Server {
            store: store.clone(),
            peer_heights: peer_heights.clone(),
            sender: weak_sender,
            genesis_checkpoint: genesis_checkpoint.clone(),
        };

        (
            UnstartedStateSync {
                config,
                handle,
                mailbox,
                store,
                download_limit_layer: None,
                peer_heights,
                checkpoint_event_sender,
                metrics,
                checkpoint_archive_config,
                genesis_checkpoint,
                sync_summaries_to_epoch_end,
            },
            server,
        )
    }
}

pub struct UnstartedStateSync<S> {
    pub(super) config: StateSyncConfig,
    pub(super) handle: Handle,
    pub(super) mailbox: mpsc::Receiver<StateSyncMessage>,
    pub(super) download_limit_layer: Option<CheckpointContentsDownloadLimitLayer>,
    pub(super) store: S,
    pub(super) peer_heights: Arc<RwLock<PeerHeights>>,
    pub(super) checkpoint_event_sender: broadcast::Sender<VerifiedCheckpoint>,
    pub(super) metrics: Metrics,
    pub(super) checkpoint_archive_config: Option<CheckpointArchiveConfig>,
    /// Cached genesis checkpoint, shared with the RPC server.
    pub(super) genesis_checkpoint: Arc<VerifiedCheckpoint>,
    pub(super) sync_summaries_to_epoch_end: Arc<AtomicBool>,
}

impl<S> UnstartedStateSync<S>
where
    S: WriteStore + Clone + Send + Sync + 'static,
{
    pub(super) fn build(self, network: anemo::Network) -> (StateSyncEventLoop<S>, Handle) {
        let Self {
            config,
            handle,
            mailbox,
            download_limit_layer,
            store,
            peer_heights,
            checkpoint_event_sender,
            metrics,
            checkpoint_archive_config,
            genesis_checkpoint,
            sync_summaries_to_epoch_end,
        } = self;

        (
            StateSyncEventLoop {
                config,
                mailbox,
                weak_sender: handle.sender.downgrade(),
                tasks: JoinSet::new(),
                sync_checkpoint_summaries_task: None,
                sync_checkpoint_contents_task: None,
                wait_for_execution_task: None,
                executed_checkpoint_waited_for: None,
                download_limit_layer,
                store,
                peer_heights,
                checkpoint_event_sender,
                network,
                metrics,
                checkpoint_archive_config,
                sync_checkpoint_from_archive_task: None,
                genesis_checkpoint,
                highest_checkpoint_from_consensus: None,
                sync_summaries_to_epoch_end,
            },
            handle,
        )
    }

    pub fn start(self, network: anemo::Network) -> Handle {
        let (event_loop, handle) = self.build(network);
        tokio::spawn(event_loop.start());

        handle
    }
}
