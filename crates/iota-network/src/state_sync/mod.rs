// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Peer-to-peer data synchronization of checkpoints.
//!
//! This StateSync module is responsible for the synchronization and
//! dissemination of checkpoints and the transactions, and their effects,
//! contained within. This module is *not* responsible for the execution of the
//! transactions included in a checkpoint, that process is left to another
//! component in the system.
//!
//! # High-level Overview of StateSync
//!
//! StateSync discovers new checkpoints via a few different sources:
//! 1. If this node is a Validator, checkpoints will be produced via consensus at which point
//!    consensus can notify state-sync of the new checkpoint via [Handle::send_checkpoint].
//! 2. A peer notifies us of the latest checkpoint which they have synchronized. State-Sync will
//!    also periodically query its peers to discover what their latest checkpoint is.
//!
//! We keep track of two different watermarks:
//! * highest_verified_checkpoint - This is the highest checkpoint header that we've locally
//!   verified. This indicated that we have in our persistent store (and have verified) all
//!   checkpoint headers up to and including this value.
//! * highest_synced_checkpoint - This is the highest checkpoint that we've fully synchronized,
//!   meaning we've downloaded and have in our persistent stores all of the transactions, and their
//!   effects (but not the objects), for all checkpoints up to and including this point. This is the
//!   watermark that is shared with other peers, either via notification or when they query for our
//!   latest checkpoint, and is intended to be used as a guarantee of data availability.
//!
//! The `PeerHeights` struct is used to track the highest_synced_checkpoint
//! watermark for all of our peers.
//!
//! When a new checkpoint is discovered, and we've determined that it is higher
//! than our highest_verified_checkpoint, then StateSync will kick off a task to
//! synchronize and verify all checkpoints between our highest_synced_checkpoint
//! and the newly discovered checkpoint. This process is done by querying one of
//! our peers for the checkpoints we're missing (using the `PeerHeights` struct
//! as a way to intelligently select which peers have the data available for
//! us to query) at which point we will locally verify the signatures on the
//! checkpoint header with the appropriate committee (based on the epoch). As
//! checkpoints are verified, the highest_synced_checkpoint watermark will be
//! ratcheted up.
//!
//! Once we've ratcheted up our highest_verified_checkpoint, and if it is higher
//! than highest_synced_checkpoint, StateSync will then kick off a task to
//! synchronize the contents of all of the checkpoints from
//! highest_synced_checkpoint..=highest_verified_checkpoint. Neither watermark
//! is moved more than `max_checkpoints_ahead_of_execution` checkpoints above
//! the executed one, since synced checkpoints can only be pruned once
//! executed; both resume as execution catches up. After the
//! contents of each checkpoint is fully downloaded, StateSync will update our
//! highest_synced_checkpoint watermark and send out a notification on a
//! broadcast channel indicating that a new checkpoint has been fully
//! downloaded. Notifications on this broadcast channel will always be made in
//! order. StateSync will also send out a notification to its peers of the newly
//! synchronized checkpoint so that it can help other peers synchronize.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    num::NonZeroUsize,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anemo::{PeerId, Request, Response, Result, types::PeerEvent};
use anyhow::{bail, ensure};
use futures::{Future, FutureExt, StreamExt, stream::FuturesOrdered};
use iota_config::p2p::StateSyncConfig;
use iota_data_ingestion_core::{
    DataIngestionMetrics, IndexerExecutor, IngestionLimit, IngestionResult, ReaderOptions,
    ShimProgressStore, Worker, WorkerPool,
    reader::v2::{CheckpointReaderConfig, RemoteUrl},
};
use iota_macros::fail_point;
use iota_sdk_types::{CheckpointDigest, EndOfEpochData};
use iota_types::{
    committee::Committee,
    messages_checkpoint::{
        CertifiedCheckpointSummary as Checkpoint, CheckpointSequenceNumber, CheckpointSummaryExt,
        FullCheckpointContents, VerifiedCheckpoint,
    },
    storage::WriteStore,
};
use prometheus_filtered::Registry;
use rand::RngExt;
use tap::{TapFallible, TapOptional};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument, trace, warn};

mod generated {
    include!(concat!(env!("OUT_DIR"), "/iota.StateSync.rs"));
}
mod builder;
mod metrics;
mod server;
#[cfg(test)]
mod tests;
mod worker;

pub use builder::{Builder, UnstartedStateSync};
pub use generated::{
    state_sync_client::StateSyncClient,
    state_sync_server::{StateSync, StateSyncServer},
};
use iota_config::node::CheckpointArchiveConfig;
use iota_storage::verify_checkpoint;
use metrics::Metrics;
use server::CheckpointContentsDownloadLimitLayer;
pub use server::{
    GetCheckpointAvailabilityResponse, GetCheckpointSummaryRequest, StateSyncHandshake,
};
use worker::{StateSyncReducer, StateSyncWorker};

const PEER_BALANCER_SELECTION_WINDOW: usize = 10;

/// Caps the memory the archive reader may hold in downloaded checkpoints that
/// have not been inserted yet. Without it the reader keeps downloading until it
/// is `MAX_CHECKPOINTS_IN_PROGRESS` checkpoints ahead, which is a lot of memory
/// while the reducer waits for execution to catch up.
const CHECKPOINT_ARCHIVE_DATA_LIMIT: usize = 256 * 1024 * 1024;

/// A handle to the StateSync subsystem.
///
/// This handle can be cloned and shared. Once all copies of a StateSync
/// system's Handle have been dropped, the StateSync system will be gracefully
/// shutdown.
#[derive(Clone, Debug)]
pub struct Handle {
    sender: mpsc::Sender<StateSyncMessage>,
    checkpoint_event_sender: broadcast::Sender<VerifiedCheckpoint>,
}

impl Handle {
    /// Send a newly minted checkpoint from Consensus to StateSync so that it
    /// can be disseminated to other nodes on the network.
    ///
    /// # Invariant
    ///
    /// Consensus must only notify StateSync of new checkpoints that have been
    /// fully committed to persistent storage. This includes
    /// CheckpointContents and all Transactions and TransactionEffects
    /// included therein.
    pub async fn send_checkpoint(&self, checkpoint: VerifiedCheckpoint) {
        self.sender
            .send(StateSyncMessage::VerifiedCheckpoint(Box::new(checkpoint)))
            .await
            .unwrap()
    }

    /// Subscribe to the stream of checkpoints that have been fully synchronized
    /// and downloaded.
    pub fn subscribe_to_synced_checkpoints(&self) -> broadcast::Receiver<VerifiedCheckpoint> {
        self.checkpoint_event_sender.subscribe()
    }
}

/// Minimum interval between batched log messages for pruned checkpoint sync
/// failures, to avoid flooding the log when many tasks fail simultaneously.
const PRUNED_SYNC_LOG_INTERVAL: Duration = Duration::from_secs(30);

struct PeerHeights {
    /// Table used to track the highest checkpoint for each of our peers.
    peers: HashMap<PeerId, PeerStateSyncInfo>,
    /// Summaries from peers that are not verified yet, at most one per
    /// sequence number, each with the peer that sent it.
    unprocessed_checkpoints: BTreeMap<CheckpointSequenceNumber, (Checkpoint, PeerId)>,
    /// How far above the highest verified checkpoint a summary from a peer can
    /// be and still be stored.
    max_checkpoint_lookahead: u64,
    /// Largest serialized size of a summary from a peer that can be stored.
    max_checkpoint_summary_size: usize,

    // The amount of time to wait before retry if there are no peers to sync content from.
    wait_interval_when_no_peer_to_sync_content: Duration,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct PeerStateSyncInfo {
    /// The digest of the Peer's genesis checkpoint.
    genesis_checkpoint_digest: CheckpointDigest,
    /// Indicates if this Peer is on the same chain as us.
    on_same_chain_as_us: bool,
    /// Highest checkpoint sequence number we know of for this Peer.
    height: CheckpointSequenceNumber,
    /// lowest available checkpoint watermark for this Peer.
    /// This defaults to 0 for now.
    lowest: CheckpointSequenceNumber,
}

impl PeerHeights {
    pub fn highest_known_checkpoint_sequence_number(&self) -> Option<CheckpointSequenceNumber> {
        self.peers
            .values()
            .filter_map(|info| info.on_same_chain_as_us.then_some(info.height))
            .max()
    }

    pub fn peers_on_same_chain(&self) -> impl Iterator<Item = (&PeerId, &PeerStateSyncInfo)> {
        self.peers
            .iter()
            .filter(|(_peer_id, info)| info.on_same_chain_as_us)
    }

    // Returns a bool that indicates if the update was done successfully.
    //
    // This will return false if the given peer doesn't have an entry or is not on
    // the same chain as us
    #[instrument(level = "debug", skip_all, fields(peer_id=?peer_id, checkpoint=?checkpoint.sequence_number()))]
    pub fn update_peer_info(
        &mut self,
        peer_id: PeerId,
        checkpoint: Checkpoint,
        low_watermark: Option<CheckpointSequenceNumber>,
        highest_verified_checkpoint: CheckpointSequenceNumber,
    ) -> bool {
        debug!("Update peer info");

        if !self.update_peer_height(peer_id, checkpoint.sequence_number(), low_watermark) {
            return false;
        }
        self.insert_peer_checkpoint(checkpoint, peer_id, highest_verified_checkpoint);

        true
    }

    /// Records `info` for `peer_id` and returns whether the peer is on our
    /// chain. A peer already marked as not on our chain stays marked. The
    /// cached summaries of a peer that is not on our chain are dropped.
    #[instrument(level = "debug", skip_all, fields(peer_id=?peer_id, lowest = ?info.lowest, height = ?info.height))]
    pub fn insert_peer_info(&mut self, peer_id: PeerId, info: PeerStateSyncInfo) -> bool {
        use std::collections::hash_map::Entry;
        debug!("Insert peer info");

        let (was_on_same_chain, on_same_chain) = match self.peers.entry(peer_id) {
            Entry::Occupied(mut entry) => {
                // If there's already an entry and the genesis checkpoint digests match then
                // update the maximum height. Otherwise we'll use the more
                // recent one
                let entry = entry.get_mut();
                let was_on_same_chain = entry.on_same_chain_as_us;
                if entry.genesis_checkpoint_digest == info.genesis_checkpoint_digest {
                    entry.height = std::cmp::max(entry.height, info.height);
                    entry.lowest = info.lowest;
                } else {
                    *entry = PeerStateSyncInfo {
                        on_same_chain_as_us: entry.on_same_chain_as_us && info.on_same_chain_as_us,
                        ..info
                    };
                }
                (was_on_same_chain, entry.on_same_chain_as_us)
            }
            // A peer that is not in `peers` has no cached summaries.
            Entry::Vacant(entry) => (false, entry.insert(info).on_same_chain_as_us),
        };
        if was_on_same_chain && !on_same_chain {
            self.remove_checkpoints_from(peer_id);
        }
        on_same_chain
    }

    /// Updates the peer's height without storing any checkpoint data.
    /// Returns false if the peer doesn't exist or is not on the same chain.
    pub fn update_peer_height(
        &mut self,
        peer_id: PeerId,
        height: CheckpointSequenceNumber,
        low_watermark: Option<CheckpointSequenceNumber>,
    ) -> bool {
        let info = match self.peers.get_mut(&peer_id) {
            Some(info) if info.on_same_chain_as_us => info,
            _ => return false,
        };

        info.height = std::cmp::max(height, info.height);
        if let Some(low_watermark) = low_watermark {
            info.lowest = low_watermark;
        }

        true
    }

    /// Records a peer from its handshake and returns whether it is on our
    /// chain, as [`Self::insert_peer_info`] does. Also stores the peer's
    /// highest synced checkpoint if the peer is on our chain and
    /// `highest_verified_checkpoint` is given.
    pub fn insert_peer_from_handshake(
        &mut self,
        peer_id: PeerId,
        handshake: server::StateSyncHandshake,
        our_genesis_digest: &CheckpointDigest,
        highest_verified_checkpoint: Option<CheckpointSequenceNumber>,
    ) -> bool {
        let genesis_checkpoint_digest = *handshake.genesis_checkpoint.digest();
        let on_same_chain = self.insert_peer_info(
            peer_id,
            PeerStateSyncInfo {
                genesis_checkpoint_digest,
                on_same_chain_as_us: genesis_checkpoint_digest == *our_genesis_digest,
                height: handshake.highest_synced_checkpoint.sequence_number(),
                lowest: handshake.lowest_available_checkpoint,
            },
        );
        if let (true, Some(highest_verified_checkpoint)) =
            (on_same_chain, highest_verified_checkpoint)
        {
            self.insert_peer_checkpoint(
                handshake.highest_synced_checkpoint,
                peer_id,
                highest_verified_checkpoint,
            );
        }
        on_same_chain
    }

    /// Returns whether a handshake from `peer_id` with `genesis_digest` can
    /// lead to storing a summary: the genesis is ours and the peer is not
    /// marked as not on our chain.
    pub fn may_store_from_handshake(
        &self,
        peer_id: &PeerId,
        genesis_digest: &CheckpointDigest,
        our_genesis_digest: &CheckpointDigest,
    ) -> bool {
        genesis_digest == our_genesis_digest
            && self
                .peers
                .get(peer_id)
                .is_none_or(|info| info.on_same_chain_as_us)
    }

    /// Returns whether `peer_id` is known and on our chain.
    pub fn is_on_same_chain(&self, peer_id: &PeerId) -> bool {
        self.peers
            .get(peer_id)
            .is_some_and(|info| info.on_same_chain_as_us)
    }

    /// Marks `peer_id` as not on our chain and drops its cached summaries.
    pub fn mark_peer_as_not_on_same_chain(&mut self, peer_id: PeerId) {
        // Only peers on our chain have cached summaries.
        if let Some(info) = self.peers.get_mut(&peer_id) {
            let was_on_same_chain = info.on_same_chain_as_us;
            info.on_same_chain_as_us = false;
            if was_on_same_chain {
                self.remove_checkpoints_from(peer_id);
            }
        }
    }

    /// Forgets `peer_id` and drops its cached summaries.
    pub fn remove_peer(&mut self, peer_id: PeerId) {
        if self
            .peers
            .remove(&peer_id)
            .is_some_and(|info| info.on_same_chain_as_us)
        {
            self.remove_checkpoints_from(peer_id);
        }
    }

    /// Drops cached summaries at or below `sequence_number`.
    pub fn cleanup_old_checkpoints(&mut self, sequence_number: CheckpointSequenceNumber) {
        self.unprocessed_checkpoints = match sequence_number.checked_add(1) {
            Some(first_kept) => self.unprocessed_checkpoints.split_off(&first_kept),
            None => BTreeMap::new(),
        };
    }

    /// Drops cached summaries above `sequence_number`. Peers push their
    /// latest checkpoint as they sync it, and the periodic query records each
    /// peer's tip, so without this the ones state sync is not going to
    /// process yet pile up for as long as it holds back.
    pub fn cleanup_checkpoints_above(&mut self, sequence_number: CheckpointSequenceNumber) {
        if let Some(first_dropped) = sequence_number.checked_add(1) {
            self.unprocessed_checkpoints.split_off(&first_dropped);
        }
    }

    /// Stores a checkpoint summary that `sender` sent. Summaries at or below
    /// `highest_verified_checkpoint`, more than `max_checkpoint_lookahead`
    /// above it, or larger than `max_checkpoint_summary_size` are dropped.
    pub fn insert_peer_checkpoint(
        &mut self,
        checkpoint: Checkpoint,
        sender: PeerId,
        highest_verified_checkpoint: CheckpointSequenceNumber,
    ) {
        let sequence_number = checkpoint.sequence_number();
        if sequence_number <= highest_verified_checkpoint
            || sequence_number
                > highest_verified_checkpoint.saturating_add(self.max_checkpoint_lookahead)
        {
            debug!(
                sequence_number,
                highest_verified_checkpoint,
                max_lookahead = self.max_checkpoint_lookahead,
                "not storing checkpoint summary outside the lookahead window"
            );
            return;
        }
        if self.is_cache_full() {
            self.cleanup_old_checkpoints(highest_verified_checkpoint);
            if self.is_cache_full() {
                debug!(
                    sequence_number,
                    max_lookahead = self.max_checkpoint_lookahead,
                    "not storing checkpoint summary because the cache is full"
                );
                return;
            }
        }
        // `insert_checkpoint` drops a summary at a sequence number that is
        // already stored, so skip serializing it to measure its size.
        if !self.unprocessed_checkpoints.contains_key(&sequence_number)
            && self.exceeds_summary_size_limit(&checkpoint)
        {
            return;
        }
        self.insert_checkpoint(checkpoint, sender);
    }

    /// Returns whether the cache holds `max_checkpoint_lookahead` summaries.
    fn is_cache_full(&self) -> bool {
        u64::try_from(self.unprocessed_checkpoints.len()).unwrap_or(u64::MAX)
            >= self.max_checkpoint_lookahead
    }

    /// Returns whether `checkpoint` is larger than
    /// `max_checkpoint_summary_size` when serialized.
    pub fn exceeds_summary_size_limit(&self, checkpoint: &Checkpoint) -> bool {
        // Requests are size-checked while still compressed, so a summary that
        // passed that check can still be much larger here.
        let size = bcs::serialized_size(checkpoint).unwrap_or(usize::MAX);
        if size <= self.max_checkpoint_summary_size {
            return false;
        }
        debug!(
            sequence_number = checkpoint.sequence_number(),
            size,
            max_size = self.max_checkpoint_summary_size,
            "checkpoint summary exceeds the size limit"
        );
        true
    }

    /// Stores a checkpoint that `sender` sent, at most one per sequence
    /// number: a checkpoint with the same sequence number as a stored one is
    /// dropped.
    pub fn insert_checkpoint(&mut self, checkpoint: Checkpoint, sender: PeerId) {
        match self
            .unprocessed_checkpoints
            .entry(checkpoint.sequence_number())
        {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((checkpoint, sender));
            }
            std::collections::btree_map::Entry::Occupied(entry) => trace!(
                sequence_number = entry.key(),
                "dropping checkpoint summary at a sequence number that is already stored"
            ),
        }
    }

    /// Drops every cached summary that `sender` sent.
    pub fn remove_checkpoints_from(&mut self, sender: PeerId) {
        self.unprocessed_checkpoints.retain(
            |_sequence_number, (_checkpoint, checkpoint_sender)| *checkpoint_sender != sender,
        );
    }

    /// Returns the cached summary at `sequence_number` and the peer that sent
    /// it.
    pub fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<(&Checkpoint, PeerId)> {
        self.unprocessed_checkpoints
            .get(&sequence_number)
            .map(|(checkpoint, sender)| (checkpoint, *sender))
    }

    #[cfg(test)]
    pub fn set_wait_interval_when_no_peer_to_sync_content(&mut self, duration: Duration) {
        self.wait_interval_when_no_peer_to_sync_content = duration;
    }

    pub fn wait_interval_when_no_peer_to_sync_content(&self) -> Duration {
        self.wait_interval_when_no_peer_to_sync_content
    }
}

// PeerBalancer is an Iterator that selects peers based on RTT with some added
// randomness.
#[derive(Clone)]
struct PeerBalancer {
    network: anemo::Network,
    peers: VecDeque<(anemo::Peer, PeerStateSyncInfo)>,
    requested_checkpoint: Option<CheckpointSequenceNumber>,
    request_type: PeerCheckpointRequestType,
}

#[derive(Clone)]
enum PeerCheckpointRequestType {
    Summary,
    Content,
}

impl PeerBalancer {
    pub fn new(
        network: &anemo::Network,
        peer_heights: Arc<RwLock<PeerHeights>>,
        request_type: PeerCheckpointRequestType,
    ) -> Self {
        let mut peers: Vec<_> = peer_heights
            .read()
            .unwrap()
            .peers_on_same_chain()
            // Filter out any peers who we aren't connected with.
            .filter_map(|(peer_id, info)| {
                network
                    .peer(*peer_id)
                    .map(|peer| (peer.connection_rtt(), peer, *info))
            })
            .collect();
        peers.sort_by_key(|(rtt_a, _, _)| *rtt_a);
        Self {
            network: network.clone(),
            peers: peers
                .into_iter()
                .map(|(_, peer, info)| (peer, info))
                .collect(),
            requested_checkpoint: None,
            request_type,
        }
    }

    pub fn with_checkpoint(mut self, checkpoint: CheckpointSequenceNumber) -> Self {
        self.requested_checkpoint = Some(checkpoint);
        self
    }
}

impl Iterator for PeerBalancer {
    type Item = StateSyncClient<anemo::Peer>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.peers.is_empty() {
            let idx = rand::rng()
                .random_range(0..std::cmp::min(PEER_BALANCER_SELECTION_WINDOW, self.peers.len()));

            // Remove the selected peer
            let (peer, info) = self.peers.remove(idx).unwrap();
            let requested_checkpoint = self.requested_checkpoint.unwrap_or(0);

            // Skip peers that have disconnected since the balancer was
            // constructed.
            if self.network.peer(peer.peer_id()).is_none() {
                continue;
            }

            match &self.request_type {
                // Summary will never be pruned
                PeerCheckpointRequestType::Summary if info.height >= requested_checkpoint => {
                    return Some(StateSyncClient::new(peer));
                }
                PeerCheckpointRequestType::Content
                    if info.height >= requested_checkpoint
                        && info.lowest <= requested_checkpoint =>
                {
                    return Some(StateSyncClient::new(peer));
                }
                _ => {}
            }
        }
        None
    }
}

#[derive(Clone, Debug)]
enum StateSyncMessage {
    /// Node will send this to StateSyncEventLoop in order to kick off the state
    /// sync process.
    StartSyncJob,
    // Validators will send this to the StateSyncEventLoop in order to kick off notifying our
    // peers of the new checkpoint.
    VerifiedCheckpoint(Box<VerifiedCheckpoint>),
    // Notification that the checkpoint content sync task will send to the event loop in the event
    // it was able to successfully sync a checkpoint's contents. If multiple checkpoints were
    // synced at the same time, only the highest checkpoint is sent.
    SyncedCheckpoint(Box<VerifiedCheckpoint>),
}

/// Reason a checkpoint content sync failed.
enum ContentSyncError {
    /// The checkpoint is below all peers' pruning watermark.
    /// No peer will ever serve this content; it must come from archive.
    PrunedOnAllPeers {
        checkpoint: Box<VerifiedCheckpoint>,
        lowest_peer_watermark: CheckpointSequenceNumber,
        connected_peers: usize,
        known_peers: usize,
    },
    /// A transient failure: network error, timeout, or no peers currently
    /// connected. Retrying may succeed.
    Transient {
        checkpoint: Box<VerifiedCheckpoint>,
        /// Lowest pruning watermark across connected peers, if any are
        /// connected.
        lowest_peer_watermark: Option<CheckpointSequenceNumber>,
        connected_peers: usize,
        known_peers: usize,
    },
}

struct StateSyncEventLoop<S> {
    config: StateSyncConfig,

    mailbox: mpsc::Receiver<StateSyncMessage>,
    /// Weak reference to our own mailbox
    weak_sender: mpsc::WeakSender<StateSyncMessage>,

    /// A set of all spawned tasks.
    tasks: JoinSet<()>,
    sync_checkpoint_summaries_task: Option<AbortHandle>,
    sync_checkpoint_contents_task: Option<AbortHandle>,
    /// Ends once `executed_checkpoint_waited_for` is executed. See
    /// [`Self::maybe_wait_for_execution`].
    wait_for_execution_task: Option<AbortHandle>,
    executed_checkpoint_waited_for: Option<CheckpointSequenceNumber>,
    download_limit_layer: Option<CheckpointContentsDownloadLimitLayer>,

    store: S,
    peer_heights: Arc<RwLock<PeerHeights>>,
    checkpoint_event_sender: broadcast::Sender<VerifiedCheckpoint>,
    network: anemo::Network,
    metrics: Metrics,

    sync_checkpoint_from_archive_task: Option<AbortHandle>,
    checkpoint_archive_config: Option<CheckpointArchiveConfig>,
    /// Cached genesis checkpoint, shared with the RPC server.
    genesis_checkpoint: Arc<VerifiedCheckpoint>,
    /// The highest checkpoint received from consensus, or found by
    /// [`Self::note_stored_contents_above_synced`]. Until the content sync
    /// task marks it synced, it is a reason to run that task whatever the
    /// peers report.
    highest_checkpoint_from_consensus: Option<CheckpointSequenceNumber>,
    sync_summaries_to_epoch_end: Arc<AtomicBool>,
}

impl<S> StateSyncEventLoop<S>
where
    S: WriteStore + Clone + Send + Sync + 'static,
{
    // Note: A great deal of care is taken to ensure that all event handlers are
    // non-asynchronous and that the only "await" points are from the select
    // macro picking which event to handle. This ensures that the event loop is
    // able to process events at a high speed and reduce the chance for building
    // up a backlog of events to process.
    pub async fn start(mut self) {
        info!("State-Synchronizer started");

        self.config.pinned_checkpoints.sort();
        if self.sync_summaries_to_epoch_end.load(Ordering::Relaxed) {
            self.verify_stored_checkpoints_above_watermark();
        }

        let mut interval = tokio::time::interval(self.config.interval_period());
        let mut peer_events = {
            let (subscriber, peers) = self.network.subscribe().unwrap();
            for peer_id in peers {
                self.exchange_handshake_with_peer(peer_id);
            }
            subscriber
        };
        let (
            target_checkpoint_contents_sequence_sender,
            target_checkpoint_contents_sequence_receiver,
        ) = watch::channel(0);

        // Spawn tokio task to update metrics periodically in the background
        let (_sender, receiver) = oneshot::channel();
        tokio::spawn(update_checkpoint_watermark_metrics(
            receiver,
            self.store.clone(),
            self.metrics.clone(),
        ));

        // Start checkpoint contents sync loop.
        let task = sync_checkpoint_contents(
            self.network.clone(),
            self.store.clone(),
            self.peer_heights.clone(),
            self.weak_sender.clone(),
            self.checkpoint_event_sender.clone(),
            self.config.checkpoint_content_download_concurrency(),
            self.config.checkpoint_content_download_tx_concurrency(),
            self.config.checkpoint_content_timeout(),
            target_checkpoint_contents_sequence_receiver,
        );
        let task_handle = self.tasks.spawn(task);
        self.sync_checkpoint_contents_task = Some(task_handle);

        // Start archive based checkpoint content sync loop.
        // TODO: Consider switching to sync from archive only on startup.
        // Right now because the peer set is fixed at startup, a node may eventually
        // end up with peers who have all purged their local state. In such a scenario
        // it will be stuck until restart when it ends up with a different set
        // of peers. Once the discovery mechanism can dynamically identify and
        // connect to other peers on the network, we will rely on sync from
        // archive as a fall back.
        let task = sync_checkpoint_contents_from_checkpoint_archive(
            self.network.clone(),
            self.checkpoint_archive_config.clone(),
            self.config.max_checkpoints_ahead_of_execution(),
            self.config.pinned_checkpoints.clone(),
            self.store.clone(),
            self.peer_heights.clone(),
            self.metrics.clone(),
        );
        let task_handle = self.tasks.spawn(task);
        self.sync_checkpoint_from_archive_task = Some(task_handle);

        // Start main loop.
        loop {
            tokio::select! {
                now = interval.tick() => {
                    // Query the latest checkpoint of connected peers that are on the
                    // same chain as us. And check if download_limit_layer needs to be pruned or not.
                    self.handle_tick(now.into_std());
                },
                maybe_message = self.mailbox.recv() => {
                    // Handle StateSyncMessage.
                    // Once all handles to our mailbox have been dropped this
                    // will yield `None` and we can terminate the event loop
                    if let Some(message) = maybe_message {
                        self.handle_message(message);
                    } else {
                        break;
                    }
                },
                peer_event = peer_events.recv() => {
                    // Handle new and closed peer connections.
                    self.handle_peer_event(peer_event);
                },
                // Resolve the spawned tasks.
                Some(task_result) = self.tasks.join_next() => {
                    match task_result {
                        Ok(()) => {},
                        Err(e) => {
                            if e.is_cancelled() {
                                // Avoid crashing on ungraceful shutdown
                            } else if e.is_panic() {
                                // Propagate panics.
                                std::panic::resume_unwind(e.into_panic());
                            } else {
                                panic!("task failed: {e}");
                            }
                        },
                    };

                    // The sync_checkpoint_contents task is expected to run indefinitely.
                    if matches!(&self.sync_checkpoint_contents_task, Some(t) if t.is_finished()) {
                        panic!("sync_checkpoint_contents task unexpectedly terminated")
                    }

                    // Clean up sync_checkpoint_summaries_task if it's finished.
                    if matches!(&self.sync_checkpoint_summaries_task, Some(t) if t.is_finished()) {
                        self.sync_checkpoint_summaries_task = None;
                    }

                    // The sync_checkpoint_from_archive_task task is expected to run indefinitely.
                    if matches!(&self.sync_checkpoint_from_archive_task, Some(t) if t.is_finished()) {
                        panic!("sync_checkpoint_from_archive task unexpectedly terminated")
                    }
                },
            }

            self.maybe_start_checkpoint_summary_sync_task();
            self.maybe_trigger_checkpoint_contents_sync_task(
                &target_checkpoint_contents_sequence_sender,
            );
            self.maybe_wait_for_execution();
        }

        info!("State-Synchronizer ended");
    }

    fn handle_message(&mut self, message: StateSyncMessage) {
        debug!("Received message: {:?}", message);
        match message {
            StateSyncMessage::StartSyncJob => self.maybe_start_checkpoint_summary_sync_task(),
            StateSyncMessage::VerifiedCheckpoint(checkpoint) => {
                self.handle_checkpoint_from_consensus(checkpoint)
            }
            // After we've successfully synced a checkpoint we can notify our peers
            StateSyncMessage::SyncedCheckpoint(checkpoint) => {
                self.spawn_notify_peers_of_checkpoint(*checkpoint)
            }
        }
    }

    // Handle a checkpoint that we received from consensus
    #[instrument(level = "trace", name = "checkpoint_received_from_consensus", skip_all)]
    fn handle_checkpoint_from_consensus(&mut self, checkpoint: Box<VerifiedCheckpoint>) {
        // Always check previous_digest matches in case there is a gap between
        // state sync and consensus.
        let prev_digest = *self.store.get_checkpoint_by_sequence_number(checkpoint.sequence_number() - 1)
            .unwrap_or_else(|| panic!("Got checkpoint {} from consensus but cannot find checkpoint {} in certified_checkpoints", checkpoint.sequence_number(), checkpoint.sequence_number() - 1))
            .digest();
        if checkpoint.previous_digest != Some(prev_digest) {
            panic!(
                "Checkpoint {} from consensus has mismatched previous_digest, expected: {:?}, actual: {:?}",
                checkpoint.sequence_number(),
                Some(prev_digest),
                checkpoint.previous_digest
            );
        }

        let latest_checkpoint = {
            let _span = tracing::trace_span!(
                "try_get_highest_verified_checkpoint",
                sequence_number = checkpoint.sequence_number(),
            )
            .entered();

            self.store
                .try_get_highest_verified_checkpoint()
                .expect("store operation should not fail")
        };

        // If this is an older checkpoint, just ignore it
        if latest_checkpoint.sequence_number() >= checkpoint.sequence_number() {
            return;
        }

        let checkpoint = *checkpoint;
        let next_sequence_number = latest_checkpoint.sequence_number().checked_add(1).unwrap();
        if checkpoint.sequence_number() > next_sequence_number {
            debug!(
                "consensus sent too new of a checkpoint, expecting: {}, got: {}",
                next_sequence_number,
                checkpoint.sequence_number()
            );
        }

        // Because checkpoint from consensus sends in order, when we have checkpoint n,
        // we must have all of the checkpoints before n from either state sync or
        // consensus.
        #[cfg(debug_assertions)]
        {
            let _ = (next_sequence_number..=checkpoint.sequence_number())
                .map(|n| {
                    let checkpoint = self
                        .store
                        .get_checkpoint_by_sequence_number(n)
                        .unwrap_or_else(|| panic!("store should contain checkpoint {n}"));
                    self.store
                        .get_full_checkpoint_contents(&checkpoint.contents_digest)
                        .unwrap_or_else(|| {
                            panic!(
                                "store should contain checkpoint contents for {:?}",
                                checkpoint.contents_digest
                            )
                        });
                })
                .collect::<Vec<_>>();
        }

        self.insert_next_epoch_committee(&checkpoint);

        {
            let _span = tracing::trace_span!(
                "try_update_synced_verified_checkpoint",
                sequence_number = checkpoint.sequence_number(),
            )
            .entered();

            self.store
                .try_update_highest_verified_checkpoint(&checkpoint)
                .expect("store operation should not fail");
            self.highest_checkpoint_from_consensus = self
                .highest_checkpoint_from_consensus
                .max(Some(checkpoint.sequence_number()));

            // INVARIANT: checkpoint contents must exist in the store for
            // every checkpoint up to the synced watermark. The checkpoint
            // executor will panic if it encounters missing contents.
            //
            // State sync may have verified the checkpoints before this one
            // and still be downloading their contents. The store then leaves
            // the watermark where it is, and the content sync task marks this
            // checkpoint synced once it gets past them, finding its contents
            // in the store.
            let synced = self
                .store
                .try_update_highest_synced_checkpoint(&checkpoint)
                .expect("store operation should not fail");
            if !synced {
                debug!(
                    "checkpoint {} from consensus waits for the contents of the checkpoints before it",
                    checkpoint.sequence_number(),
                );
                return;
            }
            if checkpoint.next_epoch_committee().is_some() {
                fail_point!("synced-end-of-epoch-checkpoint");
            }
        }

        // We don't care if no one is listening as this is a broadcast channel
        let _ = self.checkpoint_event_sender.send(checkpoint.clone());

        // Notify connected peers of the new checkpoint
        self.spawn_notify_peers_of_checkpoint(checkpoint);
    }

    /// If `checkpoint` is the last checkpoint of an epoch, stores the next
    /// epoch's committee, which verifying that epoch's checkpoints needs. This
    /// can happen before this validator's reconfiguration finishes, because
    /// state sync does not reconfigure.
    // TODO: make CheckpointAggregator use WriteStore so we don't need to do this
    // committee insertion in two places (only in `insert_checkpoint`).
    fn insert_next_epoch_committee(&self, checkpoint: &VerifiedCheckpoint) {
        let Some(EndOfEpochData {
            next_epoch_committee,
            ..
        }) = checkpoint.end_of_epoch_data.as_ref()
        else {
            return;
        };
        let _span = tracing::trace_span!(
            "store_next_committee",
            sequence_number = checkpoint.sequence_number(),
        )
        .entered();

        let committee = Committee::from_committee_members(
            checkpoint.epoch().checked_add(1).unwrap(),
            next_epoch_committee,
        );
        self.store
            .try_insert_committee(committee)
            .expect("store operation should not fail");
    }

    /// Moves the verified watermark over the checkpoints stored right above
    /// it, which have all been verified: the checkpoint aggregator stores a
    /// checkpoint it certified, and summary sync one it verified, before the
    /// watermark moves.
    ///
    /// A node that stopped in between keeps such a checkpoint above the
    /// watermark. After a restart the aggregator certifies only the
    /// checkpoints after the highest one stored, so it does not send that
    /// checkpoint again, and when it is the last checkpoint of an epoch no
    /// later checkpoint moves the watermark past it.
    ///
    /// # Panics
    ///
    /// Panics if the store cannot be read or written, or if a stored
    /// checkpoint's `previous_digest` is not the digest of the checkpoint
    /// below it. Every stored checkpoint is certified, and certified
    /// checkpoints form a single chain, so a mismatch means the local store
    /// is corrupt and the node must not go on from it.
    fn verify_stored_checkpoints_above_watermark(&self) {
        let mut highest_verified = self
            .store
            .try_get_highest_verified_checkpoint()
            .expect("reading the verified watermark from the store should succeed");
        let previously_verified = highest_verified.sequence_number();
        while let Some(checkpoint) = self.store.get_checkpoint_by_sequence_number(
            highest_verified
                .sequence_number()
                .checked_add(1)
                .expect("the verified checkpoint is below the highest sequence number"),
        ) {
            if checkpoint.previous_digest != Some(*highest_verified.digest()) {
                panic!(
                    "Stored checkpoint {} has mismatched previous_digest, expected: {:?}, actual: {:?}",
                    checkpoint.sequence_number(),
                    Some(*highest_verified.digest()),
                    checkpoint.previous_digest
                );
            }
            self.insert_next_epoch_committee(&checkpoint);
            self.store
                .try_update_highest_verified_checkpoint(&checkpoint)
                .expect("updating the verified watermark in the store should succeed");
            highest_verified = checkpoint;
        }
        if highest_verified.sequence_number() > previously_verified {
            info!(
                "Verified the stored checkpoints {}..={} above the verified watermark",
                previously_verified + 1,
                highest_verified.sequence_number(),
            );
        }
    }

    fn handle_peer_event(
        &mut self,
        peer_event: Result<PeerEvent, tokio::sync::broadcast::error::RecvError>,
    ) {
        use tokio::sync::broadcast::error::RecvError;

        match peer_event {
            Ok(PeerEvent::NewPeer(peer_id)) => {
                self.exchange_handshake_with_peer(peer_id);
            }
            Ok(PeerEvent::LostPeer(peer_id, _)) => {
                self.peer_heights.write().unwrap().remove_peer(peer_id);
            }

            Err(RecvError::Closed) => {
                panic!("PeerEvent channel shouldn't be able to be closed");
            }

            Err(RecvError::Lagged(_)) => {
                trace!("State-Sync fell behind processing PeerEvents");
            }
        }
    }

    /// Sends our state sync handshake to a newly connected peer. This
    /// registers us in the peer's `peer_heights` immediately — no round-trip
    /// queries needed. The peer returns its own state in the response so we
    /// can register it before any pushed checkpoints arrive.
    fn exchange_handshake_with_peer(&mut self, peer_id: PeerId) {
        if let Some(peer) = self.network.peer(peer_id) {
            let our_genesis_digest = *self.genesis_checkpoint.digest();
            let genesis_checkpoint = self.genesis_checkpoint.as_ref().clone().into_inner();
            let highest_synced_checkpoint = self
                .store
                .try_get_highest_synced_checkpoint()
                .expect("store operation should not fail")
                .into_inner();
            let lowest_available_checkpoint = self
                .store
                .try_get_lowest_available_checkpoint()
                .expect("store operation should not fail");

            let handshake = server::StateSyncHandshake {
                genesis_checkpoint,
                highest_synced_checkpoint,
                lowest_available_checkpoint,
            };
            let timeout = self.config.timeout();
            let peer_heights = self.peer_heights.clone();
            let weak_sender = self.weak_sender.clone();
            let store = self.store.clone();
            let network = self.network.clone();
            self.tasks.spawn(async move {
                let mut client = StateSyncClient::new(peer);
                // Retry with exponential backoff (100ms, 200ms, 400ms, 800ms,
                // 1.6s) until the peer acknowledges. The peer may not be
                // fully ready yet.
                const MAX_RETRIES: u32 = 5;
                for attempt in 0..MAX_RETRIES {
                    let request = Request::new(handshake.clone()).with_timeout(timeout);
                    match client.exchange_state_sync_handshake(request).await {
                        Ok(response) => {
                            // Register the remote peer from the response so
                            // that subsequent checkpoint pushes from them are
                            // accepted immediately.
                            let their = response.into_inner();
                            let may_store = peer_heights.read().unwrap().may_store_from_handshake(
                                &peer_id,
                                their.genesis_checkpoint.digest(),
                                &our_genesis_digest,
                            );
                            let highest_verified_checkpoint = may_store.then(|| {
                                store
                                    .try_get_highest_verified_checkpoint_seq_number()
                                    .expect("store operation should not fail")
                            });
                            let on_same_chain = {
                                let mut peer_heights = peer_heights.write().unwrap();
                                // anemo drops the connection before it reports
                                // the peer as lost, so a peer that is still
                                // connected here is removed again when that
                                // report comes.
                                network.peer(peer_id).is_some()
                                    && peer_heights.insert_peer_from_handshake(
                                        peer_id,
                                        their,
                                        &our_genesis_digest,
                                        highest_verified_checkpoint,
                                    )
                            };
                            // Kick the event loop so it can start syncing.
                            if on_same_chain {
                                if let Some(sender) = weak_sender.upgrade() {
                                    let _ = sender.send(StateSyncMessage::StartSyncJob).await;
                                }
                            }
                            return;
                        }
                        Err(e) => {
                            debug!(attempt, "handshake exchange failed, retrying: {e:?}");

                            // Wait before retrying with exponential backoff.
                            tokio::time::sleep(Duration::from_millis(100 * 2u64.pow(attempt)))
                                .await;
                        }
                    }
                }
            });
        }
    }

    fn handle_tick(&mut self, _now: std::time::Instant) {
        let task = query_peers_for_their_latest_checkpoint(
            self.network.clone(),
            self.peer_heights.clone(),
            self.weak_sender.clone(),
            self.config.timeout(),
            self.store.clone(),
        );
        self.tasks.spawn(task);

        if let Some(highest_known_checkpoint) = self
            .peer_heights
            .read()
            .unwrap()
            .highest_known_checkpoint_sequence_number()
        {
            self.metrics
                .set_highest_known_checkpoint(highest_known_checkpoint);
        }

        // Peers push their latest checkpoint as they sync it, and nothing
        // reads the ones above the sync target until execution advances. Drop
        // them here rather than next to the gate, which does not run while a
        // summary sync task is in flight — and one of those can run for a
        // whole bound's worth of checkpoints.
        if let Some(highest_checkpoint_to_sync) = self.highest_checkpoint_to_sync() {
            self.peer_heights
                .write()
                .unwrap()
                .cleanup_checkpoints_above(highest_checkpoint_to_sync);
        }
        // Otherwise only a summary sync task drops summaries at or below the
        // highest verified checkpoint, and that checkpoint can also advance
        // through consensus or the checkpoint archive, with no such task.
        let highest_verified_checkpoint = self
            .store
            .try_get_highest_verified_checkpoint_seq_number()
            .expect("store operation should not fail");
        self.peer_heights
            .write()
            .unwrap()
            .cleanup_old_checkpoints(highest_verified_checkpoint);

        if let Some(layer) = self.download_limit_layer.as_ref() {
            layer.maybe_prune_map();
        }

        if self.sync_summaries_to_epoch_end.load(Ordering::Relaxed) {
            self.note_stored_contents_above_synced();
        }
    }

    /// Counts the checkpoint right above the synced watermark as a reason to
    /// run the content sync task when its contents are in the store, as for a
    /// checkpoint from consensus.
    ///
    /// After a restart a node can hold checkpoints it verified whose contents
    /// only it can provide, such as the last checkpoint of an epoch that no
    /// node executed: no checkpoint comes from consensus after it, and no peer
    /// reports it. The node's own replay puts their contents in the store.
    fn note_stored_contents_above_synced(&mut self) {
        let highest_synced = self
            .store
            .try_get_highest_synced_checkpoint_seq_number()
            .expect("store operation should not fail");
        if self.highest_checkpoint_from_consensus > Some(highest_synced)
            || self
                .peer_heights
                .read()
                .unwrap()
                .highest_known_checkpoint_sequence_number()
                > Some(highest_synced)
        {
            return;
        }
        let next = highest_synced
            .checked_add(1)
            .expect("the synced checkpoint is below the highest sequence number");
        let Some(checkpoint) = self.store.get_checkpoint_by_sequence_number(next) else {
            return;
        };
        if self
            .store
            .get_full_checkpoint_contents_by_sequence_number(next)
            .or_else(|| {
                self.store
                    .get_full_checkpoint_contents(&checkpoint.contents_digest)
            })
            .is_some()
        {
            self.highest_checkpoint_from_consensus = Some(next);
        }
    }

    /// The highest checkpoint state sync may take on right now: the highest
    /// one known to be on peers, held back by `summary_sync_target`.
    /// `None` when no peer on our chain is known.
    fn highest_checkpoint_to_sync(&self) -> Option<CheckpointSequenceNumber> {
        let highest_known_checkpoint = self
            .peer_heights
            .read()
            .unwrap()
            .highest_known_checkpoint_sequence_number()?;
        let highest_executed_checkpoint = self
            .store
            .try_get_highest_executed_checkpoint_seq_number()
            .expect("store operation should not fail");
        if !self.sync_summaries_to_epoch_end.load(Ordering::Relaxed) {
            return Some(checkpoint_sync_target(
                highest_known_checkpoint,
                highest_executed_checkpoint,
                self.config.max_checkpoints_ahead_of_execution(),
            ));
        }
        let highest_verified_checkpoint = self
            .store
            .try_get_highest_verified_checkpoint()
            .expect("store operation should not fail");
        Some(summary_sync_target(
            highest_known_checkpoint,
            highest_executed_checkpoint,
            highest_verified_checkpoint.sequence_number(),
            self.config.max_checkpoints_ahead_of_execution(),
            self.epoch_end_pending(highest_executed_checkpoint, &highest_verified_checkpoint),
        ))
    }

    /// Whether the summary that ends the epoch being executed is not verified
    /// yet.
    fn epoch_end_pending(
        &self,
        highest_executed_checkpoint: Option<CheckpointSequenceNumber>,
        highest_verified_checkpoint: &VerifiedCheckpoint,
    ) -> bool {
        let executing_epoch = match highest_executed_checkpoint {
            Some(seq) => {
                let executed = self
                    .store
                    .try_get_checkpoint_by_sequence_number(seq)
                    .expect("store operation should not fail")
                    .expect("executed checkpoint should be in the store");
                executed.epoch() + u64::from(executed.next_epoch_committee().is_some())
            }
            None => 0,
        };
        highest_verified_checkpoint.epoch() < executing_epoch
            || (highest_verified_checkpoint.epoch() == executing_epoch
                && highest_verified_checkpoint.next_epoch_committee().is_none())
    }

    /// Starts syncing checkpoint summaries if there are peers that have a
    /// higher known checkpoint than us, up to
    /// `max_checkpoints_ahead_of_execution` above the executed watermark. Only
    /// one sync task is allowed to run at a time.
    fn maybe_start_checkpoint_summary_sync_task(&mut self) {
        // Only run one sync task at a time
        if self.sync_checkpoint_summaries_task.is_some() {
            return;
        }

        let highest_processed_checkpoint = self
            .store
            .try_get_highest_verified_checkpoint()
            .expect("store operation should not fail");

        let Some(target) = self.highest_checkpoint_to_sync() else {
            return;
        };

        if highest_processed_checkpoint.sequence_number() < target {
            // Start sync job
            let concurrency =
                NonZeroUsize::new(self.config.checkpoint_header_download_concurrency())
                    .expect("checkpoint-header-download-concurrency must be non-zero");
            let task = sync_to_checkpoint(
                self.network.clone(),
                self.store.clone(),
                self.peer_heights.clone(),
                self.metrics.clone(),
                self.config.pinned_checkpoints.clone(),
                concurrency,
                self.config.timeout(),
                target,
            )
            .map(|result| match result {
                Ok(()) => {}
                Err(e) => {
                    info!("error syncing checkpoint summary: {e}");
                }
            });
            let task_handle = self.tasks.spawn(task);
            self.sync_checkpoint_summaries_task = Some(task_handle);
        }
    }

    /// Triggers the checkpoint contents sync task if the sync target is above
    /// highest_synced_checkpoint and there are peers that have
    /// highest_known_checkpoint > highest_synced_checkpoint.
    fn maybe_trigger_checkpoint_contents_sync_task(
        &mut self,
        target_sequence_channel: &watch::Sender<CheckpointSequenceNumber>,
    ) {
        let highest_verified_checkpoint = self
            .store
            .try_get_highest_verified_checkpoint_seq_number()
            .expect("store operation should not fail");
        let highest_synced_checkpoint = self
            .store
            .try_get_highest_synced_checkpoint_seq_number()
            .expect("store operation should not fail");
        let highest_executed_checkpoint = self
            .store
            .try_get_highest_executed_checkpoint_seq_number()
            .expect("store operation should not fail");
        let target = checkpoint_sync_target(
            highest_verified_checkpoint,
            highest_executed_checkpoint,
            self.config.max_checkpoints_ahead_of_execution(),
        );

        if target > highest_synced_checkpoint
            // Skip if we aren't connected to any peers that can help, unless a
            // checkpoint from consensus waits for the task: its contents are
            // in the store already.
            && (self
                .peer_heights
                .read()
                .unwrap()
                .highest_known_checkpoint_sequence_number()
                > Some(highest_synced_checkpoint)
                || self.highest_checkpoint_from_consensus > Some(highest_synced_checkpoint))
        {
            let _ = target_sequence_channel.send_if_modified(|num| {
                let new_num = target;
                if *num == new_num {
                    return false;
                }
                *num = new_num;
                true
            });
        }
    }

    /// While execution holds the summary or content sync target back, starts
    /// a task that ends once the next checkpoint is executed, so that the
    /// event loop raises the targets right then rather than on its next tick
    /// or peer message.
    ///
    /// Waits for each checkpoint at most once: with a store whose
    /// `wait_for_executed_checkpoint` resolves right away, the task would
    /// otherwise wake the event loop over and over.
    ///
    /// # Panics
    ///
    /// Panics if the store cannot be read, or if the peer heights lock is
    /// poisoned by a thread that panicked while holding it.
    fn maybe_wait_for_execution(&mut self) {
        if self
            .wait_for_execution_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }

        let highest_executed_checkpoint = self
            .store
            .try_get_highest_executed_checkpoint_seq_number()
            .expect("store operation should not fail");
        let highest_verified_checkpoint = self
            .store
            .try_get_highest_verified_checkpoint_seq_number()
            .expect("store operation should not fail");
        let highest_known_checkpoint = self
            .peer_heights
            .read()
            .expect("peer heights lock should not be poisoned")
            .highest_known_checkpoint_sequence_number()
            .unwrap_or(0);
        let highest_available = highest_known_checkpoint.max(highest_verified_checkpoint);
        if checkpoint_sync_target(
            highest_available,
            highest_executed_checkpoint,
            self.config.max_checkpoints_ahead_of_execution(),
        ) == highest_available
        {
            return;
        }

        let next_executed_checkpoint =
            highest_executed_checkpoint.map_or(0, |sequence_number| sequence_number + 1);
        if self.executed_checkpoint_waited_for == Some(next_executed_checkpoint) {
            return;
        }
        self.executed_checkpoint_waited_for = Some(next_executed_checkpoint);
        let store = self.store.clone();
        let task_handle = self.tasks.spawn(async move {
            store
                .wait_for_executed_checkpoint(next_executed_checkpoint)
                .await;
        });
        self.wait_for_execution_task = Some(task_handle);
    }

    fn spawn_notify_peers_of_checkpoint(&mut self, checkpoint: VerifiedCheckpoint) {
        let task = notify_peers_of_checkpoint(
            self.network.clone(),
            self.peer_heights.clone(),
            checkpoint,
            self.config.timeout(),
        );
        self.tasks.spawn(task);
    }
}

/// Sends a notification of the new checkpoint to all connected peers that are
/// on the same chain as us.
async fn notify_peers_of_checkpoint(
    network: anemo::Network,
    peer_heights: Arc<RwLock<PeerHeights>>,
    checkpoint: VerifiedCheckpoint,
    timeout: Duration,
) {
    let futs = peer_heights
        .read()
        .unwrap()
        // Filter out any peers who is not on the same chain as us
        .peers_on_same_chain()
        // Filter out any peers who we know already have a checkpoint higher than this one
        .filter_map(|(peer_id, info)| {
            (checkpoint.sequence_number() > info.height).then_some(peer_id)
        })
        // Filter out any peers who we aren't connected with
        .flat_map(|peer_id| network.peer(*peer_id))
        .map(StateSyncClient::new)
        .map(|mut client| {
            let request = Request::new(checkpoint.inner().clone()).with_timeout(timeout);
            async move { client.push_checkpoint_summary(request).await }
        })
        .collect::<Vec<_>>();
    futures::future::join_all(futs).await;
}

/// Queries a peer for their highest_synced_checkpoint and lowest available
/// checkpoint watermark.
async fn query_peer_for_latest_info(
    client: &mut StateSyncClient<anemo::Peer>,
    timeout: Duration,
) -> Option<(Checkpoint, CheckpointSequenceNumber)> {
    let request = Request::new(()).with_timeout(timeout);
    let response = client
        .get_checkpoint_availability(request)
        .await
        .map(Response::into_inner);
    match response {
        Ok(GetCheckpointAvailabilityResponse {
            highest_synced_checkpoint,
            lowest_available_checkpoint,
        }) => Some((highest_synced_checkpoint, lowest_available_checkpoint)),
        Err(status) => {
            trace!("get_checkpoint_availability request failed: {status:?}");
            None
        }
    }
}

/// Queries and update the latest checkpoint of connected peers that are on the
/// same chain as us. If the received highest checkpoint of any peer is higher
/// than the current one, we will start syncing via
/// StateSyncMessage::StartSyncJob.
#[instrument(level = "debug", skip_all)]
async fn query_peers_for_their_latest_checkpoint<S>(
    network: anemo::Network,
    peer_heights: Arc<RwLock<PeerHeights>>,
    sender: mpsc::WeakSender<StateSyncMessage>,
    timeout: Duration,
    store: S,
) where
    S: WriteStore,
{
    let peer_heights = &peer_heights;
    let store = &store;
    let futs = peer_heights
        .read()
        .unwrap()
        .peers_on_same_chain()
        // Filter out any peers who we aren't connected with
        .flat_map(|(peer_id, _info)| network.peer(*peer_id))
        .map(|peer| {
            let peer_id = peer.peer_id();
            let mut client = StateSyncClient::new(peer);

            async move {
                let (highest_checkpoint, low_watermark) =
                    query_peer_for_latest_info(&mut client, timeout).await?;
                let highest_verified_checkpoint = store
                    .try_get_highest_verified_checkpoint_seq_number()
                    .expect("store operation should not fail");
                let highest_checkpoint_seq = highest_checkpoint.sequence_number();
                peer_heights
                    .write()
                    .unwrap()
                    .update_peer_info(
                        peer_id,
                        highest_checkpoint,
                        Some(low_watermark),
                        highest_verified_checkpoint,
                    )
                    .then_some(highest_checkpoint_seq)
            }
        })
        .collect::<Vec<_>>();

    debug!("Query {} peers for latest checkpoint", futs.len());

    let highest_checkpoint_seq = futures::future::join_all(futs)
        .await
        .into_iter()
        .flatten()
        .max();

    let our_highest_seq = peer_heights
        .read()
        .unwrap()
        .highest_known_checkpoint_sequence_number();

    debug!(
        "Our highest checkpoint {our_highest_seq:?}, peers' highest checkpoint {highest_checkpoint_seq:?}"
    );

    let _new_checkpoint = match (highest_checkpoint_seq, our_highest_seq) {
        (Some(theirs), None) => theirs,
        (Some(theirs), Some(ours)) if theirs > ours => theirs,
        _ => return,
    };

    if let Some(sender) = sender.upgrade() {
        let _ = sender.send(StateSyncMessage::StartSyncJob).await;
    }
}

/// `pinned_checkpoints` must be sorted by sequence number.
fn pinned_checkpoint_digest(
    pinned_checkpoints: &[(CheckpointSequenceNumber, CheckpointDigest)],
    sequence_number: CheckpointSequenceNumber,
) -> Option<CheckpointDigest> {
    pinned_checkpoints
        .binary_search_by_key(&sequence_number, |(seq_num, _digest)| *seq_num)
        .ok()
        .map(|index| pinned_checkpoints[index].1)
}

/// Returns whether `checkpoint` is the checkpoint pinned at its sequence
/// number. Returns an error if another digest is pinned at that sequence
/// number.
///
/// `pinned_checkpoints` must be sorted by sequence number.
fn is_pinned_checkpoint(
    pinned_checkpoints: &[(CheckpointSequenceNumber, CheckpointDigest)],
    checkpoint: &Checkpoint,
) -> Result<bool> {
    let Some(pinned_digest) =
        pinned_checkpoint_digest(pinned_checkpoints, checkpoint.sequence_number())
    else {
        return Ok(false);
    };
    ensure!(
        *checkpoint.digest() == pinned_digest,
        "checkpoint {} has digest {}, not the pinned digest {pinned_digest}",
        checkpoint.sequence_number(),
        checkpoint.digest()
    );
    Ok(true)
}

/// Queries connected peers for the checkpoint summaries from the highest
/// verified one up to `highest_checkpoint_to_sync`, verifies them, inserts
/// them in the store, and cleans the ones it took out of `peer_heights` as it
/// goes. The caller holds `highest_checkpoint_to_sync` back to keep the store
/// within reach of execution.
async fn sync_to_checkpoint<S>(
    network: anemo::Network,
    store: S,
    peer_heights: Arc<RwLock<PeerHeights>>,
    metrics: Metrics,
    pinned_checkpoints: Vec<(CheckpointSequenceNumber, CheckpointDigest)>,
    checkpoint_header_download_concurrency: NonZeroUsize,
    timeout: Duration,
    highest_checkpoint_to_sync: CheckpointSequenceNumber,
) -> Result<()>
where
    S: WriteStore,
{
    let mut current = store
        .try_get_highest_verified_checkpoint()
        .expect("store operation should not fail");
    if current.sequence_number() >= highest_checkpoint_to_sync {
        bail!(
            "target checkpoint {highest_checkpoint_to_sync} is older than highest verified \
             checkpoint {}",
            current.sequence_number(),
        );
    }

    let peer_balancer = PeerBalancer::new(
        &network,
        peer_heights.clone(),
        PeerCheckpointRequestType::Summary,
    );
    // A retry skips the cache and asks the peers again, after the cached
    // summary failed verification.
    let fetch_summary = |next: CheckpointSequenceNumber, is_retry: bool| {
        let peers = peer_balancer.clone().with_checkpoint(next);
        let pinned_digest = pinned_checkpoint_digest(&pinned_checkpoints, next);
        let peer_heights = &peer_heights;
        async move {
            let maybe_checkpoint = if is_retry {
                request_checkpoint_summary_from_peers(
                    peer_heights,
                    peers,
                    next,
                    pinned_digest,
                    timeout,
                )
                .await
            } else {
                get_or_fetch_checkpoint_summary(peer_heights, peers, next, pinned_digest, timeout)
                    .await
            };
            (next, is_retry, maybe_checkpoint)
        }
    };
    // Range of the next sequence_numbers to fetch
    let mut sequence_numbers_to_fetch =
        current.sequence_number().checked_add(1).unwrap()..=highest_checkpoint_to_sync;
    let mut requests = FuturesOrdered::new();
    // Often enough that verified summaries do not fill the cache, without
    // taking the write lock for every checkpoint.
    let cleanup_interval = (peer_heights.read().unwrap().max_checkpoint_lookahead / 4).max(1);
    let mut last_cleaned = current.sequence_number();

    loop {
        while requests.len() < checkpoint_header_download_concurrency.get() {
            let Some(next) = sequence_numbers_to_fetch.next() else {
                break;
            };
            requests.push_back(fetch_summary(next, false));
        }
        let Some((next, is_retry, maybe_checkpoint)) = requests.next().await else {
            break;
        };
        // Don't redo work: the archive sync advances the same watermark, and
        // may already have passed the range this task fixed when it started.
        let highest_verified = store
            .try_get_highest_verified_checkpoint_seq_number()
            .expect("store operation should not fail");
        if highest_verified > current.sequence_number() {
            debug!(
                highest_verified,
                walked_to = current.sequence_number(),
                "stopping a checkpoint summary sync another writer has passed",
            );
            // Everything up to there is another task's business now, and this
            // is the last chance to drop what this one accumulated.
            peer_heights
                .write()
                .unwrap()
                .cleanup_old_checkpoints(highest_verified);
            return Ok(());
        }
        assert_eq!(
            current
                .sequence_number()
                .checked_add(1)
                .expect("exhausted u64"),
            next
        );

        let Some((checkpoint, peer_id)) = maybe_checkpoint else {
            let guard = peer_heights.read().unwrap();
            let known = guard.peers_on_same_chain().count();
            let connected = guard
                .peers_on_same_chain()
                .filter(|(peer_id, _)| network.peer(**peer_id).is_some())
                .count();
            bail!(
                "no peers were able to help sync checkpoint summary {next} \
                 ({connected}/{known} peers connected)"
            );
        };
        let checkpoint = match verify_checkpoint_summary(
            &current,
            &store,
            &peer_heights,
            &pinned_checkpoints,
            checkpoint,
            peer_id,
        ) {
            Ok(checkpoint) => checkpoint,
            // The sender is marked now, and its cached summaries dropped. Ask
            // the other peers for this checkpoint. Only once: if that summary
            // fails too, our node may be the one on another chain, and asking
            // on would mark every peer.
            Err(e) if !is_retry => {
                debug!("checkpoint summary {next} failed verification, asking other peers: {e}");
                // Queued requests can hold more summaries from the sender,
                // taken from the cache before it was marked. Request them
                // again; summaries already fetched from other peers are
                // read from the cache if it had room for them.
                requests = FuturesOrdered::new();
                requests.push_back(fetch_summary(next, true));
                sequence_numbers_to_fetch =
                    next.checked_add(1).unwrap()..=highest_checkpoint_to_sync;
                continue;
            }
            Err(e) => return Err(e),
        };

        debug!(checkpoint_seq = ?checkpoint.sequence_number(), "verified checkpoint summary");
        if let Some(checkpoint_summary_age_metric) = metrics.checkpoint_summary_age_metrics() {
            checkpoint.report_checkpoint_age(checkpoint_summary_age_metric);
        }

        current = checkpoint.clone();
        // Insert the newly verified checkpoint into our store, which will bump our
        // highest verified checkpoint watermark as well.
        let _span = tracing::trace_span!(
            "checkpoint_received_from_state_sync",
            id = %checkpoint.digest(),
            checkpoint_seq = %checkpoint.sequence_number(),
            epoch = %checkpoint.epoch()
        )
        .entered();
        store
            .try_insert_checkpoint(&checkpoint)
            .expect("store operation should not fail");

        let seq = checkpoint.sequence_number();
        if seq - last_cleaned >= cleanup_interval {
            peer_heights.write().unwrap().cleanup_old_checkpoints(seq);
            last_cleaned = seq;
        }
    }

    peer_heights
        .write()
        .unwrap()
        .cleanup_old_checkpoints(highest_checkpoint_to_sync);

    Ok(())
}

/// Returns the summary of checkpoint `sequence_number` from the cache, or else
/// from the first of `peers` that has it, together with the peer that sent it.
/// A summary from a peer is also put in the cache while it has room and the
/// peer is still on our chain. If `pinned_digest` is set, returns only a
/// summary with that digest.
async fn get_or_fetch_checkpoint_summary(
    peer_heights: &RwLock<PeerHeights>,
    peers: PeerBalancer,
    sequence_number: CheckpointSequenceNumber,
    pinned_digest: Option<CheckpointDigest>,
    timeout: Duration,
) -> Option<(Checkpoint, PeerId)> {
    {
        let peer_heights = peer_heights.read().unwrap();
        let cached_checkpoint = peer_heights
            .get_checkpoint_by_sequence_number(sequence_number)
            .filter(|(checkpoint, _sender)| {
                pinned_digest.is_none_or(|pinned_digest| *checkpoint.digest() == pinned_digest)
            });
        if let Some((checkpoint, sender)) = cached_checkpoint {
            return Some((checkpoint.clone(), sender));
        }
    }

    let (checkpoint, peer_id) = request_checkpoint_summary_from_peers(
        peer_heights,
        peers,
        sequence_number,
        pinned_digest,
        timeout,
    )
    .await?;
    {
        // Cached for the next sync task, in case this one stops before
        // verifying it.
        let mut peer_heights = peer_heights.write().unwrap();
        if peer_heights.is_on_same_chain(&peer_id) && !peer_heights.is_cache_full() {
            peer_heights.insert_checkpoint(checkpoint.clone(), peer_id);
        }
    }
    Some((checkpoint, peer_id))
}

/// Asks `peers` in turn for the summary of checkpoint `sequence_number`, and
/// returns the first summary at that sequence number together with the peer
/// that sent it. If `pinned_digest` is set, skips summaries with another digest.
/// Skips summaries larger than the size limit in `peer_heights`, and peers
/// marked in `peer_heights` as not on our chain.
/// A peer that sends a summary at another sequence number is marked in
/// `peer_heights` as not on our chain.
async fn request_checkpoint_summary_from_peers(
    peer_heights: &RwLock<PeerHeights>,
    peers: PeerBalancer,
    sequence_number: CheckpointSequenceNumber,
    pinned_digest: Option<CheckpointDigest>,
    timeout: Duration,
) -> Option<(Checkpoint, PeerId)> {
    for mut peer in peers {
        if !peer_heights
            .read()
            .unwrap()
            .is_on_same_chain(&peer.inner().peer_id())
        {
            continue;
        }
        let request = Request::new(GetCheckpointSummaryRequest::BySequenceNumber(
            sequence_number,
        ))
        .with_timeout(timeout);
        let Some(checkpoint) = peer
            .get_checkpoint_summary(request)
            .await
            .tap_err(|e| trace!("{e:?}"))
            .ok()
            .and_then(Response::into_inner)
            .tap_none(|| trace!("peer unable to help sync"))
        else {
            continue;
        };

        // Peer didn't give us a checkpoint with the height that we requested
        if checkpoint.sequence_number() != sequence_number {
            tracing::debug!(
                "peer returned checkpoint with wrong sequence number: expected {sequence_number}, got {}",
                checkpoint.sequence_number()
            );
            peer_heights
                .write()
                .unwrap()
                .mark_peer_as_not_on_same_chain(peer.inner().peer_id());
            continue;
        }

        if peer_heights
            .read()
            .unwrap()
            .exceeds_summary_size_limit(&checkpoint)
        {
            continue;
        }

        // This call must stay here, before the summary is cloned and outside the
        // `if`: `digest()` stores its result in the summary, and each clone made
        // before the call computes the digest again.
        let checkpoint_digest = checkpoint.digest();
        // Peer gave us a checkpoint whose digest does not match pinned digest
        if let Some(pinned_digest) = pinned_digest {
            if pinned_digest != *checkpoint_digest {
                tracing::debug!(
                    "peer returned checkpoint with digest that does not match pinned digest: expected {:?}, got {:?}",
                    pinned_digest,
                    checkpoint_digest
                );
                continue;
            }
        }

        return Some((checkpoint, peer.inner().peer_id()));
    }
    None
}

/// Verifies `checkpoint` as the checkpoint after `current`. At a pinned
/// sequence number, takes only a checkpoint with the pinned digest, and
/// without verification. If verification fails, marks `peer_id` as not on
/// our chain, which drops every summary it sent from `peer_heights`.
fn verify_checkpoint_summary<S>(
    current: &VerifiedCheckpoint,
    store: &S,
    peer_heights: &RwLock<PeerHeights>,
    pinned_checkpoints: &[(CheckpointSequenceNumber, CheckpointDigest)],
    checkpoint: Checkpoint,
    peer_id: PeerId,
) -> Result<VerifiedCheckpoint>
where
    S: WriteStore,
{
    // Skip verification for manually pinned checkpoints.
    if is_pinned_checkpoint(pinned_checkpoints, &checkpoint)? {
        return Ok(VerifiedCheckpoint::new_unchecked(checkpoint));
    }
    match verify_checkpoint(current, store, checkpoint) {
        Ok(verified_checkpoint) => Ok(verified_checkpoint),
        Err(checkpoint) => {
            peer_heights
                .write()
                .unwrap()
                .mark_peer_as_not_on_same_chain(peer_id);

            bail!(
                "unable to verify checkpoint {} with digest {}",
                checkpoint.sequence_number(),
                checkpoint.digest()
            );
        }
    }
}

async fn setup_data_ingestion_executor<W: Worker + 'static>(
    worker_pool: WorkerPool<W>,
    remote_store_url: RemoteUrl,
    initial_checkpoint_number: CheckpointSequenceNumber,
    reader_options: Option<ReaderOptions>,
    ingestion_limit: Option<IngestionLimit>,
) -> IngestionResult<(
    impl Future<Output = IngestionResult<HashMap<String, CheckpointSequenceNumber>>>,
    CancellationToken,
)> {
    let metrics = DataIngestionMetrics::new(&Registry::new());
    let progress_store = ShimProgressStore(initial_checkpoint_number);
    let token = CancellationToken::new();
    let mut executor = IndexerExecutor::new(progress_store, 1, metrics, token.child_token());
    executor.register(worker_pool).await?;
    if let Some(limit) = ingestion_limit {
        executor.with_ingestion_limit(limit);
    }
    Ok((
        executor.run_with_config(CheckpointReaderConfig {
            reader_options: reader_options.unwrap_or_default(),
            ingestion_path: None,
            remote_store_url: Some(remote_store_url),
        }),
        token,
    ))
}

/// Syncs checkpoint contents from checkpoint archive if the
/// highest_synced_checkpoint < lowest_checkpoint among peers. The requesting
/// checkpoint range is from highest_synced_checkpoint+1 to lowest_checkpoint.
async fn sync_checkpoint_contents_from_checkpoint_archive<S>(
    network: anemo::Network,
    checkpoint_archive_config: Option<CheckpointArchiveConfig>,
    max_checkpoints_ahead_of_execution: u64,
    pinned_checkpoints: Vec<(CheckpointSequenceNumber, CheckpointDigest)>,
    store: S,
    peer_heights: Arc<RwLock<PeerHeights>>,
    metrics: Metrics,
) where
    S: WriteStore + Clone + Send + Sync + 'static,
{
    loop {
        sync_checkpoint_contents_from_checkpoint_archive_iteration(
            &network,
            &checkpoint_archive_config,
            max_checkpoints_ahead_of_execution,
            &pinned_checkpoints,
            store.clone(),
            peer_heights.clone(),
            metrics.clone(),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn sync_checkpoint_contents_from_checkpoint_archive_iteration<S>(
    network: &anemo::Network,
    checkpoint_archive_config: &Option<CheckpointArchiveConfig>,
    max_checkpoints_ahead_of_execution: u64,
    pinned_checkpoints: &[(CheckpointSequenceNumber, CheckpointDigest)],
    store: S,
    peer_heights: Arc<RwLock<PeerHeights>>,
    metrics: Metrics,
) where
    S: WriteStore + Clone + Send + Sync + 'static,
{
    let peers: Vec<_> = peer_heights
        .read()
        .unwrap()
        .peers_on_same_chain()
        // Filter out any peers who we aren't connected with.
        .filter_map(|(peer_id, info)| network.peer(*peer_id).map(|peer| (peer, *info)))
        .collect();
    let lowest_checkpoint_on_peers = peers
        .iter()
        .map(|(_p, state_sync_info)| state_sync_info.lowest)
        .min();
    let highest_synced = store.get_highest_synced_checkpoint_seq_number();
    // Only sync from checkpoint archive when there is at least one checkpoint in
    // the gap [highest_synced+1, lowest_peer). If highest_synced+1 ==
    // lowest_peer the archive range is empty and there is nothing to do.
    let sync_from_checkpoint_archive =
        if let Some(lowest_checkpoint_on_peers) = lowest_checkpoint_on_peers {
            highest_synced
                .checked_add(1)
                .is_some_and(|start| start < lowest_checkpoint_on_peers)
        } else {
            false
        };
    debug!(
        "Syncing checkpoint contents from checkpoint archive: {sync_from_checkpoint_archive},  highest_synced: {highest_synced},  lowest_checkpoint_on_peers: {}",
        lowest_checkpoint_on_peers.map_or_else(|| "None".to_string(), |l| l.to_string())
    );
    if sync_from_checkpoint_archive {
        let start = highest_synced
            .checked_add(1)
            .expect("Checkpoint seq num overflow");

        let Some(ref checkpoint_archive_config) = checkpoint_archive_config else {
            warn!("Checkpoint archive for state sync is not configured");
            return;
        };
        // The archive should cover [start, end); we want everything up to end-1
        // and leave `end` onward to normal p2p sync. `MaxCheckpoint(last)`
        // makes the executor shut down on its own once it has processed that
        // range.
        let Some(last) = checkpoint_archive_sync_end(
            start,
            lowest_checkpoint_on_peers.expect("checked by sync_from_checkpoint_archive"),
        ) else {
            return;
        };
        let ingestion_limit = Some(IngestionLimit::MaxCheckpoint(last));
        let reader_options = ReaderOptions {
            batch_size: checkpoint_archive_config.download_concurrency.get(),
            // The reducer waits for execution before inserting, and downloaded
            // checkpoints pile up in memory while it does.
            data_limit: CHECKPOINT_ARCHIVE_DATA_LIMIT,
            ..Default::default()
        };
        // Keep a clone for the final log; the original is moved into the reducer.
        let store_for_log = store.clone();
        // Workers verify signatures and content digests in parallel; the
        // reducer chain-checks and inserts the results in sequence order.
        let worker_pool = WorkerPool::new_with_reducer(
            StateSyncWorker {
                store: store.clone(),
                pinned_checkpoints: pinned_checkpoints.to_vec(),
            },
            "data_ingestion_executor".to_string(),
            checkpoint_archive_config.verify_concurrency.get(),
            Default::default(),
            StateSyncReducer {
                store,
                metrics,
                max_checkpoints_ahead_of_execution,
            },
        );
        let setup_result = setup_data_ingestion_executor(
            worker_pool,
            RemoteUrl::HybridHistoricalStore {
                historical_url: checkpoint_archive_config.url.clone(),
                live_url: None,
            },
            start,
            Some(reader_options),
            ingestion_limit,
        )
        .await;
        let (run_future, _cancel_token) = match setup_result {
            Ok(r) => r,
            Err(e) => {
                warn!("Failed to setup checkpoint archive state sync worker: {e}");
                return;
            }
        };
        let run_result = run_future.await;
        let highest_synced_now = store_for_log.get_highest_synced_checkpoint_seq_number();
        match run_result {
            Ok(_) => info!(
                "State sync from checkpoint archive finished. Highest synced checkpoint = \
                 {highest_synced_now} (target {ingestion_limit:?})"
            ),
            Err(err) => warn!("State sync from archive failed with error: {:?}", err),
        }
    }
}

/// The last checkpoint an archive sync run covers: the one below the peers'
/// lowest available checkpoint, since everything from there on comes from
/// normal p2p sync. `None` when the range is empty.
fn checkpoint_archive_sync_end(
    start: CheckpointSequenceNumber,
    lowest_checkpoint_on_peers: CheckpointSequenceNumber,
) -> Option<CheckpointSequenceNumber> {
    let last = lowest_checkpoint_on_peers.checked_sub(1)?;
    (start <= last).then_some(last)
}

/// The highest checkpoint state sync may take on: the highest one available,
/// held back to `max_ahead_of_execution` checkpoints above the executed
/// watermark.
///
/// Synced checkpoints can only be pruned once executed, so syncing far ahead
/// of execution grows disk usage without bound. `None` for `highest_executed`
/// means nothing has been executed yet, not even genesis, and the bound counts
/// from checkpoint 0.
fn checkpoint_sync_target(
    highest_available: CheckpointSequenceNumber,
    highest_executed: Option<CheckpointSequenceNumber>,
    max_ahead_of_execution: u64,
) -> CheckpointSequenceNumber {
    highest_available.min(
        highest_executed
            .unwrap_or(0)
            .saturating_add(max_ahead_of_execution),
    )
}

/// The highest checkpoint summary state sync may verify right now. Normally
/// the bound above execution from `checkpoint_sync_target`. While
/// `epoch_end_pending`, the bound counts from the highest verified summary
/// instead, so summaries keep coming while execution stands still, until the
/// summary that ends the epoch being executed arrives.
fn summary_sync_target(
    highest_available: CheckpointSequenceNumber,
    highest_executed: Option<CheckpointSequenceNumber>,
    highest_verified: CheckpointSequenceNumber,
    max_ahead_of_execution: u64,
    epoch_end_pending: bool,
) -> CheckpointSequenceNumber {
    let target =
        checkpoint_sync_target(highest_available, highest_executed, max_ahead_of_execution);
    if epoch_end_pending {
        target.max(highest_available.min(highest_verified.saturating_add(max_ahead_of_execution)))
    } else {
        target
    }
}

/// Syncs checkpoint contents from peers if the target sequence cursor, which is
/// changed via target_sequence_channel, is greater than the current one. The
/// requesting checkpoint range is from current_sequence+1 to
/// target_sequence_cursor. It will also periodically notify the peers of our
/// latest synced checkpoint.
async fn sync_checkpoint_contents<S>(
    network: anemo::Network,
    store: S,
    peer_heights: Arc<RwLock<PeerHeights>>,
    sender: mpsc::WeakSender<StateSyncMessage>,
    checkpoint_event_sender: broadcast::Sender<VerifiedCheckpoint>,
    checkpoint_content_download_concurrency: usize,
    checkpoint_content_download_tx_concurrency: u64,
    timeout: Duration,
    mut target_sequence_channel: watch::Receiver<CheckpointSequenceNumber>,
) where
    S: WriteStore + Clone,
{
    let mut highest_synced = store
        .try_get_highest_synced_checkpoint()
        .expect("store operation should not fail");

    let mut current_sequence = highest_synced.sequence_number().checked_add(1).unwrap();
    let mut target_sequence_cursor = 0;
    let mut highest_started_network_total_transactions = highest_synced.network_total_transactions;
    let mut checkpoint_contents_tasks = FuturesOrdered::new();

    // Transactions in checkpoints whose contents download has started but not finished;
    // limited by `checkpoint_content_download_tx_concurrency` to bound memory use.
    let mut tx_in_flight: u64 = 0;

    // Batched logging state for pruned checkpoint failures.
    // (lowest_failed_seq, highest_failed_seq) range of checkpoint sequence
    // numbers that failed due to pruning since the last log flush.
    let mut pruned_failure_range: Option<(CheckpointSequenceNumber, CheckpointSequenceNumber)> =
        None;
    let mut last_pruned_log_time = tokio::time::Instant::now();

    loop {
        tokio::select! {
            result = target_sequence_channel.changed() => {
                match result {
                    Ok(()) => {
                        target_sequence_cursor = (*target_sequence_channel.borrow_and_update()).checked_add(1).unwrap();
                    }
                    Err(_) => {
                        // Watch channel is closed, exit loop.
                        return
                    }
                }
            },
            Some(maybe_checkpoint) = checkpoint_contents_tasks.next() => {
                match maybe_checkpoint {
                    Ok(checkpoint) => {
                        let _: &VerifiedCheckpoint = &checkpoint;  // type hint

                        // INVARIANT: checkpoint contents must exist in the store
                        // for every checkpoint up to the synced watermark. The
                        // checkpoint executor will panic if it encounters missing
                        // contents.
                        let synced = store
                            .try_update_highest_synced_checkpoint(&checkpoint)
                            .expect("store operation should not fail");
                        if synced && checkpoint.next_epoch_committee().is_some() {
                            fail_point!("synced-end-of-epoch-checkpoint");
                        }
                        // We don't care if no one is listening as this is a broadcast channel
                        let _ = checkpoint_event_sender.send(checkpoint.clone());
                        // Checkpoints complete in the order they were started, so this is the
                        // count added to `tx_in_flight` when this download started.
                        let tx_count = checkpoint.network_total_transactions - highest_synced.network_total_transactions;
                        tx_in_flight = tx_in_flight
                            .checked_sub(tx_count)
                            .expect("BUG: a finished download should not count more transactions than are in flight");
                        highest_synced = checkpoint;

                    }
                    Err(error) => {
                        match error {
                            ContentSyncError::PrunedOnAllPeers {
                                checkpoint,
                                lowest_peer_watermark,
                                connected_peers,
                                known_peers,
                            } => {
                                // Accumulate for batched logging.
                                let seq = checkpoint.sequence_number();
                                // Expand the (min_seq, max_seq) range of failed
                                // checkpoint sequence numbers seen since the last
                                // log flush, or initialize it with this sequence.
                                pruned_failure_range = Some(match pruned_failure_range {
                                    Some((lo, hi)) => (lo.min(seq), hi.max(seq)),
                                    None => (seq, seq),
                                });

                                // Log at most once every 30 seconds.
                                if last_pruned_log_time.elapsed() >= PRUNED_SYNC_LOG_INTERVAL {
                                    if let Some((lo, hi)) = pruned_failure_range {
                                        warn!(
                                            "Unable to sync checkpoint contents ({lo}..={hi}) via peers: \
                                             all connected peers ({connected_peers}/{known_peers}) \
                                             have pruned below watermark {lowest_peer_watermark}. \
                                             Waiting for archive sync to advance highest_synced.",
                                        );
                                    }
                                    pruned_failure_range = None;
                                    last_pruned_log_time = tokio::time::Instant::now();
                                }

                                // Retry at front to block the synced watermark
                                // from advancing past this checkpoint.
                                // INVARIANT: checkpoint contents must exist in the
                                // store for every checkpoint up to the synced
                                // watermark. The checkpoint executor will panic if
                                // it encounters missing contents.
                                checkpoint_contents_tasks.push_front(
                                    sync_one_checkpoint_contents(
                                        network.clone(),
                                        &store,
                                        peer_heights.clone(),
                                        timeout,
                                        *checkpoint,
                                    ),
                                );
                            }
                            ContentSyncError::Transient {
                                checkpoint,
                                lowest_peer_watermark,
                                connected_peers,
                                known_peers,
                            } => {
                                if let Some(watermark) = lowest_peer_watermark {
                                    info!(
                                        "unable to sync contents of checkpoint {} via peers \
                                         (transient failure, {connected_peers}/{known_peers} peers connected, \
                                         lowest peer watermark: {watermark})",
                                        checkpoint.sequence_number(),
                                    );
                                } else {
                                    info!(
                                        "unable to sync contents of checkpoint {} via peers \
                                         (transient failure, {connected_peers}/{known_peers} peers connected)",
                                        checkpoint.sequence_number(),
                                    );
                                }
                                // Retry at front — transient errors may succeed
                                // on the next attempt.
                                checkpoint_contents_tasks.push_front(
                                    sync_one_checkpoint_contents(
                                        network.clone(),
                                        &store,
                                        peer_heights.clone(),
                                        timeout,
                                        *checkpoint,
                                    ),
                                );
                            }
                        }
                    }
                }
            },
        }

        // Start syncing tasks up to configured concurrency limits.
        while current_sequence < target_sequence_cursor
            && checkpoint_contents_tasks.len() < checkpoint_content_download_concurrency
        {
            let next_checkpoint = store
                .get_checkpoint_by_sequence_number(current_sequence)
                .expect(
                    "BUG: store should have all checkpoints older than highest_verified_checkpoint",
                );

            // Enforce transaction count concurrency limit. A checkpoint is always started when no
            // other contents download is running, so a checkpoint with more transactions than the
            // limit is still downloaded.
            //
            // Summaries only carry the running total of transactions, so a checkpoint's own count
            // is the difference from the previous checkpoint's total.
            let tx_count = next_checkpoint.network_total_transactions
                - highest_started_network_total_transactions;
            if !checkpoint_contents_tasks.is_empty()
                && tx_in_flight + tx_count > checkpoint_content_download_tx_concurrency
            {
                break;
            }
            tx_in_flight += tx_count;

            highest_started_network_total_transactions = next_checkpoint.network_total_transactions;
            current_sequence += 1;
            checkpoint_contents_tasks.push_back(sync_one_checkpoint_contents(
                network.clone(),
                &store,
                peer_heights.clone(),
                timeout,
                next_checkpoint,
            ));
        }

        if highest_synced
            .sequence_number()
            .is_multiple_of(checkpoint_content_download_concurrency as u64)
            || checkpoint_contents_tasks.is_empty()
        {
            // Periodically notify event loop to notify our peers that we've synced to a new
            // checkpoint height
            if let Some(sender) = sender.upgrade() {
                let message = StateSyncMessage::SyncedCheckpoint(Box::new(highest_synced.clone()));
                let _ = sender.send(message).await;
            }
        }
    }
}

#[instrument(level = "debug", skip_all, fields(sequence_number = ?checkpoint.sequence_number()))]
/// Requests a single checkpoint contents from peers if the store does not
/// have it.
async fn sync_one_checkpoint_contents<S>(
    network: anemo::Network,
    store: S,
    peer_heights: Arc<RwLock<PeerHeights>>,
    timeout: Duration,
    checkpoint: VerifiedCheckpoint,
) -> Result<VerifiedCheckpoint, ContentSyncError>
where
    S: WriteStore + Clone,
{
    debug!("syncing checkpoint contents");

    // Check if we already have produced this checkpoint locally (e.g. via
    // consensus output or archive sync). If so, we don't need to get it from
    // peers anymore.
    //
    // INVARIANT: checkpoint contents must exist in the store for every
    // checkpoint up to the synced watermark. The checkpoint executor will
    // panic if it encounters missing contents. This is maintained by
    // retrying failed content syncs at the front of the queue, blocking
    // the watermark from advancing past them.
    if store
        .try_get_highest_synced_checkpoint_seq_number()
        .expect("store operation should not fail")
        >= checkpoint.sequence_number()
    {
        debug!("checkpoint was already created via consensus output");
        return Ok(checkpoint);
    }

    // Gather peer state: count known/connected peers and check pruning watermark.
    let (known_peers, connected_peers, lowest_peer_watermark, is_pruned) = {
        let guard = peer_heights.read().unwrap();
        let known = guard.peers_on_same_chain().count();
        let connected_peers_lowest: Vec<CheckpointSequenceNumber> = guard
            .peers_on_same_chain()
            .filter(|(peer_id, _)| network.peer(**peer_id).is_some())
            .map(|(_, info)| info.lowest)
            .collect();
        let connected = connected_peers_lowest.len();
        let lowest = connected_peers_lowest.into_iter().min();
        // If the checkpoint we need is below the lowest watermark of all
        // connected peers, no peer can serve it — only archive can.
        let pruned = lowest.is_some_and(|l| checkpoint.sequence_number() < l);
        (known, connected, lowest, pruned)
    };

    if is_pruned {
        // Sleep to avoid hammer the network with retries, but don't log — the outer
        // loop batches these.
        let duration = peer_heights
            .read()
            .unwrap()
            .wait_interval_when_no_peer_to_sync_content();
        tokio::time::sleep(duration).await;

        return Err(ContentSyncError::PrunedOnAllPeers {
            checkpoint: Box::new(checkpoint),
            // Safe to unwrap: is_pruned is only true when lowest_peer_watermark
            // is Some.
            lowest_peer_watermark: lowest_peer_watermark.unwrap(),
            connected_peers,
            known_peers,
        });
    }

    // Request checkpoint contents from peers.
    let peers = PeerBalancer::new(
        &network,
        peer_heights.clone(),
        PeerCheckpointRequestType::Content,
    )
    .with_checkpoint(checkpoint.sequence_number());
    let now = tokio::time::Instant::now();
    let Some(_contents) = get_full_checkpoint_contents(peers, &store, &checkpoint, timeout).await
    else {
        // Delay completion in case of error so we don't hammer the network with
        // retries.
        let duration = peer_heights
            .read()
            .unwrap()
            .wait_interval_when_no_peer_to_sync_content();
        if now.elapsed() < duration {
            let duration = duration - now.elapsed();
            debug!("retrying checkpoint sync after {:?}", duration);
            tokio::time::sleep(duration).await;
        }
        return Err(ContentSyncError::Transient {
            checkpoint: Box::new(checkpoint),
            lowest_peer_watermark,
            connected_peers,
            known_peers,
        });
    };
    debug!("completed checkpoint contents sync");
    Ok(checkpoint)
}

#[instrument(level = "debug", skip_all)]
/// Request the full checkpoint contents from peers if the store does not
/// already have it. Requests are sent to peer one by one, until the contents
/// are successfully retrieved.
async fn get_full_checkpoint_contents<S>(
    peers: PeerBalancer,
    store: S,
    checkpoint: &VerifiedCheckpoint,
    timeout: Duration,
) -> Option<FullCheckpointContents>
where
    S: WriteStore,
{
    let digest = checkpoint.contents_digest;
    if let Some(contents) = store
        .get_full_checkpoint_contents_by_sequence_number(checkpoint.sequence_number())
        .or_else(|| store.get_full_checkpoint_contents(&digest))
    {
        debug!("store already contains checkpoint contents");
        return Some(contents);
    }

    // Iterate through our selected peers trying each one in turn until we're able
    // to successfully get the target checkpoint
    for mut peer in peers {
        debug!(
            ?timeout,
            "requesting checkpoint contents from {}",
            peer.inner().peer_id(),
        );
        let request = Request::new(digest).with_timeout(timeout);
        if let Some(contents) = peer
            .get_checkpoint_contents(request)
            .await
            .tap_err(|e| trace!("{e:?}"))
            .ok()
            .and_then(Response::into_inner)
            .tap_none(|| trace!("peer unable to help sync"))
        {
            if let Ok(verified_contents) = contents.verify(digest) {
                store
                    .try_insert_checkpoint_contents(checkpoint, verified_contents.clone())
                    .expect("store operation should not fail");
                return Some(verified_contents.into_inner());
            }
        }
    }
    debug!("no peers had checkpoint contents");
    None
}

async fn update_checkpoint_watermark_metrics<S>(
    mut recv: oneshot::Receiver<()>,
    store: S,
    metrics: Metrics,
) -> Result<()>
where
    S: WriteStore + Clone + Send + Sync,
{
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
             _now = interval.tick() => {
                metrics.set_highest_verified_checkpoint(
                    store.get_highest_verified_checkpoint_seq_number(),
                );
                metrics.set_highest_synced_checkpoint(
                    store.get_highest_synced_checkpoint_seq_number(),
                );
             },
            _ = &mut recv => break,
        }
    }
    Ok(())
}
