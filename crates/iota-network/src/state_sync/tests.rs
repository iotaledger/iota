// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    future::Future,
    num::{NonZeroU64, NonZeroUsize},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anemo::{PeerId, Request, Response, rpc::Status, types::response::StatusCode};
use anyhow::anyhow;
use bytes::Bytes;
use iota_config::{
    node::CheckpointArchiveConfig,
    p2p::{MIN_CHECKPOINT_SUMMARY_SIZE, StateSyncConfig},
};
use iota_data_ingestion_core::{
    Reducer, Worker,
    history::{
        CHECKPOINT_FILE_MAGIC,
        manifest::{Manifest, create_file_metadata_from_bytes, finalize_manifest},
    },
};
use iota_sdk_types::{
    CheckpointContents, CheckpointContentsDigest, CheckpointDigest, EndOfEpochData, ObjectId,
    TransactionDigest, TransactionEffects, TransactionEvents,
};
use iota_storage::{
    FileCompression, StorageFormat,
    blob::{Blob, BlobEncoding},
    verify_checkpoint,
};
use iota_swarm_config::test_utils::{
    CommitteeFixture, MakeCheckpointResults, empty_contents, random_contents,
};
use iota_types::{
    base_types::VersionNumber,
    committee::{Committee, EpochId},
    full_checkpoint_content::CheckpointData,
    messages_checkpoint::{
        CertifiedCheckpointSummary, CheckpointSequenceNumber, FullCheckpointContents,
        VerifiedCheckpoint, VerifiedCheckpointContents,
    },
    object::Object,
    storage::{
        ObjectStore, ReadStore, SharedInMemoryStore, WriteStore, error::Result as StorageResult,
    },
    transaction::VerifiedTransaction,
};
use tokio::{
    sync::watch,
    time::{Instant, timeout},
};

use crate::{
    state_sync::{
        Builder, GetCheckpointAvailabilityResponse, GetCheckpointSummaryRequest, Handle,
        PeerBalancer, PeerCheckpointRequestType, PeerStateSyncInfo, StateSync, StateSyncClient,
        StateSyncEventLoop, StateSyncHandshake, StateSyncMessage, StateSyncServer,
        UnstartedStateSync, get_or_fetch_checkpoint_summary,
        metrics::Metrics,
        pinned_checkpoint_digest,
        server::Server,
        verify_checkpoint_summary,
        worker::{StateSyncReducer, StateSyncWorker},
    },
    utils::build_network,
};

fn make_committee_and_checkpoints<F: Fn() -> VerifiedCheckpointContents>(
    epoch: EpochId,
    committee_size: usize,
    number_of_checkpoints: usize,
    previous_checkpoint: Option<VerifiedCheckpoint>,
    content_generator: F,
) -> (CommitteeFixture, MakeCheckpointResults) {
    let committee = CommitteeFixture::generate(
        rand::rand_core::UnwrapErr(rand::rngs::SysRng),
        epoch,
        committee_size,
    );
    let results = committee.make_checkpoints(
        number_of_checkpoints,
        previous_checkpoint,
        content_generator,
    );
    (committee, results)
}

fn store_with_genesis_state(
    genesis_checkpoint: VerifiedCheckpoint,
    genesis_contents: VerifiedCheckpointContents,
    committee: Committee,
) -> SharedInMemoryStore {
    let store = SharedInMemoryStore::default();
    store
        .inner_mut()
        .insert_genesis_state(genesis_checkpoint, genesis_contents, committee);
    store
}

/// A state sync tick interval no test outlives, for tests in which only
/// execution may resume sync.
const NO_TICK_INTERVAL_MS: u64 = 3_600_000;

/// A [`SharedInMemoryStore`] whose `wait_for_executed_checkpoint` resolves
/// once [`Self::set_highest_executed_checkpoint`] reaches the checkpoint, the
/// way a store that executes checkpoints does. The plain store resolves it
/// right away.
#[derive(Clone)]
struct ExecutingStore {
    store: SharedInMemoryStore,
    highest_executed: Arc<watch::Sender<Option<CheckpointSequenceNumber>>>,
}

impl ExecutingStore {
    fn new(store: SharedInMemoryStore) -> Self {
        let highest_executed = store.inner().get_highest_executed_checkpoint_seq_number();
        Self {
            store,
            highest_executed: Arc::new(watch::Sender::new(highest_executed)),
        }
    }

    fn set_highest_executed_checkpoint(&self, sequence_number: CheckpointSequenceNumber) {
        self.store
            .inner_mut()
            .set_highest_executed_checkpoint(sequence_number);
        self.highest_executed.send_replace(Some(sequence_number));
    }
}

impl ObjectStore for ExecutingStore {
    fn try_get_object(&self, object_id: &ObjectId) -> StorageResult<Option<Object>> {
        self.store.try_get_object(object_id)
    }

    fn try_get_object_by_key(
        &self,
        object_id: &ObjectId,
        version: VersionNumber,
    ) -> StorageResult<Option<Object>> {
        self.store.try_get_object_by_key(object_id, version)
    }
}

impl ReadStore for ExecutingStore {
    fn try_get_committee(&self, epoch: EpochId) -> StorageResult<Option<Arc<Committee>>> {
        self.store.try_get_committee(epoch)
    }

    fn try_get_latest_checkpoint(&self) -> StorageResult<VerifiedCheckpoint> {
        self.store.try_get_latest_checkpoint()
    }

    fn try_get_highest_verified_checkpoint(&self) -> StorageResult<VerifiedCheckpoint> {
        self.store.try_get_highest_verified_checkpoint()
    }

    fn try_get_highest_verified_checkpoint_seq_number(
        &self,
    ) -> StorageResult<CheckpointSequenceNumber> {
        self.store.try_get_highest_verified_checkpoint_seq_number()
    }

    fn try_get_highest_synced_checkpoint(&self) -> StorageResult<VerifiedCheckpoint> {
        self.store.try_get_highest_synced_checkpoint()
    }

    fn try_get_highest_synced_checkpoint_seq_number(
        &self,
    ) -> StorageResult<CheckpointSequenceNumber> {
        self.store.try_get_highest_synced_checkpoint_seq_number()
    }

    fn try_get_lowest_available_checkpoint(&self) -> StorageResult<CheckpointSequenceNumber> {
        self.store.try_get_lowest_available_checkpoint()
    }

    fn try_get_checkpoint_by_digest(
        &self,
        digest: &CheckpointDigest,
    ) -> StorageResult<Option<VerifiedCheckpoint>> {
        self.store.try_get_checkpoint_by_digest(digest)
    }

    fn try_get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> StorageResult<Option<VerifiedCheckpoint>> {
        self.store
            .try_get_checkpoint_by_sequence_number(sequence_number)
    }

    fn try_get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> StorageResult<Option<CheckpointContents>> {
        self.store.try_get_checkpoint_contents_by_digest(digest)
    }

    fn try_get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> StorageResult<Option<CheckpointContents>> {
        self.store
            .try_get_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn try_get_transaction(
        &self,
        digest: &TransactionDigest,
    ) -> StorageResult<Option<Arc<VerifiedTransaction>>> {
        self.store.try_get_transaction(digest)
    }

    fn try_get_transaction_effects(
        &self,
        digest: &TransactionDigest,
    ) -> StorageResult<Option<TransactionEffects>> {
        self.store.try_get_transaction_effects(digest)
    }

    fn try_get_events(
        &self,
        digest: &TransactionDigest,
    ) -> StorageResult<Option<TransactionEvents>> {
        self.store.try_get_events(digest)
    }

    fn try_get_full_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> StorageResult<Option<FullCheckpointContents>> {
        self.store
            .try_get_full_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn try_get_full_checkpoint_contents(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> StorageResult<Option<FullCheckpointContents>> {
        self.store.try_get_full_checkpoint_contents(digest)
    }
}

impl WriteStore for ExecutingStore {
    fn try_insert_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> StorageResult<()> {
        self.store.try_insert_checkpoint(checkpoint)
    }

    fn try_update_highest_verified_checkpoint(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> StorageResult<()> {
        self.store
            .try_update_highest_verified_checkpoint(checkpoint)
    }

    fn try_update_highest_synced_checkpoint(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> StorageResult<bool> {
        self.store.try_update_highest_synced_checkpoint(checkpoint)
    }

    fn try_insert_checkpoint_contents(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: VerifiedCheckpointContents,
    ) -> StorageResult<()> {
        self.store
            .try_insert_checkpoint_contents(checkpoint, contents)
    }

    fn try_insert_committee(&self, new_committee: Committee) -> StorageResult<()> {
        self.store.try_insert_committee(new_committee)
    }

    fn try_get_highest_executed_checkpoint_seq_number(
        &self,
    ) -> StorageResult<Option<CheckpointSequenceNumber>> {
        self.store.try_get_highest_executed_checkpoint_seq_number()
    }

    fn wait_for_executed_checkpoint(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> impl Future<Output = ()> + Send {
        let mut highest_executed = self.highest_executed.subscribe();
        async move {
            highest_executed
                .wait_for(|executed| executed.is_some_and(|executed| executed >= sequence_number))
                .await
                .expect("the store should own the sender of the executed watermark");
        }
    }
}

#[tokio::test]
// Test that the server stores the pushed checkpoint summary and triggers the
// sync job.
async fn server_push_checkpoint() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 4, None, empty_contents);
    let store = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );

    let (
        UnstartedStateSync {
            handle: _handle,
            mut mailbox,
            peer_heights,
            ..
        },
        server,
    ) = Builder::new()
        .store(store)
        .config(StateSyncConfig {
            max_checkpoint_lookahead: NonZeroU64::new(2),
            ..Default::default()
        })
        .build_internal();
    let peer_id = PeerId([9; 32]); // fake PeerId

    peer_heights.write().unwrap().peers.insert(
        peer_id,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 0,
            lowest: 0,
        },
    );

    let checkpoint = ordered_checkpoints[1].inner().to_owned();
    let request = Request::new(checkpoint.clone()).with_extension(peer_id);
    server.push_checkpoint_summary(request).await.unwrap();

    assert_eq!(
        peer_heights.read().unwrap().peers.get(&peer_id),
        Some(&PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 1,
            lowest: 0,
        })
    );
    assert_eq!(
        peer_heights
            .read()
            .unwrap()
            .unprocessed_checkpoints
            .get(&checkpoint.sequence_number())
            .unwrap()
            .0
            .data(),
        checkpoint.data(),
    );
    assert_eq!(
        peer_heights
            .read()
            .unwrap()
            .highest_known_checkpoint_sequence_number(),
        Some(checkpoint.sequence_number()),
    );
    assert!(matches!(
        mailbox.try_recv().unwrap(),
        StateSyncMessage::StartSyncJob
    ));

    // A summary with the sequence number of a stored one but a different
    // digest is dropped.
    let (mut data, sig) = checkpoint.clone().into_data_and_sig();
    data.timestamp_ms += 1;
    let conflicting = CertifiedCheckpointSummary::new_from_data_and_sig(data, sig);
    assert_ne!(conflicting.digest(), checkpoint.digest());
    // The summary of the verified genesis checkpoint, one beyond the lookahead
    // and one larger than the size limit once decompressed are dropped as
    // well, but the peer's height still counts.
    let (mut data, sig) = ordered_checkpoints[2]
        .inner()
        .to_owned()
        .into_data_and_sig();
    data.version_specific_data = vec![0; StateSyncConfig::default().max_checkpoint_summary_size()];
    let oversized = CertifiedCheckpointSummary::new_from_data_and_sig(data, sig);
    for pushed in [
        conflicting,
        ordered_checkpoints[0].inner().to_owned(),
        ordered_checkpoints[3].inner().to_owned(),
        oversized,
    ] {
        let request = Request::new(pushed).with_extension(peer_id);
        server.push_checkpoint_summary(request).await.unwrap();
    }
    let peer_heights = peer_heights.read().unwrap();
    assert_eq!(peer_heights.peers.get(&peer_id).unwrap().height, 3);
    assert_eq!(peer_heights.unprocessed_checkpoints.len(), 1);
    assert_eq!(
        peer_heights
            .get_checkpoint_by_sequence_number(checkpoint.sequence_number())
            .map(|(checkpoint, _sender)| *checkpoint.digest()),
        Some(*checkpoint.digest())
    );
}

#[tokio::test]
async fn server_get_checkpoint() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, empty_contents);

    let store = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store).build_internal();

    // Requests for the Latest checkpoint should return the genesis checkpoint
    let response = server
        .get_checkpoint_summary(Request::new(GetCheckpointSummaryRequest::Latest))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        response.unwrap().data(),
        ordered_checkpoints.first().unwrap().data(),
    );

    // Requests for checkpoints that aren't in the server's store
    let requests = [
        GetCheckpointSummaryRequest::BySequenceNumber(9),
        GetCheckpointSummaryRequest::ByDigest(CheckpointDigest::new([10; 32])),
    ];
    for request in requests {
        let response = server
            .get_checkpoint_summary(Request::new(request))
            .await
            .unwrap()
            .into_inner();
        assert!(response.is_none());
    }

    // Populate the node's store with some checkpoints, synced in order.
    for checkpoint in ordered_checkpoints.clone() {
        let mut store = builder.store.inner_mut();
        store.insert_checkpoint(&checkpoint);
        store.update_highest_synced_checkpoint(&checkpoint);
    }
    let latest = ordered_checkpoints.last().unwrap().clone();

    let request = Request::new(GetCheckpointSummaryRequest::Latest);
    let response = server
        .get_checkpoint_summary(request)
        .await
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(response.data(), latest.data());

    for checkpoint in ordered_checkpoints {
        let request = Request::new(GetCheckpointSummaryRequest::ByDigest(*checkpoint.digest()));
        let response = server
            .get_checkpoint_summary(request)
            .await
            .unwrap()
            .into_inner()
            .unwrap();
        assert_eq!(response.data(), checkpoint.data());

        let request = Request::new(GetCheckpointSummaryRequest::BySequenceNumber(
            checkpoint.sequence_number(),
        ));
        let response = server
            .get_checkpoint_summary(request)
            .await
            .unwrap()
            .into_inner()
            .unwrap();
        assert_eq!(response.data(), checkpoint.data());
    }
}

#[tokio::test]
async fn isolated_sync_job() {
    // Build mock data
    let (committee, (ordered_checkpoints, _, sequence_number_to_digest, checkpoints)) =
        make_committee_and_checkpoints(0, 4, 100, None, empty_contents);

    // Build and connect two nodes — genesis is initialized in each store before
    // it is passed to the builder.
    let store_1 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let store_2 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_1).build();
    let network_1 = build_network(|router| router.merge(server));
    let (mut event_loop_1, _handle_1) = builder.build(network_1.clone());
    let (builder, server) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());
    network_1.connect(network_2.local_addr()).await.unwrap();

    // Node 2 will have all the data
    {
        let mut store = event_loop_2.store.inner_mut();
        for checkpoint in ordered_checkpoints.clone() {
            store.insert_checkpoint(&checkpoint);
        }
    }

    // Node 1 will know that Node 2 has the data
    event_loop_1.peer_heights.write().unwrap().peers.insert(
        network_2.peer_id(),
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: ordered_checkpoints.last().unwrap().sequence_number(),
            lowest: 0,
        },
    );
    event_loop_1
        .peer_heights
        .write()
        .unwrap()
        .insert_checkpoint(
            ordered_checkpoints.last().cloned().unwrap().into_inner(),
            network_2.peer_id(),
        );

    // Sync the data
    event_loop_1.maybe_start_checkpoint_summary_sync_task();
    event_loop_1.tasks.join_next().await.unwrap().unwrap();
    assert_eq!(
        ordered_checkpoints.last().map(|x| x.data()),
        Some(
            event_loop_1
                .store
                .try_get_highest_verified_checkpoint()
                .unwrap()
                .data()
        )
    );

    {
        let store = event_loop_1.store.inner();
        let expected = checkpoints
            .iter()
            .map(|(key, value)| (key, value.data()))
            .collect::<HashMap<_, _>>();
        let actual = store
            .checkpoints()
            .iter()
            .map(|(key, value)| (key, value.data()))
            .collect::<HashMap<_, _>>();
        assert_eq!(actual, expected);
        assert_eq!(
            store.checkpoint_sequence_number_to_digest(),
            &sequence_number_to_digest
        );
    }

    // Node 2 rejects a request larger than the state sync size limit before
    // handling it, and still handles one within the limit. Requests are
    // compressed, so the padding must not compress.
    let mut client = StateSyncClient::new(network_1.peer(network_2.peer_id()).unwrap());
    let (mut data, sig) = ordered_checkpoints[1]
        .clone()
        .into_inner()
        .into_data_and_sig();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    data.version_specific_data = (0..StateSyncConfig::default().max_checkpoint_summary_size())
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    let oversized = CertifiedCheckpointSummary::new_from_data_and_sig(data, sig);
    let status = client
        .push_checkpoint_summary(Request::new(oversized))
        .await
        .unwrap_err();
    assert_eq!(status.status(), StatusCode::BadRequest);
    client
        .push_checkpoint_summary(Request::new(ordered_checkpoints[1].clone().into_inner()))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_state_sync_using_checkpoint_archive() -> anyhow::Result<()> {
    telemetry_subscribers::init_for_testing();
    let committee =
        CommitteeFixture::generate(rand::rand_core::UnwrapErr(rand::rngs::SysRng), 0, 4);
    // build mock data
    let (ordered_checkpoints, _, sequence_number_to_digest, checkpoints) =
        committee.make_empty_checkpoints(100, None);
    // Node 2 deletes all checkpoints older than checkpoint 10, so Node 1 is
    // forced to backfill them from the archive
    let archive_summaries: Vec<_> = ordered_checkpoints[..10]
        .iter()
        .map(|checkpoint| checkpoint.clone().into_inner())
        .collect();
    let (store_1, _nodes) = start_sync_from_checkpoint_archive(
        &committee,
        &ordered_checkpoints,
        &archive_summaries,
        vec![],
    )
    .await?;

    let total_time = Instant::now();
    loop {
        {
            let store = store_1.inner();
            if let Some(highest_synced_checkpoint) = store.get_highest_synced_checkpoint() {
                if highest_synced_checkpoint.sequence_number
                    == ordered_checkpoints.last().unwrap().sequence_number
                {
                    // Node 1 is fully synced to the latest checkpoint on Node 2
                    let expected = checkpoints
                        .iter()
                        .map(|(key, value)| (key, value.data()))
                        .collect::<HashMap<_, _>>();
                    let actual = store
                        .checkpoints()
                        .iter()
                        .map(|(key, value)| (key, value.data()))
                        .collect::<HashMap<_, _>>();
                    assert_eq!(actual, expected);
                    assert_eq!(
                        store.checkpoint_sequence_number_to_digest(),
                        &sequence_number_to_digest
                    );
                    break;
                }
            }
        }
        if total_time.elapsed() > Duration::from_secs(20) {
            return Err(anyhow!("Test timed out"));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

#[tokio::test]
async fn archive_sync_applies_unsorted_pinned_checkpoints_from_the_config() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 12, None, empty_contents);
    let last_sequence_number = ordered_checkpoints.last().unwrap().sequence_number();

    // The archive has checkpoint 1 signed by a committee the node does not
    // know.
    let (_, (unverifiable_checkpoints, _, _, _)) = make_committee_and_checkpoints(
        0,
        4,
        1,
        Some(ordered_checkpoints[0].clone()),
        empty_contents,
    );
    let mut archive_summaries: Vec<_> = ordered_checkpoints[..4]
        .iter()
        .map(|checkpoint| checkpoint.clone().into_inner())
        .collect();
    assert_eq!(
        unverifiable_checkpoints[0].digest(),
        archive_summaries[1].digest()
    );
    archive_summaries[1] = unverifiable_checkpoints[0].clone().into_inner();

    // A lookup in a list in this order finds none of the pins.
    let pinned_checkpoints = [3, 2, 1]
        .map(|sequence_number| {
            (
                sequence_number,
                *ordered_checkpoints[sequence_number as usize].digest(),
            )
        })
        .to_vec();
    let (store_1, _nodes) = start_sync_from_checkpoint_archive(
        &committee,
        &ordered_checkpoints,
        &archive_summaries,
        pinned_checkpoints,
    )
    .await
    .unwrap();

    wait_for_watermarks(&store_1, last_sequence_number, last_sequence_number).await;
}

#[tokio::test]
async fn sync_with_checkpoints_being_inserted() {
    telemetry_subscribers::init_for_testing();
    // Build mock data
    let (committee, (ordered_checkpoints, _contents, sequence_number_to_digest, checkpoints)) =
        make_committee_and_checkpoints(0, 4, 4, None, empty_contents);

    // Build two nodes — genesis must be in the store before passing to the
    // builder so the cached genesis checkpoint is available.
    let store_1 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let store_2 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_1).build();
    let network_1 = build_network(|router| router.merge(server));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());
    let (builder, server) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server));
    let (event_loop_2, handle_2) = builder.build(network_2.clone());

    // Get handles to each node's stores
    let store_1 = event_loop_1.store.clone();
    let store_2 = event_loop_2.store.clone();
    // Make sure that node_1 knows about node_2
    event_loop_1.peer_heights.write().unwrap().peers.insert(
        network_2.peer_id(),
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 0,
            lowest: 0,
        },
    );
    // Start both event loops
    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());

    network_1.connect(network_2.local_addr()).await.unwrap();

    let mut subscriber_1 = handle_1.subscribe_to_synced_checkpoints();
    let mut subscriber_2 = handle_2.subscribe_to_synced_checkpoints();

    // Inject one checkpoint and verify that it was shared with the other node
    let mut checkpoint_iter = ordered_checkpoints.clone().into_iter().skip(1);
    let checkpoint = checkpoint_iter.next().unwrap();
    store_1
        .try_insert_checkpoint_contents(&checkpoint, empty_contents())
        .unwrap();
    store_1.insert_certified_checkpoint(&checkpoint);
    handle_1.send_checkpoint(checkpoint).await;

    timeout(Duration::from_secs(1), async {
        assert_eq!(
            subscriber_1.recv().await.unwrap().data(),
            ordered_checkpoints[1].data(),
        );
        assert_eq!(
            subscriber_2.recv().await.unwrap().data(),
            ordered_checkpoints[1].data()
        );
    })
    .await
    .unwrap();

    // Inject all the checkpoints
    for checkpoint in checkpoint_iter {
        store_1.insert_certified_checkpoint(&checkpoint);
        handle_1.send_checkpoint(checkpoint).await;
    }

    timeout(Duration::from_secs(1), async {
        for checkpoint in &ordered_checkpoints[2..] {
            assert_eq!(subscriber_1.recv().await.unwrap().data(), checkpoint.data());
            assert_eq!(subscriber_2.recv().await.unwrap().data(), checkpoint.data());
        }
    })
    .await
    .unwrap();

    let store_1 = store_1.inner();
    let store_2 = store_2.inner();
    assert_eq!(
        ordered_checkpoints.last().map(|x| x.digest()),
        store_1
            .get_highest_verified_checkpoint()
            .as_ref()
            .map(|x| x.digest())
    );
    assert_eq!(
        ordered_checkpoints.last().map(|x| x.digest()),
        store_2
            .get_highest_verified_checkpoint()
            .as_ref()
            .map(|x| x.digest())
    );

    let expected = checkpoints
        .iter()
        .map(|(key, value)| (key, value.data()))
        .collect::<HashMap<_, _>>();
    let actual_1 = store_1
        .checkpoints()
        .iter()
        .map(|(key, value)| (key, value.data()))
        .collect::<HashMap<_, _>>();
    assert_eq!(actual_1, expected);
    assert_eq!(
        store_1.checkpoint_sequence_number_to_digest(),
        &sequence_number_to_digest
    );

    let actual_2 = store_2
        .checkpoints()
        .iter()
        .map(|(key, value)| (key, value.data()))
        .collect::<HashMap<_, _>>();
    assert_eq!(actual_2, expected);
    assert_eq!(
        store_2.checkpoint_sequence_number_to_digest(),
        &sequence_number_to_digest
    );
}

#[tokio::test]
async fn sync_with_checkpoints_watermark() {
    telemetry_subscribers::init_for_testing();
    // Build mock data
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 4, None, random_contents);
    let last_checkpoint_seq = ordered_checkpoints
        .last()
        .cloned()
        .unwrap()
        .sequence_number();
    // Build and connect two nodes — genesis is initialized in each store before
    // it is passed to the builder.
    let genesis_checkpoint_content = contents.first().cloned().unwrap();
    let store_1 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        genesis_checkpoint_content.clone(),
        committee.committee().to_owned(),
    );
    let store_2 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        genesis_checkpoint_content.clone(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_1).build();
    let network_1 = build_network(|router| router.merge(server));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());
    let (builder, server) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server));
    let (event_loop_2, handle_2) = builder.build(network_2.clone());

    // Get handles to each node's stores
    let store_1 = event_loop_1.store.clone();
    let store_2 = event_loop_2.store.clone();
    let peer_id_1 = network_1.peer_id();

    let peer_heights_1 = event_loop_1.peer_heights.clone();
    let peer_heights_2 = event_loop_2.peer_heights.clone();
    peer_heights_1
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));
    peer_heights_2
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));

    // Start both event loops
    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());

    let mut subscriber_1 = handle_1.subscribe_to_synced_checkpoints();
    let mut subscriber_2 = handle_2.subscribe_to_synced_checkpoints();

    network_1.connect(network_2.local_addr()).await.unwrap();

    // Inject one checkpoint and verify that it was shared with the other node
    let mut checkpoint_iter = ordered_checkpoints.clone().into_iter().skip(1);
    let mut contents_iter = contents.clone().into_iter().skip(1);
    let checkpoint_1 = checkpoint_iter.next().unwrap();
    let contents_1 = contents_iter.next().unwrap();
    let checkpoint_seq = checkpoint_1.sequence_number();
    store_1
        .try_insert_checkpoint_contents(&checkpoint_1, contents_1.clone())
        .unwrap();
    store_1.insert_certified_checkpoint(&checkpoint_1);
    handle_1.send_checkpoint(checkpoint_1.clone()).await;

    timeout(Duration::from_secs(3), async {
        assert_eq!(
            subscriber_1.recv().await.unwrap().data(),
            ordered_checkpoints[1].data(),
        );
        assert_eq!(
            subscriber_2.recv().await.unwrap().data(),
            ordered_checkpoints[1].data()
        );
    })
    .await
    .unwrap();

    assert_eq!(
        store_1
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        checkpoint_seq
    );
    assert_eq!(
        store_2
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        checkpoint_seq
    );
    assert_eq!(
        store_1
            .try_get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        1
    );
    assert_eq!(
        store_2
            .try_get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        1
    );

    // So far so good.
    // Now we increase Peer 1's low watermark to a high number.
    let a_very_high_checkpoint_seq = 1000;
    store_1
        .inner_mut()
        .set_lowest_available_checkpoint(a_very_high_checkpoint_seq);

    assert!(peer_heights_2.write().unwrap().update_peer_info(
        peer_id_1,
        checkpoint_1.clone().into(),
        Some(a_very_high_checkpoint_seq),
        1,
    ));

    // Inject all the checkpoints to Peer 1
    for (checkpoint, contents) in checkpoint_iter.zip(contents_iter) {
        store_1
            .try_insert_checkpoint_contents(&checkpoint, contents)
            .unwrap();
        store_1.insert_certified_checkpoint(&checkpoint);
        handle_1.send_checkpoint(checkpoint).await;
    }

    // Peer 1 has all the checkpoint contents, but not Peer 2
    timeout(Duration::from_secs(1), async {
        for (checkpoint, contents) in ordered_checkpoints[2..]
            .iter()
            .zip(contents.clone().into_iter().skip(2))
        {
            assert_eq!(subscriber_1.recv().await.unwrap().data(), checkpoint.data());
            let contents_digest = contents.into_checkpoint_contents_digest();
            store_1
                .get_full_checkpoint_contents(&contents_digest)
                .unwrap();
            assert_eq!(store_2.get_full_checkpoint_contents(&contents_digest), None);
        }
    })
    .await
    .unwrap();
    subscriber_2.try_recv().unwrap_err();

    assert_eq!(
        store_1
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        ordered_checkpoints.last().unwrap().sequence_number()
    );
    assert_eq!(
        store_2
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        ordered_checkpoints[1].sequence_number()
    );

    assert_eq!(
        store_1
            .try_get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        last_checkpoint_seq
    );

    // Add Peer 3 — genesis is initialized in the store before it is passed to
    // the builder so the store is ready for handshake.
    let store_3 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        genesis_checkpoint_content.clone(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_3).build();
    let network_3 = build_network(|router| router.merge(server));
    let (event_loop_3, handle_3) = builder.build(network_3.clone());

    let mut subscriber_3 = handle_3.subscribe_to_synced_checkpoints();
    let store_3 = event_loop_3.store.clone();
    let peer_heights_3 = event_loop_3.peer_heights.clone();
    peer_heights_3
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));
    tokio::spawn(event_loop_3.start());
    network_3.connect(network_1.local_addr()).await.unwrap();
    network_3.connect(network_2.local_addr()).await.unwrap();

    // Peer 3 is able to sync checkpoint 1 with the help from Peer 2
    timeout(Duration::from_secs(3), async {
        assert_eq!(
            subscriber_3.recv().await.unwrap().data(),
            ordered_checkpoints[1].data()
        );
        let contents_digest = contents[1].clone().into_checkpoint_contents_digest();
        store_3
            .get_full_checkpoint_contents(&contents_digest)
            .unwrap();
    })
    .await
    .unwrap();
    subscriber_3.try_recv().unwrap_err();
    subscriber_2.try_recv().unwrap_err();

    assert_eq!(
        store_2
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        ordered_checkpoints[1].sequence_number(),
    );
    assert_eq!(
        store_3
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        ordered_checkpoints[1].sequence_number(),
    );

    // Now set Peer 1's low watermark back to 0
    store_1.inner_mut().set_lowest_available_checkpoint(0);

    // Peer 2 and Peer 3 will know about this change by
    // `get_checkpoint_availability` Soon we expect them to have all
    // checkpoints's content.
    timeout(Duration::from_secs(6), async {
        for (checkpoint, contents) in ordered_checkpoints[2..]
            .iter()
            .zip(contents.clone().into_iter().skip(2))
        {
            assert_eq!(subscriber_2.recv().await.unwrap().data(), checkpoint.data());
            assert_eq!(subscriber_3.recv().await.unwrap().data(), checkpoint.data());
            let contents_digest = contents.into_checkpoint_contents_digest();
            store_2
                .get_full_checkpoint_contents(&contents_digest)
                .unwrap();
            store_3
                .get_full_checkpoint_contents(&contents_digest)
                .unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        store_2
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        last_checkpoint_seq
    );
    assert_eq!(
        store_3
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        last_checkpoint_seq
    );
    assert_eq!(
        store_2
            .try_get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        last_checkpoint_seq
    );
    assert_eq!(
        store_3
            .try_get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        last_checkpoint_seq
    );

    // Now set Peer 1 and 2's low watermark to a very high number
    store_1
        .inner_mut()
        .set_lowest_available_checkpoint(a_very_high_checkpoint_seq);

    store_2
        .inner_mut()
        .set_lowest_available_checkpoint(a_very_high_checkpoint_seq);

    // Start Peer 4 — genesis is initialized in the store before it is passed
    // to the builder.
    let store_4 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        genesis_checkpoint_content,
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_4).build();
    let network_4 = build_network(|router| router.merge(server));
    let (event_loop_4, handle_4) = builder.build(network_4.clone());

    let mut subscriber_4 = handle_4.subscribe_to_synced_checkpoints();
    let store_4 = event_loop_4.store.clone();
    let peer_heights_4 = event_loop_4.peer_heights.clone();
    peer_heights_4
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));
    tokio::spawn(event_loop_4.start());
    // Need to connect 4 to 1, 2, 3 manually, as it does not have discovery enabled
    network_4.connect(network_1.local_addr()).await.unwrap();
    network_4.connect(network_2.local_addr()).await.unwrap();
    network_4.connect(network_3.local_addr()).await.unwrap();

    // Peer 4 syncs everything with Peer 3
    timeout(Duration::from_secs(3), async {
        for (checkpoint, contents) in ordered_checkpoints[1..]
            .iter()
            .zip(contents.clone().into_iter().skip(1))
        {
            assert_eq!(subscriber_4.recv().await.unwrap().data(), checkpoint.data());
            let contents_digest = contents.into_checkpoint_contents_digest();
            store_4
                .get_full_checkpoint_contents(&contents_digest)
                .unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        store_4
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        last_checkpoint_seq
    );
}

/// Regression test for https://github.com/iotaledger/iota/issues/11496.
///
/// When checkpoint content is unavailable
/// (`ContentSyncError::PrunedOnAllPeers`) during content sync attempt the
/// failing checkpoint must be retried first before trying to sync later
/// checkpoints.
#[tokio::test]
async fn sync_with_checkpoints_gap() -> anyhow::Result<()> {
    telemetry_subscribers::init_for_testing();

    // 6 checkpoints: genesis (seq 0) + sequences 1–5.
    // Checkpoint 1 will be simulated as "pruned" on the peer; 2–5 are available.
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 6, None, random_contents);

    let genesis_content = contents.first().cloned().unwrap();
    let genesis_checkpoint = ordered_checkpoints.first().cloned().unwrap();

    let store_1 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        genesis_content.clone(),
        committee.committee().to_owned(),
    );
    let store_2 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        genesis_content.clone(),
        committee.committee().to_owned(),
    );

    let (builder_1, server_1) = Builder::new().store(store_1.clone()).build();
    let network_1 = build_network(|router| router.merge(server_1));
    let (event_loop_1, _handle_1) = builder_1.build(network_1.clone());

    // Shorten the retry back-off so checkpoint 1's failure loop cycles quickly
    // and any watermark regression shows up within the 2 s assertion window.
    let config_2 = StateSyncConfig {
        wait_interval_when_no_peer_to_sync_content_ms: Some(50),
        ..Default::default()
    };
    let (builder_2, server_2) = Builder::new()
        .config(config_2)
        .store(store_2.clone())
        .build();
    let network_2 = build_network(|router| router.merge(server_2));
    let (event_loop_2, _handle_2) = builder_2.build(network_2.clone());

    // Node 1: insert all summaries and contents (sequences 0–5), synced
    // watermark at 5.
    {
        let mut store_1 = store_1.inner_mut();
        for (checkpoint, content) in ordered_checkpoints.iter().zip(contents.iter()) {
            store_1.insert_checkpoint(checkpoint);
            store_1.insert_checkpoint_contents(checkpoint, content.clone());
            store_1.update_highest_synced_checkpoint(checkpoint);
        }
    }

    // Simulate checkpoint 1 being pruned: set node 1's lowest-available
    // watermark to 2.  Node 2 will learn this via the handshake and see
    // `is_pruned = true` for checkpoint 1 (seq 1 < lowest 2) while
    // checkpoints 2–5 remain fetchable (seq >= 2).
    store_1.inner_mut().set_lowest_available_checkpoint(2);

    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());
    network_2.connect(network_1.local_addr()).await.unwrap();

    let genesis_seq = genesis_checkpoint.sequence_number();
    let last_seq = ordered_checkpoints.last().unwrap().sequence_number();

    // Wait for node 2 to verify all summaries (sequences 0–5).
    timeout(Duration::from_secs(10), async {
        loop {
            if store_2
                .try_get_highest_verified_checkpoint()
                .unwrap()
                .sequence_number()
                == last_seq
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("node 2 failed to sync all checkpoint summaries");

    // Give the content-sync loop 2 s to run.  With a 50 ms retry interval
    // ~40 retry cycles fire for checkpoint 1.  If push_back were used
    // (pre-fix), checkpoints 2–5 would advance the watermark to 5 within
    // this window.
    tokio::time::sleep(Duration::from_secs(2)).await;

    assert!(
        store_2
            .get_full_checkpoint_contents_by_sequence_number(2)
            .is_some(),
        "content loop did not even fetch seq 2 within the window — test is not exercising the gap",
    );

    // REGRESSION CHECK: the synced watermark must not have advanced past
    // genesis (sequence 0) while checkpoint 1's contents are unavailable.
    assert_eq!(
        store_2
            .try_get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        genesis_seq,
        "synced watermark advanced past genesis even though checkpoint 1 \
         contents are unavailable — regression from PR #11485 (push_back bug)"
    );

    // Restore availability: lower the watermark to 0.  Node 2 will refresh
    // node 1's watermark on the next periodic tick (≤5 s) and unblock
    // checkpoint 1's content sync.
    store_1.inner_mut().set_lowest_available_checkpoint(0);

    // Allow up to 12 s for the tick, the watermark refresh, and the full sync.
    timeout(Duration::from_secs(12), async {
        loop {
            if store_2
                .try_get_highest_synced_checkpoint()
                .unwrap()
                .sequence_number()
                == last_seq
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("node 2 failed to fully sync after checkpoint 1 became available");

    // Verify that all checkpoint contents are present in node 2's store.
    for (i, checkpoint) in ordered_checkpoints.iter().enumerate() {
        assert!(
            store_2
                .get_full_checkpoint_contents_by_sequence_number(checkpoint.sequence_number())
                .is_some(),
            "checkpoint {i} contents missing from synced store"
        );
    }

    Ok(())
}

/// Checkpoints with more transactions than
/// `checkpoint_content_download_tx_concurrency` are still synced, one at a
/// time, and a limit that fits some checkpoints lets that many download at
/// once.
#[tokio::test]
async fn checkpoints_over_tx_concurrency_limit_keep_syncing() {
    telemetry_subscribers::init_for_testing();

    // Every checkpoint has one transaction.
    sync_with_tx_concurrency_limit(0, 1).await;
    sync_with_tx_concurrency_limit(2, 2).await;
}

/// Syncs one-transaction checkpoints from a peer with
/// `checkpoint_content_download_tx_concurrency` set to `tx_concurrency_limit`,
/// and checks that the highest number of contents requests the peer handled at
/// the same time is `expected_max_in_flight`.
async fn sync_with_tx_concurrency_limit(tx_concurrency_limit: u64, expected_max_in_flight: usize) {
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 6, None, random_contents);

    let store_1 = store_with_genesis_state(
        ordered_checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().to_owned(),
    );
    let store_2 = store_with_genesis_state(
        ordered_checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().to_owned(),
    );
    {
        let mut store_1 = store_1.inner_mut();
        for (checkpoint, content) in ordered_checkpoints.iter().zip(contents.iter()) {
            store_1.insert_checkpoint(checkpoint);
            store_1.insert_checkpoint_contents(checkpoint, content.clone());
            store_1.update_highest_synced_checkpoint(checkpoint);
        }
    }

    let (builder_1, server_1) = Builder::new().store(store_1).build_internal();
    let server_1 = PeerCountingContentsDownloads {
        inner: server_1,
        in_flight: Default::default(),
        max_in_flight: Default::default(),
    };
    let max_in_flight = server_1.max_in_flight.clone();
    let network_1 = build_network(|router| router.add_rpc_service(StateSyncServer::new(server_1)));
    let (event_loop_1, _handle_1) = builder_1.build(network_1.clone());

    let config_2 = StateSyncConfig {
        checkpoint_content_download_tx_concurrency: Some(tx_concurrency_limit),
        wait_interval_when_no_peer_to_sync_content_ms: Some(50),
        ..Default::default()
    };
    let (builder_2, server_2) = Builder::new()
        .config(config_2)
        .store(store_2.clone())
        .build();
    let network_2 = build_network(|router| router.merge(server_2));
    let (event_loop_2, handle_2) = builder_2.build(network_2.clone());
    let mut synced = handle_2.subscribe_to_synced_checkpoints();

    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());
    network_2.connect(network_1.local_addr()).await.unwrap();

    for checkpoint in &ordered_checkpoints[1..] {
        let actual = timeout(Duration::from_secs(10), synced.recv())
            .await
            .expect("checkpoints must keep syncing under the transaction concurrency limit")
            .unwrap();
        assert_eq!(actual.digest(), checkpoint.digest());
        assert!(
            store_2
                .get_full_checkpoint_contents_by_sequence_number(checkpoint.sequence_number())
                .is_some()
        );
    }
    assert_eq!(max_in_flight.load(Ordering::SeqCst), expected_max_in_flight);
}

/// A peer that serves `inner` and records the highest number of checkpoint
/// contents requests it was handling at the same time.
struct PeerCountingContentsDownloads {
    inner: Server<SharedInMemoryStore>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
}

#[anemo::async_trait]
impl StateSync for PeerCountingContentsDownloads {
    async fn push_checkpoint_summary(
        &self,
        request: Request<CertifiedCheckpointSummary>,
    ) -> Result<Response<()>, Status> {
        self.inner.push_checkpoint_summary(request).await
    }

    async fn get_checkpoint_summary(
        &self,
        request: Request<GetCheckpointSummaryRequest>,
    ) -> Result<Response<Option<CertifiedCheckpointSummary>>, Status> {
        self.inner.get_checkpoint_summary(request).await
    }

    async fn get_checkpoint_availability(
        &self,
        request: Request<()>,
    ) -> Result<Response<GetCheckpointAvailabilityResponse>, Status> {
        self.inner.get_checkpoint_availability(request).await
    }

    async fn get_checkpoint_contents(
        &self,
        request: Request<CheckpointContentsDigest>,
    ) -> Result<Response<Option<FullCheckpointContents>>, Status> {
        let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(in_flight, Ordering::SeqCst);
        // Hold the request so that downloads started together overlap.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let response = self.inner.get_checkpoint_contents(request).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        response
    }

    async fn exchange_state_sync_handshake(
        &self,
        request: Request<StateSyncHandshake>,
    ) -> Result<Response<StateSyncHandshake>, Status> {
        self.inner.exchange_state_sync_handshake(request).await
    }
}

#[test]
fn test_checkpoint_archive_sync_end() {
    use crate::state_sync::checkpoint_archive_sync_end;

    // The run ends just below the peers' lowest checkpoint.
    assert_eq!(checkpoint_archive_sync_end(1, 100), Some(99));

    // Peers already cover everything from checkpoint 1 on.
    assert_eq!(checkpoint_archive_sync_end(1, 1), None);
    assert_eq!(checkpoint_archive_sync_end(1, 0), None);
}

#[test]
fn test_required_executed_checkpoint() {
    use crate::state_sync::worker::required_executed_checkpoint;

    // Within the cap of checkpoint 0: nothing to wait for.
    assert_eq!(required_executed_checkpoint(30, 30), 0);
    assert_eq!(required_executed_checkpoint(50, 1000), 0);

    // Past the cap: execution has to reach the checkpoint the cap is anchored
    // to, so that inserting stays exactly at the cap.
    assert_eq!(required_executed_checkpoint(31, 30), 1);
    assert_eq!(required_executed_checkpoint(51, 30), 21);
}

/// State sync can verify a checkpoint and still be downloading its contents
/// when consensus hands it the next checkpoint. The synced watermark promises
/// that the contents of every checkpoint up to it are stored, and the
/// checkpoint executor panics when they are missing, so the checkpoint from
/// consensus must not move the watermark past the one still downloading. Once
/// those contents are stored, both checkpoints are synced.
#[tokio::test]
async fn a_checkpoint_from_consensus_waits_for_the_contents_before_it() {
    telemetry_subscribers::init_for_testing();
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, random_contents);
    let genesis_checkpoint = ordered_checkpoints[0].clone();
    let genesis_contents = contents[0].clone();

    // Node 1 has verified checkpoint 1, but not yet downloaded its contents.
    let store_1 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        genesis_contents.clone(),
        committee.committee().to_owned(),
    );
    store_1
        .inner_mut()
        .insert_checkpoint(&ordered_checkpoints[1]);
    let (builder, server) = Builder::new()
        .store(store_1)
        .config(StateSyncConfig {
            interval_period_ms: Some(50),
            ..Default::default()
        })
        .build();
    let network_1 = build_network(|router| router.merge(server));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());
    let store_1 = event_loop_1.store.clone();

    // Node 2 has synced both checkpoints and serves their contents.
    let store_2 = store_with_genesis_state(
        genesis_checkpoint,
        genesis_contents,
        committee.committee().to_owned(),
    );
    for (checkpoint, contents) in ordered_checkpoints.iter().zip(&contents).skip(1) {
        let mut store_2 = store_2.inner_mut();
        store_2.insert_checkpoint_contents(checkpoint, contents.clone());
        store_2.insert_checkpoint(checkpoint);
        store_2.update_highest_synced_checkpoint(checkpoint);
    }
    let (builder, server) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());

    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());

    // Consensus hands node 1 checkpoint 2, whose contents it built itself,
    // before node 1 can reach a peer for the contents of checkpoint 1.
    store_1
        .inner_mut()
        .insert_checkpoint_contents(&ordered_checkpoints[2], contents[2].clone());
    store_1.insert_certified_checkpoint(&ordered_checkpoints[2]);
    handle_1
        .send_checkpoint(ordered_checkpoints[2].clone())
        .await;
    wait_for_watermarks(&store_1, 2, 0).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        store_1.get_highest_synced_checkpoint_seq_number(),
        0,
        "the synced watermark passed checkpoint 1, whose contents are not stored",
    );

    // Once node 1 can download the contents of checkpoint 1, it syncs both.
    network_1.connect(network_2.local_addr()).await.unwrap();
    wait_for_watermarks(&store_1, 2, 2).await;
}

/// A checkpoint from consensus that waits for the contents of the checkpoints
/// before it is marked synced by the content sync task, which finds its
/// contents in the store. The content sync target must cover it even when no
/// peer reports a checkpoint above the one this node has synced.
#[tokio::test]
async fn a_waiting_checkpoint_from_consensus_raises_the_content_sync_target() {
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, random_contents);
    let store = store_with_genesis_state(
        ordered_checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().to_owned(),
    );
    // Checkpoint 1 is verified, but its contents are not stored yet.
    store.inner_mut().insert_checkpoint(&ordered_checkpoints[1]);
    let (builder, _server) = Builder::new().store(store).build();
    let (mut event_loop, _handle) = builder.build(build_network(|router| router));
    // The only peer reports nothing above what this node has synced.
    event_loop.peer_heights.write().unwrap().peers.insert(
        PeerId([9; 32]),
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 0,
            lowest: 0,
        },
    );

    event_loop
        .store
        .inner_mut()
        .insert_checkpoint_contents(&ordered_checkpoints[2], contents[2].clone());
    event_loop
        .store
        .insert_certified_checkpoint(&ordered_checkpoints[2]);
    event_loop.handle_checkpoint_from_consensus(Box::new(ordered_checkpoints[2].clone()));
    assert_eq!(
        event_loop.store.get_highest_synced_checkpoint_seq_number(),
        0
    );

    let (target_sender, target_receiver) = watch::channel(0);
    event_loop.maybe_trigger_checkpoint_contents_sync_task(&target_sender);
    assert_eq!(*target_receiver.borrow(), 2);
}

/// A node can restart with verified checkpoints above its synced watermark
/// whose contents only it can provide, from the store or from its own replay,
/// such as the last checkpoint of an epoch that no node has executed. No new
/// checkpoint comes from consensus after the epoch's last one, and no peer
/// reports a higher checkpoint, so the content sync task must start for the
/// verified checkpoints on its own and mark them synced.
#[tokio::test]
async fn verified_checkpoints_with_stored_contents_are_synced_after_a_restart() {
    telemetry_subscribers::init_for_testing();
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, random_contents);
    let store = store_with_genesis_state(
        ordered_checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().to_owned(),
    );
    for (checkpoint, contents) in ordered_checkpoints.iter().zip(&contents).skip(1) {
        let mut store = store.inner_mut();
        store.insert_checkpoint_contents(checkpoint, contents.clone());
        store.insert_checkpoint(checkpoint);
    }
    let (builder, server) = Builder::new()
        .store(store.clone())
        .config(StateSyncConfig {
            interval_period_ms: Some(50),
            ..Default::default()
        })
        .sync_summaries_to_epoch_end(Arc::new(AtomicBool::new(true)))
        .build();
    let network = build_network(|router| router.merge(server));
    let (event_loop, _handle) = builder.build(network.clone());
    tokio::spawn(event_loop.start());

    wait_for_watermarks(&store, 2, 2).await;
}

/// The checkpoint aggregator stores a checkpoint it certified before state
/// sync verifies it, and a node can stop in between. After the restart the
/// aggregator does not send that checkpoint again, and when it is the last
/// checkpoint of an epoch no later checkpoint comes from consensus. State
/// sync must verify the stored checkpoints above its verified watermark at
/// startup, and mark them synced once their contents are stored.
#[tokio::test]
async fn stored_checkpoints_above_the_verified_watermark_are_verified_after_a_restart() {
    telemetry_subscribers::init_for_testing();
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 4, None, random_contents);
    let store = store_with_genesis_state(
        ordered_checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().to_owned(),
    );
    // Checkpoint 1 is verified and synced; the ones after it are stored with
    // their contents but not verified.
    {
        let mut store = store.inner_mut();
        store.insert_checkpoint_contents(&ordered_checkpoints[1], contents[1].clone());
        store.insert_checkpoint(&ordered_checkpoints[1]);
        store.update_highest_synced_checkpoint(&ordered_checkpoints[1]);
        for (checkpoint, contents) in ordered_checkpoints.iter().zip(&contents).skip(2) {
            store.insert_checkpoint_contents(checkpoint, contents.clone());
            store.insert_certified_checkpoint(checkpoint);
        }
    }
    let (builder, server) = Builder::new()
        .store(store.clone())
        .config(StateSyncConfig {
            interval_period_ms: Some(50),
            ..Default::default()
        })
        .sync_summaries_to_epoch_end(Arc::new(AtomicBool::new(true)))
        .build();
    let network = build_network(|router| router.merge(server));
    let (event_loop, _handle) = builder.build(network.clone());
    tokio::spawn(event_loop.start());

    wait_for_watermarks(&store, 3, 3).await;
}

#[tokio::test]
async fn peer_sync_pauses_while_too_far_ahead_of_execution() {
    telemetry_subscribers::init_for_testing();
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 6, None, random_contents);
    let last_checkpoint_seq = ordered_checkpoints.last().unwrap().sequence_number();
    let genesis_checkpoint = ordered_checkpoints.first().cloned().unwrap();
    let genesis_contents = contents.first().cloned().unwrap();

    // Node 1 has every checkpoint and serves node 2.
    let store_1 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        genesis_contents.clone(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_1).build();
    let network_1 = build_network(|router| router.merge(server));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());
    let store_1 = event_loop_1.store.clone();

    // Node 2 may sync at most 2 checkpoints past its executed watermark, which
    // stays at genesis until this test moves it.
    let store_2 = ExecutingStore::new(store_with_genesis_state(
        genesis_checkpoint,
        genesis_contents,
        committee.committee().to_owned(),
    ));
    store_2.set_highest_executed_checkpoint(0);
    let (builder, server) = Builder::new()
        .store(store_2)
        .config(StateSyncConfig {
            max_checkpoints_ahead_of_execution: NonZeroU64::new(2),
            // No tick comes after the first, so only execution can resume
            // sync.
            interval_period_ms: Some(NO_TICK_INTERVAL_MS),
            ..Default::default()
        })
        .build();
    let network_2 = build_network(|router| router.merge(server));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());
    let store_2 = event_loop_2.store.clone();

    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());
    network_1.connect(network_2.local_addr()).await.unwrap();

    // Hand node 1 every checkpoint, which it announces to node 2.
    for (checkpoint, contents) in ordered_checkpoints
        .iter()
        .zip(contents.iter())
        .skip(1)
        .map(|(checkpoint, contents)| (checkpoint.clone(), contents.clone()))
    {
        store_1
            .try_insert_checkpoint_contents(&checkpoint, contents)
            .unwrap();
        store_1.insert_certified_checkpoint(&checkpoint);
        handle_1.send_checkpoint(checkpoint).await;
    }

    // Node 2 stops at the bound: it neither verifies summaries nor syncs
    // contents beyond it, though node 1 offers everything up to the last
    // checkpoint.
    wait_for_watermarks(&store_2.store, 2, 2).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(store_2.get_highest_verified_checkpoint_seq_number(), 2);
    assert_eq!(store_2.get_highest_synced_checkpoint_seq_number(), 2);
    assert_eq!(
        store_1.get_highest_synced_checkpoint_seq_number(),
        last_checkpoint_seq
    );

    // Both watermarks follow execution as it advances.
    store_2.set_highest_executed_checkpoint(3);
    wait_for_watermarks(&store_2.store, last_checkpoint_seq, last_checkpoint_seq).await;
}

#[tokio::test]
async fn peer_content_sync_pauses_when_summaries_run_ahead() {
    telemetry_subscribers::init_for_testing();
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 6, None, random_contents);
    let last_checkpoint_seq = ordered_checkpoints.last().unwrap().sequence_number();
    let genesis_checkpoint = ordered_checkpoints.first().cloned().unwrap();
    let genesis_contents = contents.first().cloned().unwrap();

    // Node 1 has every checkpoint and serves node 2.
    let store_1 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        genesis_contents.clone(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_1).build();
    let network_1 = build_network(|router| router.merge(server));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());
    let store_1 = event_loop_1.store.clone();
    for (checkpoint, contents) in ordered_checkpoints
        .iter()
        .zip(contents.iter())
        .skip(1)
        .map(|(checkpoint, contents)| (checkpoint.clone(), contents.clone()))
    {
        store_1
            .try_insert_checkpoint_contents(&checkpoint, contents)
            .unwrap();
        store_1.insert_certified_checkpoint(&checkpoint);
    }

    // Node 2 already holds every summary, the way consensus or archive sync
    // leaves them, so its verified watermark is at the last checkpoint before
    // contents sync starts. Only the contents are missing, and it has
    // executed nothing yet, not even genesis.
    let store_2 = ExecutingStore::new(store_with_genesis_state(
        genesis_checkpoint,
        genesis_contents,
        committee.committee().to_owned(),
    ));
    for checkpoint in ordered_checkpoints.iter().skip(1) {
        store_2.store.inner_mut().insert_checkpoint(checkpoint);
    }
    let (builder, server) = Builder::new()
        .store(store_2)
        .config(StateSyncConfig {
            max_checkpoints_ahead_of_execution: NonZeroU64::new(2),
            interval_period_ms: Some(NO_TICK_INTERVAL_MS),
            ..Default::default()
        })
        .build();
    let network_2 = build_network(|router| router.merge(server));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());
    let store_2 = event_loop_2.store.clone();

    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());
    network_1.connect(network_2.local_addr()).await.unwrap();
    for checkpoint in ordered_checkpoints.iter().skip(1).cloned() {
        handle_1.send_checkpoint(checkpoint).await;
    }

    // Contents stop at the bound even though every summary is already there.
    wait_for_watermarks(&store_2.store, last_checkpoint_seq, 2).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(store_2.get_highest_synced_checkpoint_seq_number(), 2);

    // And follow execution as it advances.
    store_2.set_highest_executed_checkpoint(2);
    wait_for_watermarks(&store_2.store, last_checkpoint_seq, 4).await;
}

#[tokio::test]
async fn pushed_summaries_above_the_sync_target_are_dropped() {
    telemetry_subscribers::init_for_testing();
    let (committee, (ordered_checkpoints, contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 6, None, random_contents);
    let last_checkpoint_seq = ordered_checkpoints.last().unwrap().sequence_number();
    let genesis_checkpoint = ordered_checkpoints.first().cloned().unwrap();
    let genesis_contents = contents.first().cloned().unwrap();

    // Node 1 serves node 2, and is given its checkpoints in two rounds below.
    let store_1 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        genesis_contents.clone(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_1).build();
    let network_1 = build_network(|router| router.merge(server));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());
    let store_1 = event_loop_1.store.clone();

    // Node 2 holds at 2 checkpoints past its executed watermark.
    let store_2 = store_with_genesis_state(
        genesis_checkpoint,
        genesis_contents,
        committee.committee().to_owned(),
    );
    store_2.inner_mut().set_highest_executed_checkpoint(0);
    let (builder, server) = Builder::new()
        .store(store_2)
        .config(StateSyncConfig {
            max_checkpoints_ahead_of_execution: NonZeroU64::new(2),
            interval_period_ms: Some(50),
            ..Default::default()
        })
        .build();
    let network_2 = build_network(|router| router.merge(server));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());
    let store_2 = event_loop_2.store.clone();
    let peer_heights_2 = event_loop_2.peer_heights.clone();

    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());
    network_1.connect(network_2.local_addr()).await.unwrap();

    let give_to_node_1 = |sequence_numbers: std::ops::RangeInclusive<usize>| {
        let (store_1, handle_1) = (store_1.clone(), handle_1.clone());
        let (ordered_checkpoints, contents) = (ordered_checkpoints.clone(), contents.clone());
        async move {
            for i in sequence_numbers {
                store_1
                    .try_insert_checkpoint_contents(&ordered_checkpoints[i], contents[i].clone())
                    .unwrap();
                store_1.insert_certified_checkpoint(&ordered_checkpoints[i]);
                handle_1
                    .send_checkpoint(ordered_checkpoints[i].clone())
                    .await;
            }
        }
    };

    // Node 2 syncs up to the bound and stops there, which also means it has
    // node 1 registered as a peer.
    give_to_node_1(1..=2).await;
    wait_for_watermarks(&store_2, 2, 2).await;

    // Node 1 now produces the rest and pushes each summary to node 2, which is
    // not going to process any of them until execution advances. Node 2 must
    // not hold them for the whole wait. The peers' tip is exempt: the periodic
    // peer query keeps putting it back.
    give_to_node_1(3..=last_checkpoint_seq as usize).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    for sequence_number in 3..last_checkpoint_seq {
        assert!(
            peer_heights_2
                .read()
                .unwrap()
                .get_checkpoint_by_sequence_number(sequence_number)
                .is_none(),
            "summary {sequence_number} is above the sync target and should not be cached",
        );
    }

    // Dropping them does not cost node 2 the peers' height, so sync resumes.
    store_2.inner_mut().set_highest_executed_checkpoint(3);
    wait_for_watermarks(&store_2, last_checkpoint_seq, last_checkpoint_seq).await;
}

/// Tests that the max_checkpoint_lookahead config correctly limits how far
/// ahead pushed checkpoints can be stored, and that state sync still works
/// correctly to eventually sync all checkpoints.
#[tokio::test]
async fn sync_with_max_lookahead_rejection() {
    telemetry_subscribers::init_for_testing();
    let num_checkpoints: u64 = 20;
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, num_checkpoints as usize, None, empty_contents);
    let small_lookahead: u64 = 5;
    let config_with_small_lookahead = StateSyncConfig {
        max_checkpoint_lookahead: NonZeroU64::new(small_lookahead),
        ..Default::default()
    };

    // Build Node 1 (the receiving node) with small lookahead.
    let store_1 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (
        UnstartedStateSync {
            handle: _handle_1,
            mailbox: _mailbox_1,
            peer_heights: peer_heights_1,
            ..
        },
        server_1,
    ) = Builder::new()
        .store(store_1.clone())
        .config(config_with_small_lookahead.clone())
        .build_internal();

    // Build Node 2 (the source node with all checkpoints)
    let store_2 = store_with_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (builder, state_sync_router) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());

    // Populate Node 2's store with all checkpoints and contents
    {
        let mut store = event_loop_2.store.inner_mut();
        for checkpoint in ordered_checkpoints.iter().skip(1) {
            store.insert_checkpoint(checkpoint);
            store.insert_checkpoint_contents(checkpoint, empty_contents());
            store.update_highest_synced_checkpoint(checkpoint);
        }
    }

    // Set up peer info so the server recognizes the fake peer for initial test
    let fake_peer_id = PeerId([9; 32]);
    peer_heights_1.write().unwrap().insert_peer_info(
        fake_peer_id,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 0,
            lowest: 0,
        },
    );

    // Phase 1: Verify lookahead rejection by manually pushing checkpoints
    // Push all checkpoints via the server handler - server should reject those
    // beyond lookahead
    for checkpoint in ordered_checkpoints.iter().skip(1) {
        let request = Request::new(checkpoint.clone().into_inner()).with_extension(fake_peer_id);
        server_1.push_checkpoint_summary(request).await.unwrap();
    }

    // Verify the lookahead logic:
    // - Checkpoints 1-5 should be stored (within lookahead from genesis at 0)
    // - Checkpoints 6-19 should NOT be stored (beyond lookahead)
    {
        let heights = peer_heights_1.read().unwrap();

        for seq in 1..=small_lookahead {
            assert!(
                heights.unprocessed_checkpoints.contains_key(&seq),
                "Checkpoint {seq} should be stored (within lookahead of {small_lookahead})",
            );
        }

        for seq in (small_lookahead + 1)..num_checkpoints {
            assert!(
                !heights.unprocessed_checkpoints.contains_key(&seq),
                "Checkpoint {seq} should NOT be stored (beyond lookahead of {small_lookahead})",
            );
        }

        // Peer height should be updated even for rejected checkpoints
        let peer_info = heights.peers.get(&fake_peer_id).unwrap();
        assert_eq!(
            peer_info.height,
            ordered_checkpoints.last().unwrap().sequence_number(),
            "Peer height should be updated even for rejected checkpoints"
        );
    }

    // Phase 2: Now build a proper Node 1 with networking and start the sync loop
    // to verify that sync works correctly despite the lookahead limit
    let (builder, state_sync_router) = Builder::new()
        .store(store_1.clone())
        .config(config_with_small_lookahead)
        .build();
    let network_1 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_1, _handle_1) = builder.build(network_1.clone());

    let peer_heights_1 = event_loop_1.peer_heights.clone();
    peer_heights_1
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));

    let peer_id_2 = network_2.peer_id();

    // Start both event loops
    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());

    // Connect the networks
    network_1.connect(network_2.local_addr()).await.unwrap();

    // Wait for peer discovery
    timeout(Duration::from_secs(5), async {
        loop {
            if peer_heights_1
                .read()
                .unwrap()
                .peers
                .contains_key(&peer_id_2)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("Peer discovery timed out");

    // Wait for sync to complete - Node 1 should eventually sync all checkpoints
    // despite the lookahead limit, because the sync loop handles this correctly
    let last_checkpoint_seq = ordered_checkpoints.last().unwrap().sequence_number();
    wait_for_watermarks(&store_1, last_checkpoint_seq, last_checkpoint_seq).await;

    // Verify all checkpoint contents are available
    for checkpoint in ordered_checkpoints.iter().skip(1) {
        assert!(
            store_1
                .get_full_checkpoint_contents(&checkpoint.contents_digest)
                .is_some(),
            "Checkpoint {} contents should be available",
            checkpoint.sequence_number()
        );
    }
}

#[tokio::test]
// Test that checkpoint summary sync crosses an epoch boundary: the end-of-epoch
// checkpoint gives the store the next epoch's committee, and the checkpoints
// signed by that committee are then verified and stored.
async fn sync_across_epoch_boundary() {
    let (committee_0, (epoch_0_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, empty_contents);
    let committee_1 =
        CommitteeFixture::generate(rand::rand_core::UnwrapErr(rand::rngs::SysRng), 1, 4);
    let (_, _, end_of_epoch_checkpoint) = committee_0.make_end_of_epoch_checkpoint(
        epoch_0_checkpoints.last().cloned().unwrap(),
        Some(EndOfEpochData {
            next_epoch_committee: committee_1.committee().committee_members(),
            next_epoch_protocol_version: 1,
            epoch_commitments: vec![],
            epoch_supply_change: 0,
        }),
    );
    let (epoch_1_checkpoints, _, _, _) =
        committee_1.make_empty_checkpoints(3, Some(end_of_epoch_checkpoint.clone()));
    let ordered_checkpoints = epoch_0_checkpoints
        .into_iter()
        .chain(std::iter::once(end_of_epoch_checkpoint))
        .chain(epoch_1_checkpoints)
        .collect::<Vec<_>>();
    let last_checkpoint = ordered_checkpoints.last().cloned().unwrap();
    assert_eq!(last_checkpoint.epoch(), 1);

    let genesis_checkpoint = ordered_checkpoints.first().cloned().unwrap();
    let store_1 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee_0.committee().to_owned(),
    );
    let store_2 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee_0.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_1).build();
    let network_1 = build_network(|router| router.merge(server));
    let (mut event_loop_1, _handle_1) = builder.build(network_1.clone());
    let (builder, server) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());
    network_1.connect(network_2.local_addr()).await.unwrap();

    {
        let mut store = event_loop_2.store.inner_mut();
        for checkpoint in &ordered_checkpoints {
            store.insert_checkpoint(checkpoint);
        }
    }

    event_loop_1.peer_heights.write().unwrap().peers.insert(
        network_2.peer_id(),
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *genesis_checkpoint.digest(),
            on_same_chain_as_us: true,
            height: last_checkpoint.sequence_number(),
            lowest: 0,
        },
    );
    event_loop_1
        .peer_heights
        .write()
        .unwrap()
        .insert_checkpoint(last_checkpoint.clone().into_inner(), network_2.peer_id());

    assert!(event_loop_1.store.get_committee(1).is_none());
    event_loop_1.maybe_start_checkpoint_summary_sync_task();
    event_loop_1.tasks.join_next().await.unwrap().unwrap();

    assert_eq!(
        event_loop_1
            .store
            .try_get_highest_verified_checkpoint()
            .unwrap()
            .data(),
        last_checkpoint.data()
    );
    assert_eq!(
        event_loop_1.store.get_committee(1).as_deref(),
        Some(committee_1.committee())
    );
}

#[tokio::test]
// Test that a peer's checkpoint from an epoch we have no committee for is
// rejected instead of crashing the sync task, whether it arrives in the
// handshake or is pushed afterwards. Epoch 1 is the next epoch without
// end-of-epoch data in genesis, and epoch 42 is far ahead.
async fn peer_checkpoint_with_unknown_epoch_is_rejected() {
    telemetry_subscribers::init_for_testing();
    for epoch in [1, 42] {
        let (committee, (ordered_checkpoints, _, _, _)) =
            make_committee_and_checkpoints(0, 4, 1, None, empty_contents);
        let genesis_checkpoint = ordered_checkpoints.first().cloned().unwrap();

        let (_, (forged_checkpoints, _, _, _)) = make_committee_and_checkpoints(
            epoch,
            4,
            1,
            Some(genesis_checkpoint.clone()),
            empty_contents,
        );
        let forged_checkpoint = forged_checkpoints.first().cloned().unwrap().into_inner();
        assert_eq!(forged_checkpoint.sequence_number(), 1);

        let (mut event_loop, server, _handle) =
            node_at_genesis(&genesis_checkpoint, &committee, vec![]);

        handshake_from_peer(&server, PeerId([9; 32]), forged_checkpoint.clone()).await;
        sync_and_assert_checkpoint_rejected(&mut event_loop, 1).await;

        push_from_peer(&server, PeerId([10; 32]), forged_checkpoint).await;
        sync_and_assert_checkpoint_rejected(&mut event_loop, 1).await;
    }
}

#[tokio::test]
async fn cached_checkpoint_with_a_digest_other_than_the_pinned_one_is_not_taken() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 2, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let pinned_digest = *ordered_checkpoints[1].digest();
    let other_checkpoint =
        end_of_epoch_checkpoint_with_new_committee(&committee, genesis_checkpoint);
    assert_ne!(*other_checkpoint.digest(), pinned_digest);

    for push in [false, true] {
        let (mut event_loop, server, _handle) =
            node_at_genesis(genesis_checkpoint, &committee, vec![(1, pinned_digest)]);
        // It passes verification, so only the pin keeps it out.
        assert!(
            verify_checkpoint(
                genesis_checkpoint,
                &event_loop.store,
                other_checkpoint.clone()
            )
            .is_ok()
        );

        if push {
            push_from_peer(&server, PeerId([10; 32]), other_checkpoint.clone()).await;
        } else {
            handshake_from_peer(&server, PeerId([9; 32]), other_checkpoint.clone()).await;
        }
        sync_and_assert_checkpoint_not_taken(&mut event_loop, 1).await;
    }
}

#[tokio::test]
async fn requested_checkpoint_with_a_digest_other_than_the_pinned_one_is_not_taken() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 2, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let pinned_digest = *ordered_checkpoints[1].digest();
    let other_checkpoint =
        end_of_epoch_checkpoint_with_new_committee(&committee, genesis_checkpoint);
    let other_digest = *other_checkpoint.digest();
    assert_ne!(other_digest, pinned_digest);

    // Node 2 serves the other summary at sequence number 1.
    let store_2 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    store_2
        .inner_mut()
        .insert_checkpoint(&VerifiedCheckpoint::new_unchecked(other_checkpoint));
    let (_, server_2) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server_2));

    let (mut event_loop, server, _handle) =
        node_at_genesis(genesis_checkpoint, &committee, vec![(1, pinned_digest)]);
    event_loop
        .network
        .connect(network_2.local_addr())
        .await
        .unwrap();
    insert_peer_on_same_chain(&server, network_2.peer_id(), 1);
    run_checkpoint_summary_sync(&mut event_loop).await;

    assert_eq!(
        event_loop
            .store
            .get_highest_verified_checkpoint_seq_number(),
        0
    );
    assert!(event_loop.store.get_committee(1).is_none());
    // State sync caches a summary from a peer before it verifies it.
    assert!(!is_checkpoint_cached(&event_loop, &other_digest));
}

#[tokio::test]
async fn requested_checkpoint_that_fails_verification_marks_its_peer_as_not_on_same_chain() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 1, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    // A summary from epoch 1, which the node has no committee for.
    let (_, (forged_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(1, 4, 1, Some(genesis_checkpoint.clone()), empty_contents);
    let forged_checkpoint = forged_checkpoints[0].clone();
    assert_eq!(forged_checkpoint.sequence_number(), 1);

    let store_2 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    store_2.inner_mut().insert_checkpoint(&forged_checkpoint);
    let (_, server_2) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server_2));

    let (mut event_loop, server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);
    event_loop
        .network
        .connect(network_2.local_addr())
        .await
        .unwrap();
    insert_peer_on_same_chain(&server, network_2.peer_id(), 1);
    run_checkpoint_summary_sync(&mut event_loop).await;

    assert_eq!(
        event_loop
            .store
            .get_highest_verified_checkpoint_seq_number(),
        0
    );
    assert!(!is_checkpoint_cached(
        &event_loop,
        forged_checkpoint.digest()
    ));
    assert!(
        !event_loop.peer_heights.read().unwrap().peers[&network_2.peer_id()].on_same_chain_as_us
    );
}

#[tokio::test]
async fn cached_checkpoint_that_fails_verification_is_requested_from_other_peers_and_its_sender_dropped()
 {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 6, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    // Summaries from epoch 1, which the node has no committee for.
    let (_, (forged_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(1, 4, 5, Some(genesis_checkpoint.clone()), empty_contents);
    let forged_checkpoints: Vec<_> = forged_checkpoints
        .into_iter()
        .map(VerifiedCheckpoint::into_inner)
        .collect();
    for (checkpoint, sequence_number) in forged_checkpoints.iter().zip(1..) {
        assert_eq!(checkpoint.sequence_number(), sequence_number);
    }

    let store_2 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    for checkpoint in &ordered_checkpoints[1..] {
        store_2.inner_mut().insert_checkpoint(checkpoint);
    }
    let (_, server_2) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server_2));

    let (mut event_loop, server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);
    event_loop
        .network
        .connect(network_2.local_addr())
        .await
        .unwrap();
    insert_peer_on_same_chain(&server, network_2.peer_id(), 5);
    let forging_peer = PeerId([10; 32]);
    for checkpoint in &forged_checkpoints {
        push_from_peer(&server, forging_peer, checkpoint.clone()).await;
    }
    for checkpoint in &forged_checkpoints {
        assert!(is_checkpoint_cached(&event_loop, checkpoint.digest()));
    }

    run_checkpoint_summary_sync(&mut event_loop).await;

    assert!(!event_loop.peer_heights.read().unwrap().peers[&forging_peer].on_same_chain_as_us);
    for checkpoint in &forged_checkpoints {
        assert!(!is_checkpoint_cached(&event_loop, checkpoint.digest()));
    }
    assert_eq!(
        event_loop
            .store
            .get_highest_verified_checkpoint_seq_number(),
        5
    );
    for checkpoint in &ordered_checkpoints[1..] {
        assert_eq!(
            event_loop
                .store
                .get_checkpoint_by_sequence_number(checkpoint.sequence_number())
                .unwrap()
                .digest(),
            checkpoint.digest()
        );
    }
}

#[tokio::test]
async fn cached_checkpoint_whose_summary_from_other_peers_also_fails_verification_stops_the_sync() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 1, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    // A summary from epoch 1, which the node has no committee for.
    let (_, (forged_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(1, 4, 1, Some(genesis_checkpoint.clone()), empty_contents);
    let forged_checkpoint = forged_checkpoints[0].clone();
    assert_eq!(forged_checkpoint.sequence_number(), 1);

    let store_2 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    store_2.inner_mut().insert_checkpoint(&forged_checkpoint);
    let (_, server_2) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server_2));

    let (mut event_loop, server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);
    event_loop
        .network
        .connect(network_2.local_addr())
        .await
        .unwrap();
    insert_peer_on_same_chain(&server, network_2.peer_id(), 1);
    let forging_peer = PeerId([10; 32]);
    push_from_peer(
        &server,
        forging_peer,
        forged_checkpoint.clone().into_inner(),
    )
    .await;
    assert!(is_checkpoint_cached(
        &event_loop,
        forged_checkpoint.digest()
    ));

    run_checkpoint_summary_sync(&mut event_loop).await;

    assert_eq!(
        event_loop
            .store
            .get_highest_verified_checkpoint_seq_number(),
        0
    );
    let peer_heights = event_loop.peer_heights.read().unwrap();
    assert!(!peer_heights.peers[&forging_peer].on_same_chain_as_us);
    assert!(!peer_heights.peers[&network_2.peer_id()].on_same_chain_as_us);
}

#[tokio::test]
async fn peer_marked_as_not_on_our_chain_stays_marked_through_handshakes_and_pushes() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    // Any summary with another digest stands in for another chain's genesis.
    let (_, (other_chain, _, _, _)) =
        make_committee_and_checkpoints(1, 4, 1, Some(genesis_checkpoint.clone()), empty_contents);
    let other_genesis_checkpoint = other_chain[0].clone().into_inner();
    assert_ne!(
        other_genesis_checkpoint.digest(),
        genesis_checkpoint.digest()
    );

    let (event_loop, server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);
    let peer_id = PeerId([10; 32]);
    insert_peer_on_same_chain(&server, peer_id, 0);
    server
        .peer_heights
        .write()
        .unwrap()
        .mark_peer_as_not_on_same_chain(peer_id);

    // A handshake with another genesis, then one with ours.
    let handshake = StateSyncHandshake {
        genesis_checkpoint: other_genesis_checkpoint.clone(),
        highest_synced_checkpoint: other_genesis_checkpoint,
        lowest_available_checkpoint: 0,
    };
    server
        .exchange_state_sync_handshake(Request::new(handshake).with_extension(peer_id))
        .await
        .unwrap();
    handshake_from_peer(
        &server,
        peer_id,
        ordered_checkpoints[1].clone().into_inner(),
    )
    .await;
    server
        .push_checkpoint_summary(
            Request::new(ordered_checkpoints[2].clone().into_inner()).with_extension(peer_id),
        )
        .await
        .unwrap();

    assert!(!event_loop.peer_heights.read().unwrap().peers[&peer_id].on_same_chain_as_us);
    for checkpoint in &ordered_checkpoints[1..] {
        assert!(!is_checkpoint_cached(&event_loop, checkpoint.digest()));
    }
}

#[tokio::test]
async fn full_cache_drops_summaries_at_or_below_the_highest_verified_checkpoint_to_store_more() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 5, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let store = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new()
        .store(store)
        .config(StateSyncConfig {
            max_checkpoint_lookahead: NonZeroU64::new(2),
            ..Default::default()
        })
        .build_internal();
    let (event_loop, _handle) = builder.build(build_network(|router| router));

    let peer_id = PeerId([10; 32]);
    for checkpoint in &ordered_checkpoints[1..=2] {
        push_from_peer(&server, peer_id, checkpoint.clone().into_inner()).await;
    }
    // The highest verified checkpoint advances without a summary sync task
    // and before the next tick.
    for checkpoint in &ordered_checkpoints[1..=2] {
        event_loop.store.inner_mut().insert_checkpoint(checkpoint);
    }
    for checkpoint in &ordered_checkpoints[3..=4] {
        push_from_peer(&server, peer_id, checkpoint.clone().into_inner()).await;
    }

    let peer_heights = event_loop.peer_heights.read().unwrap();
    assert_eq!(peer_heights.unprocessed_checkpoints.len(), 2);
    for checkpoint in &ordered_checkpoints[3..=4] {
        assert!(
            peer_heights
                .unprocessed_checkpoints
                .contains_key(&checkpoint.sequence_number())
        );
    }
}

#[tokio::test]
async fn summaries_of_a_peer_are_dropped_when_it_is_marked_or_lost() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 4, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    // Any summary with another digest stands in for another chain's genesis.
    let (_, (other_chain, _, _, _)) =
        make_committee_and_checkpoints(1, 4, 1, Some(genesis_checkpoint.clone()), empty_contents);
    let other_genesis_digest = *other_chain[0].digest();

    let (event_loop, server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);
    let marked_peer = PeerId([10; 32]);
    let peer_on_another_chain = PeerId([11; 32]);
    let lost_peer = PeerId([12; 32]);
    for (peer_id, checkpoint) in [marked_peer, peer_on_another_chain, lost_peer]
        .into_iter()
        .zip(&ordered_checkpoints[1..])
    {
        push_from_peer(&server, peer_id, checkpoint.clone().into_inner()).await;
        assert!(is_checkpoint_cached(&event_loop, checkpoint.digest()));
    }

    {
        let mut peer_heights = event_loop.peer_heights.write().unwrap();
        peer_heights.mark_peer_as_not_on_same_chain(marked_peer);
        assert!(!peer_heights.insert_peer_info(
            peer_on_another_chain,
            PeerStateSyncInfo {
                genesis_checkpoint_digest: other_genesis_digest,
                on_same_chain_as_us: false,
                height: 0,
                lowest: 0,
            },
        ));
        peer_heights.remove_peer(lost_peer);
    }

    for checkpoint in &ordered_checkpoints[1..] {
        assert!(!is_checkpoint_cached(&event_loop, checkpoint.digest()));
    }
}

#[tokio::test]
async fn tick_drops_cached_summaries_at_or_below_the_highest_verified_checkpoint() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];

    let (mut event_loop, server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);
    let peer_id = PeerId([10; 32]);
    for checkpoint in &ordered_checkpoints[1..] {
        push_from_peer(&server, peer_id, checkpoint.clone().into_inner()).await;
    }
    // The highest verified checkpoint advances without a summary sync task,
    // as it does from consensus or the checkpoint archive.
    event_loop
        .store
        .inner_mut()
        .insert_checkpoint(&ordered_checkpoints[1]);
    event_loop
        .peer_heights
        .write()
        .unwrap()
        .peers
        .remove(&peer_id);

    event_loop.handle_tick(std::time::Instant::now());

    assert!(!is_checkpoint_cached(
        &event_loop,
        ordered_checkpoints[1].digest()
    ));
    assert!(is_checkpoint_cached(
        &event_loop,
        ordered_checkpoints[2].digest()
    ));
}

#[test]
#[should_panic(expected = "max-checkpoint-summary-size")]
fn summary_size_limit_below_the_minimum_is_rejected() {
    let config = StateSyncConfig {
        max_checkpoint_summary_size: Some(MIN_CHECKPOINT_SUMMARY_SIZE - 1),
        ..Default::default()
    };
    Builder::new()
        .store(SharedInMemoryStore::default())
        .config(config)
        .build_internal();
}

#[tokio::test]
async fn pinned_checkpoint_is_requested_when_another_one_is_cached() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 4, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let pinned_digest = *ordered_checkpoints[2].digest();
    let other_checkpoint =
        end_of_epoch_checkpoint_with_new_committee(&committee, &ordered_checkpoints[1]);
    let other_digest = *other_checkpoint.digest();
    assert_eq!(other_checkpoint.sequence_number(), 2);
    assert_ne!(other_digest, pinned_digest);

    // Node 2 has every checkpoint and serves them.
    let store_2 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    for checkpoint in &ordered_checkpoints[1..] {
        store_2.inner_mut().insert_checkpoint(checkpoint);
    }
    let (_, server_2) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server_2));

    let (mut event_loop, server, _handle) =
        node_at_genesis(genesis_checkpoint, &committee, vec![(2, pinned_digest)]);
    assert!(
        verify_checkpoint(
            &ordered_checkpoints[1],
            &event_loop.store,
            other_checkpoint.clone()
        )
        .is_ok()
    );
    event_loop
        .network
        .connect(network_2.local_addr())
        .await
        .unwrap();
    handshake_from_peer(
        &server,
        network_2.peer_id(),
        ordered_checkpoints[3].clone().into_inner(),
    )
    .await;
    push_from_peer(&server, PeerId([10; 32]), other_checkpoint).await;
    assert_eq!(cached_checkpoint_digest(&event_loop, 2), Some(other_digest));

    run_checkpoint_summary_sync(&mut event_loop).await;
    assert_eq!(
        event_loop
            .store
            .get_highest_verified_checkpoint_seq_number(),
        3
    );
    assert_eq!(
        *event_loop
            .store
            .get_checkpoint_by_sequence_number(2)
            .unwrap()
            .digest(),
        pinned_digest
    );
    assert!(!is_checkpoint_cached(&event_loop, &other_digest));
}

#[tokio::test]
async fn cached_checkpoint_with_the_pinned_digest_is_taken_without_verifying_signatures() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 2, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let pinned_digest = *ordered_checkpoints[1].digest();

    // The same summary, signed by a committee the node does not know.
    let (_, (unverifiable_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 1, Some(genesis_checkpoint.clone()), empty_contents);
    let unverifiable_checkpoint = unverifiable_checkpoints[0].clone().into_inner();
    assert_eq!(*unverifiable_checkpoint.digest(), pinned_digest);
    assert!(
        unverifiable_checkpoint
            .verify_authority_signatures(committee.committee())
            .is_err()
    );

    let (mut event_loop, server, _handle) =
        node_at_genesis(genesis_checkpoint, &committee, vec![(1, pinned_digest)]);

    push_from_peer(&server, PeerId([10; 32]), unverifiable_checkpoint).await;
    run_checkpoint_summary_sync(&mut event_loop).await;

    let highest = event_loop.store.get_highest_verified_checkpoint();
    assert_eq!(highest.sequence_number(), 1);
    assert_eq!(*highest.digest(), pinned_digest);
}

#[tokio::test]
async fn cached_pinned_checkpoint_is_kept_and_taken_when_another_one_is_pushed_after_it() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 2, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let pinned_checkpoint = ordered_checkpoints[1].clone().into_inner();
    let pinned_digest = *pinned_checkpoint.digest();
    let other_checkpoint =
        end_of_epoch_checkpoint_with_new_committee(&committee, genesis_checkpoint);
    let other_digest = *other_checkpoint.digest();
    assert_ne!(other_digest, pinned_digest);

    let (mut event_loop, server, _handle) =
        node_at_genesis(genesis_checkpoint, &committee, vec![(1, pinned_digest)]);

    push_from_peer(&server, PeerId([9; 32]), pinned_checkpoint).await;
    push_from_peer(&server, PeerId([10; 32]), other_checkpoint).await;
    assert_eq!(
        cached_checkpoint_digest(&event_loop, 1),
        Some(pinned_digest)
    );
    assert!(!is_checkpoint_cached(&event_loop, &other_digest));
    run_checkpoint_summary_sync(&mut event_loop).await;

    let highest = event_loop.store.get_highest_verified_checkpoint();
    assert_eq!(highest.sequence_number(), 1);
    assert_eq!(*highest.digest(), pinned_digest);
}

#[tokio::test]
async fn cached_checkpoint_with_the_pinned_digest_at_another_sequence_number_is_not_taken() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let checkpoint_2 = ordered_checkpoints[2].clone().into_inner();
    let checkpoint_2_digest = *checkpoint_2.digest();

    let (mut event_loop, server, _handle) = node_at_genesis(
        genesis_checkpoint,
        &committee,
        vec![(1, checkpoint_2_digest)],
    );

    push_from_peer(&server, PeerId([10; 32]), checkpoint_2).await;
    run_checkpoint_summary_sync(&mut event_loop).await;

    assert_eq!(
        event_loop
            .store
            .get_highest_verified_checkpoint_seq_number(),
        0
    );
    // State sync did not read it for sequence number 1.
    assert!(is_checkpoint_cached(&event_loop, &checkpoint_2_digest));
}

#[test]
fn pinned_checkpoint_digest_returns_the_digest_pinned_at_the_sequence_number() {
    let pinned_checkpoints = [
        (2, CheckpointDigest::new([2; 32])),
        (5, CheckpointDigest::new([5; 32])),
        (9, CheckpointDigest::new([9; 32])),
    ];
    for (sequence_number, digest) in pinned_checkpoints {
        assert_eq!(
            pinned_checkpoint_digest(&pinned_checkpoints, sequence_number),
            Some(digest)
        );
    }
    for sequence_number in [0, 3, 10] {
        assert_eq!(
            pinned_checkpoint_digest(&pinned_checkpoints, sequence_number),
            None
        );
    }
}

#[tokio::test]
async fn requested_checkpoint_with_another_sequence_number_is_not_taken() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let checkpoint_2 = ordered_checkpoints[2].clone().into_inner();

    // Node 2 answers the request for checkpoint 1 with checkpoint 2.
    let server_2 = StateSyncServer::new(PeerWithOneSummary(checkpoint_2.clone()));
    let network_2 = build_network(|router| router.add_rpc_service(server_2));

    let (mut event_loop, server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);
    event_loop
        .network
        .connect(network_2.local_addr())
        .await
        .unwrap();
    insert_peer_on_same_chain(&server, network_2.peer_id(), 1);
    run_checkpoint_summary_sync(&mut event_loop).await;

    assert_eq!(
        event_loop
            .store
            .get_highest_verified_checkpoint_seq_number(),
        0
    );
    assert!(!is_checkpoint_cached(&event_loop, checkpoint_2.digest()));
}

#[tokio::test]
async fn get_or_fetch_checkpoint_summary_caches_a_summary_from_a_peer_and_returns_the_peer() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 2, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let checkpoint_1 = &ordered_checkpoints[1];

    let store_2 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    store_2.inner_mut().insert_checkpoint(checkpoint_1);
    let (mut data, sig) = checkpoint_1.clone().into_inner().into_data_and_sig();
    data.sequence_number = 2;
    data.version_specific_data = vec![0; StateSyncConfig::default().max_checkpoint_summary_size()];
    let oversized = CertifiedCheckpointSummary::new_from_data_and_sig(data, sig);
    store_2
        .inner_mut()
        .insert_checkpoint(&VerifiedCheckpoint::new_unchecked(oversized.clone()));
    let (_, server_2) = Builder::new().store(store_2).build();
    let network_2 = build_network(|router| router.merge(server_2));

    let (event_loop, server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);
    event_loop
        .network
        .connect(network_2.local_addr())
        .await
        .unwrap();
    insert_peer_on_same_chain(&server, network_2.peer_id(), 2);

    let peers = PeerBalancer::new(
        &event_loop.network,
        event_loop.peer_heights.clone(),
        PeerCheckpointRequestType::Summary,
    )
    .with_checkpoint(1);
    let (checkpoint, peer_id) = get_or_fetch_checkpoint_summary(
        &event_loop.peer_heights,
        peers,
        1,
        None,
        event_loop.config.timeout(),
    )
    .await
    .unwrap();

    assert_eq!(checkpoint.digest(), checkpoint_1.digest());
    assert_eq!(peer_id, network_2.peer_id());
    assert!(is_checkpoint_cached(&event_loop, checkpoint_1.digest()));

    // A summary larger than the size limit is neither returned nor cached.
    let peers = PeerBalancer::new(
        &event_loop.network,
        event_loop.peer_heights.clone(),
        PeerCheckpointRequestType::Summary,
    )
    .with_checkpoint(2);
    assert!(
        get_or_fetch_checkpoint_summary(
            &event_loop.peer_heights,
            peers,
            2,
            None,
            event_loop.config.timeout(),
        )
        .await
        .is_none()
    );
    assert!(!is_checkpoint_cached(&event_loop, oversized.digest()));
}

#[tokio::test]
async fn verify_checkpoint_summary_returns_an_error_for_a_digest_other_than_the_pinned_one() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 2, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let pinned_digest = *ordered_checkpoints[1].digest();
    let other_checkpoint =
        end_of_epoch_checkpoint_with_new_committee(&committee, genesis_checkpoint);
    assert_ne!(*other_checkpoint.digest(), pinned_digest);

    let (event_loop, _server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);
    // It passes verification, so only the pin makes the error.
    assert!(
        verify_checkpoint(
            genesis_checkpoint,
            &event_loop.store,
            other_checkpoint.clone()
        )
        .is_ok()
    );

    let result = verify_checkpoint_summary(
        genesis_checkpoint,
        &event_loop.store,
        &event_loop.peer_heights,
        &[(1, pinned_digest)],
        other_checkpoint,
        PeerId([9; 32]),
    );
    assert!(result.is_err());
}

#[tokio::test]
async fn archive_checkpoint_with_a_digest_other_than_the_pinned_one_is_not_taken() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 2, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let pinned_digest = *ordered_checkpoints[1].digest();
    let other_checkpoint =
        end_of_epoch_checkpoint_with_new_committee(&committee, genesis_checkpoint);
    assert_ne!(*other_checkpoint.digest(), pinned_digest);

    let store = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let unpinned_worker = StateSyncWorker {
        store: store.clone(),
        pinned_checkpoints: vec![],
    };
    let pinned_worker = StateSyncWorker {
        store,
        pinned_checkpoints: vec![(1, pinned_digest)],
    };
    // It passes verification, so only the pin makes the error.
    assert!(
        unpinned_worker
            .process_checkpoint(archive_checkpoint_data(other_checkpoint.clone()))
            .await
            .is_ok()
    );
    assert!(
        pinned_worker
            .process_checkpoint(archive_checkpoint_data(other_checkpoint))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn archive_checkpoint_with_the_pinned_digest_is_taken_without_verifying_signatures() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 2, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let pinned_digest = *ordered_checkpoints[1].digest();

    // The same summary, signed by a committee the node does not know.
    let (_, (unverifiable_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 1, Some(genesis_checkpoint.clone()), empty_contents);
    let unverifiable_checkpoint = unverifiable_checkpoints[0].clone().into_inner();
    assert_eq!(*unverifiable_checkpoint.digest(), pinned_digest);

    let store = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let unpinned_worker = StateSyncWorker {
        store: store.clone(),
        pinned_checkpoints: vec![],
    };
    let pinned_worker = StateSyncWorker {
        store: store.clone(),
        pinned_checkpoints: vec![(1, pinned_digest)],
    };
    assert!(
        unpinned_worker
            .process_checkpoint(archive_checkpoint_data(unverifiable_checkpoint.clone()))
            .await
            .is_err()
    );
    let message = pinned_worker
        .process_checkpoint(archive_checkpoint_data(unverifiable_checkpoint))
        .await
        .unwrap();

    let reducer = StateSyncReducer {
        store: store.clone(),
        metrics: Metrics::disabled(),
        max_checkpoints_ahead_of_execution: u64::MAX,
    };
    reducer.commit(&[message]).await.unwrap();
    assert_eq!(store.get_highest_synced_checkpoint_seq_number(), 1);
    assert_eq!(
        *store.get_checkpoint_by_sequence_number(1).unwrap().digest(),
        pinned_digest
    );
}

/// Returns `summary` with empty contents, as the archive serves it.
fn archive_checkpoint_data(summary: CertifiedCheckpointSummary) -> Arc<CheckpointData> {
    Arc::new(CheckpointData {
        checkpoint_summary: summary,
        checkpoint_contents: empty_contents().into_checkpoint_contents(),
        transactions: vec![],
    })
}

/// Starts node 1 at genesis with `pinned_checkpoints` and a checkpoint archive
/// that holds `archive_summaries`, which start at genesis. Starts node 2 with
/// all of `ordered_checkpoints`, but with the contents only from the first
/// checkpoint after the archive on, so that node 1 needs the archive for the
/// ones before it. Returns the store of node 1 and what keeps both nodes
/// running.
async fn start_sync_from_checkpoint_archive(
    committee: &CommitteeFixture,
    ordered_checkpoints: &[VerifiedCheckpoint],
    archive_summaries: &[CertifiedCheckpointSummary],
    pinned_checkpoints: Vec<(CheckpointSequenceNumber, CheckpointDigest)>,
) -> anyhow::Result<(SharedInMemoryStore, impl Sized)> {
    let genesis_checkpoint = &ordered_checkpoints[0];
    let last_sequence_number = ordered_checkpoints.last().unwrap().sequence_number();
    let oldest_checkpoint_to_keep = archive_summaries.len() as u64;

    // Create one archive file with `archive_summaries`
    let temp_dir = iota_common::tempdir();
    let mut chk_buf: Vec<u8> = Vec::new();
    chk_buf.extend_from_slice(&CHECKPOINT_FILE_MAGIC.to_be_bytes());
    chk_buf.push(StorageFormat::Blob as u8);
    chk_buf.push(FileCompression::None as u8);
    for summary in archive_summaries {
        let checkpoint_data = archive_checkpoint_data(summary.clone());
        Blob::encode(checkpoint_data.as_ref(), BlobEncoding::Bcs)?.write(&mut chk_buf)?;
    }
    let file_metadata = create_file_metadata_from_bytes(
        Bytes::from(chk_buf.clone()),
        0..oldest_checkpoint_to_keep,
    )?;
    std::fs::write(temp_dir.path().join("0.chk"), &chk_buf)?;
    let mut manifest = Manifest::new(0);
    manifest.update(oldest_checkpoint_to_keep, file_metadata);
    std::fs::write(
        temp_dir.path().join("MANIFEST"),
        &finalize_manifest(manifest)?[..],
    )?;
    let checkpoint_archive_config = CheckpointArchiveConfig {
        download_concurrency: NonZeroUsize::new(1).unwrap(),
        verify_concurrency: NonZeroUsize::new(2).unwrap(),
        url: format!("file://{}", temp_dir.path().display()),
    };

    let store_1 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (builder, state_sync_router) = Builder::new()
        .store(store_1.clone())
        .config(StateSyncConfig {
            pinned_checkpoints,
            // Shorten the retry delay so pruned-checkpoint tasks quickly discover
            // that the archive has already advanced highest_synced past them.
            wait_interval_when_no_peer_to_sync_content_ms: Some(10),
            // Keep sync unbounded: this store does not execute checkpoints.
            max_checkpoints_ahead_of_execution: NonZeroU64::new(1_000_000),
            ..StateSyncConfig::randomized_for_testing()
        })
        .checkpoint_archive_config(Some(checkpoint_archive_config))
        .build();
    let network_1 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());

    let store_2 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (builder, state_sync_router) = Builder::new()
        .store(store_2)
        .config(StateSyncConfig::randomized_for_testing())
        .build();
    let network_2 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_2, handle_2) = builder.build(network_2.clone());
    network_1.connect(network_2.local_addr()).await.unwrap();

    // Node 2 has all the data at first, and then prunes the contents of the
    // checkpoints that the archive holds
    {
        let mut store = event_loop_2.store.inner_mut();
        for checkpoint in ordered_checkpoints {
            store.insert_checkpoint(checkpoint);
            store.insert_checkpoint_contents(checkpoint, empty_contents());
            store.update_highest_synced_checkpoint(checkpoint);
        }
        for checkpoint in &ordered_checkpoints[..archive_summaries.len()] {
            store.delete_checkpoint_content_test_only(checkpoint.sequence_number)?;
        }
        assert_eq!(
            store.get_lowest_available_checkpoint(),
            oldest_checkpoint_to_keep
        );
        assert_eq!(
            store
                .get_highest_synced_checkpoint()
                .unwrap()
                .sequence_number,
            last_sequence_number
        );
        assert_eq!(
            store
                .get_highest_verified_checkpoint()
                .unwrap()
                .sequence_number,
            last_sequence_number
        );
    }

    // Node 1 knows that Node 2 has the data from `oldest_checkpoint_to_keep` on
    event_loop_1.peer_heights.write().unwrap().peers.insert(
        network_2.peer_id(),
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *genesis_checkpoint.digest(),
            on_same_chain_as_us: true,
            height: last_sequence_number,
            lowest: oldest_checkpoint_to_keep,
        },
    );

    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());

    Ok((
        store_1,
        (temp_dir, network_1, network_2, handle_1, handle_2),
    ))
}

/// A peer that answers every request for a checkpoint summary with the same
/// summary.
struct PeerWithOneSummary(CertifiedCheckpointSummary);

#[anemo::async_trait]
impl StateSync for PeerWithOneSummary {
    async fn push_checkpoint_summary(
        &self,
        _request: Request<CertifiedCheckpointSummary>,
    ) -> Result<Response<()>, Status> {
        Err(Status::internal("not used"))
    }

    async fn get_checkpoint_summary(
        &self,
        _request: Request<GetCheckpointSummaryRequest>,
    ) -> Result<Response<Option<CertifiedCheckpointSummary>>, Status> {
        Ok(Response::new(Some(self.0.clone())))
    }

    async fn get_checkpoint_availability(
        &self,
        _request: Request<()>,
    ) -> Result<Response<GetCheckpointAvailabilityResponse>, Status> {
        Err(Status::internal("not used"))
    }

    async fn get_checkpoint_contents(
        &self,
        _request: Request<CheckpointContentsDigest>,
    ) -> Result<Response<Option<FullCheckpointContents>>, Status> {
        Err(Status::internal("not used"))
    }

    async fn exchange_state_sync_handshake(
        &self,
        _request: Request<StateSyncHandshake>,
    ) -> Result<Response<StateSyncHandshake>, Status> {
        Err(Status::internal("not used"))
    }
}

/// Returns a summary that follows `previous_checkpoint`, is signed by
/// `committee`, and ends the epoch with a newly generated committee.
fn end_of_epoch_checkpoint_with_new_committee(
    committee: &CommitteeFixture,
    previous_checkpoint: &VerifiedCheckpoint,
) -> CertifiedCheckpointSummary {
    let next_committee = CommitteeFixture::generate(
        rand::rand_core::UnwrapErr(rand::rngs::SysRng),
        committee.committee().epoch + 1,
        4,
    );
    let (_, _, checkpoint) = committee.make_end_of_epoch_checkpoint(
        previous_checkpoint.clone(),
        Some(EndOfEpochData {
            next_epoch_committee: next_committee.committee().committee_members(),
            next_epoch_protocol_version: 1,
            epoch_commitments: vec![],
            epoch_supply_change: 0,
        }),
    );
    checkpoint.into_inner()
}

/// Builds a node at `genesis_checkpoint` with `pinned_checkpoints`, without
/// starting its event loop.
fn node_at_genesis(
    genesis_checkpoint: &VerifiedCheckpoint,
    committee: &CommitteeFixture,
    pinned_checkpoints: Vec<(CheckpointSequenceNumber, CheckpointDigest)>,
) -> (
    StateSyncEventLoop<SharedInMemoryStore>,
    Server<SharedInMemoryStore>,
    Handle,
) {
    let store = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let config = StateSyncConfig {
        pinned_checkpoints,
        ..Default::default()
    };
    let (builder, server) = Builder::new().store(store).config(config).build_internal();
    let (event_loop, handle) = builder.build(build_network(|router| router));
    (event_loop, server, handle)
}

/// Has a peer on the node's chain report `checkpoint` as its highest synced
/// checkpoint in the handshake.
async fn handshake_from_peer(
    server: &Server<SharedInMemoryStore>,
    peer_id: PeerId,
    checkpoint: CertifiedCheckpointSummary,
) {
    let handshake = StateSyncHandshake {
        genesis_checkpoint: server.genesis_checkpoint.as_ref().clone().into_inner(),
        highest_synced_checkpoint: checkpoint,
        lowest_available_checkpoint: 0,
    };
    server
        .exchange_state_sync_handshake(Request::new(handshake).with_extension(peer_id))
        .await
        .unwrap();
}

/// Records `peer_id` as a peer on the node's chain at `height`.
fn insert_peer_on_same_chain(
    server: &Server<SharedInMemoryStore>,
    peer_id: PeerId,
    height: CheckpointSequenceNumber,
) {
    server.peer_heights.write().unwrap().peers.insert(
        peer_id,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *server.genesis_checkpoint.digest(),
            on_same_chain_as_us: true,
            height,
            lowest: 0,
        },
    );
}

/// Has `peer_id` push `checkpoint`, first recording it as a peer on the
/// node's chain if the node does not know it yet.
async fn push_from_peer(
    server: &Server<SharedInMemoryStore>,
    peer_id: PeerId,
    checkpoint: CertifiedCheckpointSummary,
) {
    if !server
        .peer_heights
        .read()
        .unwrap()
        .peers
        .contains_key(&peer_id)
    {
        insert_peer_on_same_chain(server, peer_id, 0);
    }
    server
        .push_checkpoint_summary(Request::new(checkpoint).with_extension(peer_id))
        .await
        .unwrap();
}

/// Runs one checkpoint summary sync task to completion.
async fn run_checkpoint_summary_sync(event_loop: &mut StateSyncEventLoop<SharedInMemoryStore>) {
    event_loop.maybe_start_checkpoint_summary_sync_task();
    event_loop.tasks.join_next().await.unwrap().unwrap();
    event_loop.sync_checkpoint_summaries_task = None;
}

/// Runs one checkpoint summary sync with a peer's summary for checkpoint
/// `sequence_number` cached, and asserts that state sync does not take the
/// summary.
async fn sync_and_assert_checkpoint_not_taken(
    event_loop: &mut StateSyncEventLoop<SharedInMemoryStore>,
    sequence_number: CheckpointSequenceNumber,
) {
    let cached_checkpoint = event_loop
        .peer_heights
        .read()
        .unwrap()
        .get_checkpoint_by_sequence_number(sequence_number)
        .map(|(checkpoint, _sender)| checkpoint.clone())
        .unwrap();

    run_checkpoint_summary_sync(event_loop).await;

    // An end-of-epoch summary that is not taken must not install its next
    // committee.
    assert!(
        event_loop
            .store
            .get_committee(cached_checkpoint.epoch() + 1)
            .is_none()
    );
    assert_eq!(
        event_loop
            .store
            .get_highest_verified_checkpoint_seq_number(),
        sequence_number - 1
    );
    assert!(
        event_loop
            .store
            .get_checkpoint_by_digest(cached_checkpoint.digest())
            .is_none()
    );
}

/// Like `sync_and_assert_checkpoint_not_taken`, and also asserts that state
/// sync drops the summary from the cache.
async fn sync_and_assert_checkpoint_rejected(
    event_loop: &mut StateSyncEventLoop<SharedInMemoryStore>,
    sequence_number: CheckpointSequenceNumber,
) {
    sync_and_assert_checkpoint_not_taken(event_loop, sequence_number).await;
    assert_eq!(cached_checkpoint_digest(event_loop, sequence_number), None);
}

/// Returns the digest of the summary that the node's cache gives for
/// `sequence_number`.
fn cached_checkpoint_digest(
    event_loop: &StateSyncEventLoop<SharedInMemoryStore>,
    sequence_number: CheckpointSequenceNumber,
) -> Option<CheckpointDigest> {
    event_loop
        .peer_heights
        .read()
        .unwrap()
        .get_checkpoint_by_sequence_number(sequence_number)
        .map(|(checkpoint, _sender)| *checkpoint.digest())
}

fn is_checkpoint_cached(
    event_loop: &StateSyncEventLoop<SharedInMemoryStore>,
    digest: &CheckpointDigest,
) -> bool {
    event_loop
        .peer_heights
        .read()
        .unwrap()
        .unprocessed_checkpoints
        .values()
        .any(|(checkpoint, _sender)| checkpoint.digest() == digest)
}

/// Waits for a store to reach the given verified and synced watermarks,
/// panicking with both watermarks if it does not get there in time.
async fn wait_for_watermarks(
    store: &SharedInMemoryStore,
    verified: CheckpointSequenceNumber,
    synced: CheckpointSequenceNumber,
) {
    let reached = timeout(Duration::from_secs(10), async {
        while store.get_highest_verified_checkpoint_seq_number() != verified
            || store.get_highest_synced_checkpoint_seq_number() != synced
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        reached.is_ok(),
        "expected to reach verified {verified} and synced {synced}, got verified {} and synced {}",
        store.get_highest_verified_checkpoint_seq_number(),
        store.get_highest_synced_checkpoint_seq_number(),
    );
}

/// Runs node 2 with a bound of 2 above execution, its execution held at
/// genesis, against a peer holding an epoch that ends past the bound.
/// `sync_to_epoch_end` is what the node sets for its current epoch: whether
/// it is in the committee with the flag on. Returns node 2's store once node 1 has offered every
/// checkpoint, the sequence number of the checkpoint that ends the epoch, and the
/// networks and handles that keep both nodes running.
async fn sync_with_epoch_end_past_the_bound(
    sync_to_epoch_end: bool,
) -> (SharedInMemoryStore, CheckpointSequenceNumber, impl Sized) {
    telemetry_subscribers::init_for_testing();
    let (committee, (mut ordered_checkpoints, mut contents, _, _)) =
        make_committee_and_checkpoints(0, 4, 6, None, random_contents);
    let (_, _, end_of_epoch) = committee.make_end_of_epoch_checkpoint(
        ordered_checkpoints.last().cloned().unwrap(),
        Some(EndOfEpochData {
            next_epoch_committee: committee.committee().committee_members(),
            next_epoch_protocol_version: 1,
            epoch_commitments: vec![],
            epoch_supply_change: 0,
        }),
    );
    let end_of_epoch_seq = end_of_epoch.sequence_number();
    ordered_checkpoints.push(end_of_epoch);
    contents.push(empty_contents());
    let genesis_checkpoint = ordered_checkpoints.first().cloned().unwrap();
    let genesis_contents = contents.first().cloned().unwrap();

    // Node 1 has every checkpoint and serves node 2.
    let store_1 = store_with_genesis_state(
        genesis_checkpoint.clone(),
        genesis_contents.clone(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new().store(store_1).build();
    let network_1 = build_network(|router| router.merge(server));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());
    let store_1 = event_loop_1.store.clone();

    // Node 2's execution stays at genesis, as when a validator waits for
    // checkpoints its own consensus can no longer build.
    let store_2 = store_with_genesis_state(
        genesis_checkpoint,
        genesis_contents,
        committee.committee().to_owned(),
    );
    store_2.inner_mut().set_highest_executed_checkpoint(0);
    let (builder, server) = Builder::new()
        .store(store_2)
        .config(StateSyncConfig {
            max_checkpoints_ahead_of_execution: NonZeroU64::new(2),
            interval_period_ms: Some(50),
            ..Default::default()
        })
        .sync_summaries_to_epoch_end(Arc::new(AtomicBool::new(sync_to_epoch_end)))
        .build();
    let network_2 = build_network(|router| router.merge(server));
    let (event_loop_2, handle_2) = builder.build(network_2.clone());
    let store_2 = event_loop_2.store.clone();

    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());
    network_1.connect(network_2.local_addr()).await.unwrap();

    for (checkpoint, contents) in ordered_checkpoints
        .iter()
        .zip(contents.iter())
        .skip(1)
        .map(|(checkpoint, contents)| (checkpoint.clone(), contents.clone()))
    {
        store_1
            .try_insert_checkpoint_contents(&checkpoint, contents)
            .unwrap();
        store_1.insert_certified_checkpoint(&checkpoint);
        handle_1.send_checkpoint(checkpoint).await;
    }

    (
        store_2,
        end_of_epoch_seq,
        (network_1, network_2, handle_1, handle_2),
    )
}

#[tokio::test]
async fn summary_sync_reaches_epoch_end_past_the_bound_when_enabled() {
    let (store_2, end_of_epoch_seq, _nodes) = sync_with_epoch_end_past_the_bound(true).await;
    // Summaries reach the end of the epoch past the bound; contents stay
    // within it.
    wait_for_watermarks(&store_2, end_of_epoch_seq, 2).await;
}

#[tokio::test]
async fn summary_sync_stops_at_the_bound_when_not_enabled() {
    let (store_2, _, _nodes) = sync_with_epoch_end_past_the_bound(false).await;
    wait_for_watermarks(&store_2, 2, 2).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(store_2.get_highest_verified_checkpoint_seq_number(), 2);
}

#[test]
fn test_summary_sync_target() {
    use crate::state_sync::{checkpoint_sync_target, summary_sync_target};

    // Without a pending epoch end it is the bound above execution.
    assert_eq!(
        summary_sync_target(1_000, Some(10), 110, 100, false),
        checkpoint_sync_target(1_000, Some(10), 100)
    );

    // With a pending epoch end the bound counts from the highest verified
    // summary, so summary sync keeps going while execution stands still.
    assert_eq!(summary_sync_target(1_000, Some(10), 110, 100, true), 210);
    assert_eq!(summary_sync_target(150, Some(10), 110, 100, true), 150);

    // It never falls below the bound above execution.
    assert_eq!(summary_sync_target(1_000, Some(10), 5, 100, true), 110);

    // It never runs past the end of the sequence space.
    assert_eq!(summary_sync_target(30, Some(10), u64::MAX, 100, true), 30);
}

#[test]
fn test_checkpoint_sync_target() {
    use crate::state_sync::checkpoint_sync_target;

    // Within the bound: sync all the way up to what is available.
    assert_eq!(checkpoint_sync_target(30, Some(10), 100), 30);
    assert_eq!(checkpoint_sync_target(30, Some(0), 30), 30);

    // Past the bound: hold the target at the bound above execution.
    assert_eq!(checkpoint_sync_target(1_000, Some(10), 100), 110);
    assert_eq!(checkpoint_sync_target(1_000, Some(0), 1), 1);

    // Nothing executed yet, not even genesis: the bound counts from 0, and
    // still never targets more than is available.
    assert_eq!(checkpoint_sync_target(1_000, None, 100), 100);
    assert_eq!(checkpoint_sync_target(30, None, 100), 30);

    // The bound must not run past the end of the sequence space.
    assert_eq!(checkpoint_sync_target(30, Some(u64::MAX), 100), 30);
}

#[tokio::test]
async fn peer_marked_during_a_summary_sync_gets_no_more_requests_from_our_node() {
    use crate::state_sync::sync_one_checkpoint_contents;

    let mut node = node_with_a_marked_peer().await;
    let height = node.height;

    // The summary sync that marked the forging peer asked only the honest
    // peer from then on, though it started with both. The node then queries
    // its peers for their latest checkpoint.
    node.event_loop.handle_tick(std::time::Instant::now());
    node.event_loop.tasks.join_next().await.unwrap().unwrap();
    // It notifies its peers of a newer checkpoint.
    node.event_loop
        .handle_message(StateSyncMessage::SyncedCheckpoint(Box::new(
            node.honest_checkpoints[height + 1].clone(),
        )));
    node.event_loop.tasks.join_next().await.unwrap().unwrap();
    // It syncs the contents of its checkpoints.
    for checkpoint in &node.honest_checkpoints[1..=height] {
        let synced = sync_one_checkpoint_contents(
            node.event_loop.network.clone(),
            node.event_loop.store.clone(),
            node.event_loop.peer_heights.clone(),
            node.event_loop.config.timeout(),
            checkpoint.clone(),
        )
        .await;
        assert!(synced.is_ok());
    }

    let forging = &node.forging_peer_requests;
    let honest = &node.honest_peer_requests;
    for (rpc, forging_peer_count, honest_peer_count) in [
        (
            "get_checkpoint_summary",
            &forging.get_checkpoint_summary,
            &honest.get_checkpoint_summary,
        ),
        (
            "get_checkpoint_availability",
            &forging.get_checkpoint_availability,
            &honest.get_checkpoint_availability,
        ),
        (
            "push_checkpoint_summary",
            &forging.push_checkpoint_summary,
            &honest.push_checkpoint_summary,
        ),
        (
            "get_checkpoint_contents",
            &forging.get_checkpoint_contents,
            &honest.get_checkpoint_contents,
        ),
    ] {
        assert_eq!(forging_peer_count.load(Ordering::SeqCst), 0, "{rpc}");
        // The honest peer got each request, so the counts see them.
        assert!(honest_peer_count.load(Ordering::SeqCst) > 0, "{rpc}");
    }
}

#[tokio::test]
async fn requests_and_handshake_responses_from_a_marked_peer_store_nothing() {
    use anemo::types::PeerEvent;

    let mut node = node_with_a_marked_peer().await;
    let height = node.height;
    let node_id = node.event_loop.network.peer_id();
    let forging_peer_id = node.forging_peer.peer_id();
    // It is above the node's highest verified checkpoint, so the node stores
    // it from a peer on its chain. It is also the forging peer's highest
    // synced checkpoint.
    let forged_checkpoint = node.forged_checkpoints[height + 1].clone().into_inner();

    push_over_network(&node.forging_peer, node_id, forged_checkpoint.clone()).await;
    assert_eq!(
        node.event_loop.peer_heights.read().unwrap().peers[&forging_peer_id].height,
        height as u64
    );
    handshake_over_network(
        &node.forging_peer,
        node_id,
        &node.honest_checkpoints[0],
        forged_checkpoint.clone(),
    )
    .await;
    // The node sends its own handshake when it handles the forging peer's
    // NewPeer event, and gets the forged summary back in the response.
    loop {
        let event = next_peer_event(&mut node.peer_events).await;
        if matches!(event, Ok(PeerEvent::NewPeer(peer_id)) if peer_id == forging_peer_id) {
            node.event_loop.handle_peer_event(event);
            break;
        }
    }
    node.event_loop.tasks.join_next().await.unwrap().unwrap();
    assert_eq!(
        node.forging_peer_requests
            .exchange_state_sync_handshake
            .load(Ordering::SeqCst),
        1
    );

    // None of them clears the mark, stores the summary or kicks the event
    // loop, and the height the forging peer claims now starts no summary
    // sync.
    assert!(
        !node
            .event_loop
            .peer_heights
            .read()
            .unwrap()
            .is_on_same_chain(&forging_peer_id)
    );
    assert!(!is_checkpoint_cached(
        &node.event_loop,
        forged_checkpoint.digest()
    ));
    assert!(node.event_loop.mailbox.try_recv().is_err());
    node.event_loop.maybe_start_checkpoint_summary_sync_task();
    assert!(node.event_loop.sync_checkpoint_summaries_task.is_none());

    // The same height from the honest peer is stored and starts summary sync.
    let honest_checkpoint = node.honest_checkpoints[height + 1].clone().into_inner();
    push_over_network(&node.honest_peer, node_id, honest_checkpoint.clone()).await;
    assert!(is_checkpoint_cached(
        &node.event_loop,
        honest_checkpoint.digest()
    ));
    assert!(node.event_loop.mailbox.try_recv().is_ok());
    node.event_loop.maybe_start_checkpoint_summary_sync_task();
    assert!(node.event_loop.sync_checkpoint_summaries_task.is_some());
}

#[tokio::test]
async fn lost_peer_event_drops_the_peer_and_its_cached_summaries() {
    use anemo::types::PeerEvent;

    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let highest_checkpoint = &ordered_checkpoints[2];

    let peer_store = store_with_checkpoints_synced(
        &ordered_checkpoints,
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (_, peer_router) = Builder::new().store(peer_store).build();
    let peer = build_network(|router| router.merge(peer_router));
    let peer_id = peer.peer_id();

    let (mut event_loop, _server, _handle) =
        node_at_genesis(genesis_checkpoint, &committee, vec![]);
    let (mut peer_events, _) = event_loop.network.subscribe().unwrap();
    event_loop.network.connect(peer.local_addr()).await.unwrap();

    // The node sends its handshake when it handles the NewPeer event, and
    // stores the peer's highest synced checkpoint from the response.
    let event = next_peer_event(&mut peer_events).await;
    assert!(matches!(event, Ok(PeerEvent::NewPeer(id)) if id == peer_id));
    event_loop.handle_peer_event(event);
    event_loop.tasks.join_next().await.unwrap().unwrap();
    assert!(
        event_loop
            .peer_heights
            .read()
            .unwrap()
            .is_on_same_chain(&peer_id)
    );
    assert!(is_checkpoint_cached(
        &event_loop,
        highest_checkpoint.digest()
    ));

    peer.disconnect(event_loop.network.peer_id()).unwrap();
    let event = next_peer_event(&mut peer_events).await;
    assert!(matches!(event, Ok(PeerEvent::LostPeer(id, _)) if id == peer_id));
    event_loop.handle_peer_event(event);

    assert!(
        !event_loop
            .peer_heights
            .read()
            .unwrap()
            .peers
            .contains_key(&peer_id)
    );
    assert!(!is_checkpoint_cached(
        &event_loop,
        highest_checkpoint.digest()
    ));
}

#[tokio::test]
async fn summary_from_a_peer_is_cached_only_while_the_peer_is_on_our_chain_and_the_cache_has_room()
{
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 4, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let store = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (builder, server) = Builder::new()
        .store(store)
        .config(StateSyncConfig {
            max_checkpoint_lookahead: NonZeroU64::new(2),
            ..Default::default()
        })
        .build_internal();
    let (event_loop, _handle) = builder.build(build_network(|router| router));

    // The peer has every checkpoint. The node marks it as not on its chain
    // while it answers the request for checkpoint 2, as when another summary
    // from it fails verification in the meantime.
    let peer_store = store_with_genesis_state(
        genesis_checkpoint.clone(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    for checkpoint in &ordered_checkpoints[1..] {
        peer_store.inner_mut().insert_checkpoint(checkpoint);
    }
    let own_peer_id = Arc::new(std::sync::OnceLock::new());
    let (peer, _) = start_peer_counting_requests(peer_store, {
        let own_peer_id = own_peer_id.clone();
        let peer_heights = event_loop.peer_heights.clone();
        PeerCallbacks {
            before_summary_answer: Some(Box::new(move |request| {
                if *request == GetCheckpointSummaryRequest::BySequenceNumber(2) {
                    peer_heights
                        .write()
                        .unwrap()
                        .mark_peer_as_not_on_same_chain(*own_peer_id.get().unwrap());
                }
            })),
            ..Default::default()
        }
    });
    let peer_id = peer.peer_id();
    own_peer_id.set(peer_id).unwrap();
    event_loop.network.connect(peer.local_addr()).await.unwrap();
    insert_peer_on_same_chain(&server, peer_id, 3);
    let get_or_fetch = |sequence_number| {
        let peers = PeerBalancer::new(
            &event_loop.network,
            event_loop.peer_heights.clone(),
            PeerCheckpointRequestType::Summary,
        )
        .with_checkpoint(sequence_number);
        get_or_fetch_checkpoint_summary(
            &event_loop.peer_heights,
            peers,
            sequence_number,
            None,
            event_loop.config.timeout(),
        )
    };

    // A summary from a peer on the node's chain is cached.
    let (_, sender) = get_or_fetch(1).await.unwrap();
    assert_eq!(sender, peer_id);
    assert!(is_checkpoint_cached(
        &event_loop,
        ordered_checkpoints[1].digest()
    ));

    // A summary from a peer marked while it answers is returned, but not
    // cached.
    let (checkpoint, sender) = get_or_fetch(2).await.unwrap();
    assert_eq!(
        (checkpoint.digest(), sender),
        (ordered_checkpoints[2].digest(), peer_id)
    );
    assert!(
        !event_loop
            .peer_heights
            .read()
            .unwrap()
            .is_on_same_chain(&peer_id)
    );
    assert!(!is_checkpoint_cached(
        &event_loop,
        ordered_checkpoints[2].digest()
    ));

    // Nor is a summary from a peer on the node's chain once the cache is
    // full. Marking the peer dropped its summary of checkpoint 1 too.
    insert_peer_on_same_chain(&server, peer_id, 3);
    for checkpoint in &ordered_checkpoints[1..=2] {
        push_from_peer(&server, PeerId([10; 32]), checkpoint.clone().into_inner()).await;
    }
    assert_eq!(
        event_loop
            .peer_heights
            .read()
            .unwrap()
            .unprocessed_checkpoints
            .len(),
        2
    );
    let (_, sender) = get_or_fetch(3).await.unwrap();
    assert_eq!(sender, peer_id);
    assert!(!is_checkpoint_cached(
        &event_loop,
        ordered_checkpoints[3].digest()
    ));
}

#[tokio::test]
async fn latest_checkpoint_from_a_peer_marked_while_it_answers_is_not_recorded() {
    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 3, None, empty_contents);
    let genesis_checkpoint = &ordered_checkpoints[0];
    let highest_checkpoint = &ordered_checkpoints[2];
    let (mut event_loop, server, _handle) = node_at_genesis(genesis_checkpoint, &committee, vec![]);

    // Both peers have synced to the highest checkpoint. The node marks the
    // second one as not on its chain while it answers the query for its
    // latest checkpoint, as when its summary fails verification in the
    // meantime.
    let peer_store = store_with_checkpoints_synced(
        &ordered_checkpoints,
        empty_contents(),
        committee.committee().to_owned(),
    );
    let (peer, _) = start_peer_counting_requests(peer_store.clone(), PeerCallbacks::default());
    let own_peer_id = Arc::new(std::sync::OnceLock::new());
    let (marked_peer, _) = start_peer_counting_requests(peer_store, {
        let own_peer_id = own_peer_id.clone();
        let peer_heights = event_loop.peer_heights.clone();
        PeerCallbacks {
            before_availability_answer: Some(Box::new(move || {
                peer_heights
                    .write()
                    .unwrap()
                    .mark_peer_as_not_on_same_chain(*own_peer_id.get().unwrap());
            })),
            ..Default::default()
        }
    });
    own_peer_id.set(marked_peer.peer_id()).unwrap();
    for peer in [&peer, &marked_peer] {
        event_loop.network.connect(peer.local_addr()).await.unwrap();
        insert_peer_on_same_chain(&server, peer.peer_id(), 0);
    }

    event_loop.handle_tick(std::time::Instant::now());
    event_loop.tasks.join_next().await.unwrap().unwrap();

    // The answer of the peer on the node's chain is recorded, and the marked
    // peer's is not.
    let peer_heights = event_loop.peer_heights.read().unwrap();
    assert_eq!(peer_heights.peers[&peer.peer_id()].height, 2);
    assert_eq!(
        peer_heights
            .get_checkpoint_by_sequence_number(2)
            .map(|(checkpoint, sender)| (*checkpoint.digest(), sender)),
        Some((*highest_checkpoint.digest(), peer.peer_id()))
    );
    assert!(!peer_heights.is_on_same_chain(&marked_peer.peer_id()));
    assert_eq!(peer_heights.peers[&marked_peer.peer_id()].height, 0);
}

/// However many handshakes and pushes with different summaries peers send a
/// caught-up node, it keeps at most `max_checkpoint_lookahead` of them, and
/// none larger than the size limit. The test runs no event loop, so neither a
/// tick nor a summary sync task drops any of them: the bound holds where the
/// summaries are stored.
#[tokio::test]
async fn caught_up_node_keeps_a_bounded_number_of_the_summaries_peers_send() {
    const LOOKAHEAD: u64 = 4;
    const PEERS: u64 = 1_000;

    let (committee, (ordered_checkpoints, _, _, _)) =
        make_committee_and_checkpoints(0, 4, 4, None, empty_contents);
    let tip = ordered_checkpoints.last().unwrap();
    let tip_sequence_number = tip.sequence_number();
    let store = store_with_checkpoints_synced(
        &ordered_checkpoints,
        empty_contents(),
        committee.committee().to_owned(),
    );
    store
        .inner_mut()
        .set_highest_executed_checkpoint(tip_sequence_number);
    let (builder, server) = Builder::new()
        .store(store)
        .config(StateSyncConfig {
            max_checkpoint_lookahead: NonZeroU64::new(LOOKAHEAD),
            ..Default::default()
        })
        .build_internal();
    let (mut event_loop, _handle) = builder.build(build_network(|router| router));

    // A summary padded beyond the size limit is not kept.
    let (mut data, signature) = tip.clone().into_inner().into_data_and_sig();
    data.sequence_number = tip_sequence_number + 1;
    data.version_specific_data = vec![0; 1 << 20];
    let padded = CertifiedCheckpointSummary::new_from_data_and_sig(data, signature);
    handshake_from_peer(&server, PeerId([9; 32]), padded).await;
    assert_eq!(
        event_loop
            .peer_heights
            .read()
            .unwrap()
            .unprocessed_checkpoints
            .len(),
        0
    );

    // Each peer sends a handshake and a push, each with a summary of its own,
    // at the tip or up to twice the lookahead above it.
    for i in 0..PEERS {
        let mut peer_id = [0; 32];
        peer_id[..8].copy_from_slice(&i.to_le_bytes());
        let peer_id = PeerId(peer_id);
        let sequence_number = tip_sequence_number + i % (2 * LOOKAHEAD + 1);
        handshake_from_peer(
            &server,
            peer_id,
            unverified_copy_of_checkpoint(tip, sequence_number, 2 * i),
        )
        .await;
        push_from_peer(
            &server,
            peer_id,
            unverified_copy_of_checkpoint(tip, sequence_number, 2 * i + 1),
        )
        .await;
        // The event loop does not run, so empty the mailbox that each request
        // kicks.
        while event_loop.mailbox.try_recv().is_ok() {}
    }

    let peer_heights = event_loop.peer_heights.read().unwrap();
    let cached = peer_heights.unprocessed_checkpoints.len() as u64;
    assert!(cached <= LOOKAHEAD, "the node keeps {cached} summaries");
    // It keeps one for each sequence number above the tip up to the
    // lookahead, so the count sees what it keeps.
    for sequence_number in tip_sequence_number + 1..=tip_sequence_number + LOOKAHEAD {
        assert!(
            peer_heights
                .get_checkpoint_by_sequence_number(sequence_number)
                .is_some(),
            "summary {sequence_number} should be kept"
        );
    }
}

/// Our node and two peers connected to it over the network: an honest peer
/// and a forging peer. Both register with the node through their own
/// handshakes and claim the same height. The forging peer also pushes its
/// summary of checkpoint 1. The node then syncs summaries from genesis to that
/// height, with one summary request at a time. The cached forged summary fails
/// verification first, which marks the forging peer as not on the node's chain
/// while that summary sync goes on.
struct NodeWithMarkedPeer {
    event_loop: StateSyncEventLoop<SharedInMemoryStore>,
    _handle: Handle,
    /// The node's peer events, with the NewPeer event of each peer not handled
    /// yet.
    peer_events: tokio::sync::broadcast::Receiver<anemo::types::PeerEvent>,
    /// The height both peers claim, which is the node's highest verified
    /// checkpoint after the summary sync.
    height: usize,
    /// Checkpoints `0..=height + 1`. The honest peer has them up to `height`,
    /// with their contents.
    honest_checkpoints: Vec<VerifiedCheckpoint>,
    honest_peer: anemo::Network,
    honest_peer_requests: Arc<RequestCounts>,
    /// Checkpoints `0..=height + 1`, the ones after genesis signed by a
    /// committee the node does not know. The forging peer has them all.
    forged_checkpoints: Vec<VerifiedCheckpoint>,
    forging_peer: anemo::Network,
    forging_peer_requests: Arc<RequestCounts>,
}

async fn node_with_a_marked_peer() -> NodeWithMarkedPeer {
    let height = 20;
    let (committee, (honest_checkpoints, honest_contents, _, _)) =
        make_committee_and_checkpoints(0, 4, height + 2, None, random_contents);
    let genesis_checkpoint = &honest_checkpoints[0];
    let (_, (forged_after_genesis, _, _, _)) = make_committee_and_checkpoints(
        1,
        4,
        height + 1,
        Some(genesis_checkpoint.clone()),
        empty_contents,
    );
    let forged_checkpoints: Vec<_> = std::iter::once(genesis_checkpoint.clone())
        .chain(forged_after_genesis)
        .collect();
    let store_at_genesis = || {
        store_with_genesis_state(
            genesis_checkpoint.clone(),
            honest_contents[0].clone(),
            committee.committee().to_owned(),
        )
    };

    let honest_store = store_at_genesis();
    for (checkpoint, contents) in honest_checkpoints[1..=height]
        .iter()
        .zip(&honest_contents[1..])
    {
        let mut store = honest_store.inner_mut();
        store.insert_checkpoint(checkpoint);
        store.insert_checkpoint_contents(checkpoint, contents.clone());
        store.update_highest_synced_checkpoint(checkpoint);
    }
    let (honest_peer, honest_peer_requests) =
        start_peer_counting_requests(honest_store, PeerCallbacks::default());

    let forging_store = store_with_checkpoints_synced(
        &forged_checkpoints,
        honest_contents[0].clone(),
        committee.committee().to_owned(),
    );
    let (forging_peer, forging_peer_requests) =
        start_peer_counting_requests(forging_store, PeerCallbacks::default());

    let (builder, router) = Builder::new()
        .store(store_at_genesis())
        .config(StateSyncConfig {
            checkpoint_header_download_concurrency: Some(1),
            ..Default::default()
        })
        .build();
    let network = build_network(|r| r.merge(router));
    let (mut event_loop, handle) = builder.build(network.clone());
    let (peer_events, _) = network.subscribe().unwrap();
    let node_id = network.peer_id();
    for peer in [&honest_peer, &forging_peer] {
        peer.connect(network.local_addr()).await.unwrap();
    }

    handshake_over_network(
        &honest_peer,
        node_id,
        genesis_checkpoint,
        honest_checkpoints[height].clone().into_inner(),
    )
    .await;
    handshake_over_network(
        &forging_peer,
        node_id,
        genesis_checkpoint,
        forged_checkpoints[height].clone().into_inner(),
    )
    .await;
    push_over_network(
        &forging_peer,
        node_id,
        forged_checkpoints[1].clone().into_inner(),
    )
    .await;
    assert_eq!(
        cached_checkpoint_digest(&event_loop, 1),
        Some(*forged_checkpoints[1].digest())
    );

    run_checkpoint_summary_sync(&mut event_loop).await;

    assert_eq!(
        event_loop
            .store
            .get_highest_verified_checkpoint_seq_number(),
        height as u64
    );
    assert!(
        !event_loop
            .peer_heights
            .read()
            .unwrap()
            .is_on_same_chain(&forging_peer.peer_id())
    );
    while event_loop.mailbox.try_recv().is_ok() {}

    NodeWithMarkedPeer {
        event_loop,
        _handle: handle,
        peer_events,
        height,
        honest_checkpoints,
        honest_peer,
        honest_peer_requests,
        forged_checkpoints,
        forging_peer,
        forging_peer_requests,
    }
}

/// A peer that serves `inner` and counts the requests it gets for each RPC.
/// It calls `callbacks` before it answers some of them.
struct PeerCountingRequests {
    inner: Server<SharedInMemoryStore>,
    requests: Arc<RequestCounts>,
    callbacks: PeerCallbacks,
}

/// What [`PeerCountingRequests`] calls before it answers a request.
#[derive(Default)]
struct PeerCallbacks {
    /// Called with each request for a checkpoint summary.
    before_summary_answer: Option<SummaryRequestCallback>,
    /// Called for each request for the peer's latest checkpoint.
    before_availability_answer: Option<Box<dyn Fn() + Send + Sync>>,
}

type SummaryRequestCallback = Box<dyn Fn(&GetCheckpointSummaryRequest) + Send + Sync>;

/// The number of requests a peer got for each state sync RPC.
#[derive(Default)]
struct RequestCounts {
    push_checkpoint_summary: AtomicUsize,
    get_checkpoint_summary: AtomicUsize,
    get_checkpoint_availability: AtomicUsize,
    get_checkpoint_contents: AtomicUsize,
    exchange_state_sync_handshake: AtomicUsize,
}

#[anemo::async_trait]
impl StateSync for PeerCountingRequests {
    async fn push_checkpoint_summary(
        &self,
        request: Request<CertifiedCheckpointSummary>,
    ) -> Result<Response<()>, Status> {
        self.requests
            .push_checkpoint_summary
            .fetch_add(1, Ordering::SeqCst);
        self.inner.push_checkpoint_summary(request).await
    }

    async fn get_checkpoint_summary(
        &self,
        request: Request<GetCheckpointSummaryRequest>,
    ) -> Result<Response<Option<CertifiedCheckpointSummary>>, Status> {
        self.requests
            .get_checkpoint_summary
            .fetch_add(1, Ordering::SeqCst);
        if let Some(before_summary_answer) = &self.callbacks.before_summary_answer {
            before_summary_answer(request.inner());
        }
        self.inner.get_checkpoint_summary(request).await
    }

    async fn get_checkpoint_availability(
        &self,
        request: Request<()>,
    ) -> Result<Response<GetCheckpointAvailabilityResponse>, Status> {
        self.requests
            .get_checkpoint_availability
            .fetch_add(1, Ordering::SeqCst);
        if let Some(before_availability_answer) = &self.callbacks.before_availability_answer {
            before_availability_answer();
        }
        self.inner.get_checkpoint_availability(request).await
    }

    async fn get_checkpoint_contents(
        &self,
        request: Request<CheckpointContentsDigest>,
    ) -> Result<Response<Option<FullCheckpointContents>>, Status> {
        self.requests
            .get_checkpoint_contents
            .fetch_add(1, Ordering::SeqCst);
        self.inner.get_checkpoint_contents(request).await
    }

    async fn exchange_state_sync_handshake(
        &self,
        request: Request<StateSyncHandshake>,
    ) -> Result<Response<StateSyncHandshake>, Status> {
        self.requests
            .exchange_state_sync_handshake
            .fetch_add(1, Ordering::SeqCst);
        self.inner.exchange_state_sync_handshake(request).await
    }
}

/// Starts a peer that serves `store` and counts the requests it gets, as
/// [`PeerCountingRequests`] does. Its own state sync does not run.
fn start_peer_counting_requests(
    store: SharedInMemoryStore,
    callbacks: PeerCallbacks,
) -> (anemo::Network, Arc<RequestCounts>) {
    let (_, inner) = Builder::new().store(store).build_internal();
    let requests = Arc::new(RequestCounts::default());
    let server = StateSyncServer::new(PeerCountingRequests {
        inner,
        requests: requests.clone(),
        callbacks,
    });
    (
        build_network(|router| router.add_rpc_service(server)),
        requests,
    )
}

/// Has `peer` send a handshake to the node `node_id` over their connection,
/// with `genesis_checkpoint` and with `checkpoint` as its highest synced
/// checkpoint.
async fn handshake_over_network(
    peer: &anemo::Network,
    node_id: PeerId,
    genesis_checkpoint: &VerifiedCheckpoint,
    checkpoint: CertifiedCheckpointSummary,
) {
    let handshake = StateSyncHandshake {
        genesis_checkpoint: genesis_checkpoint.clone().into_inner(),
        highest_synced_checkpoint: checkpoint,
        lowest_available_checkpoint: 0,
    };
    StateSyncClient::new(peer.peer(node_id).unwrap())
        .exchange_state_sync_handshake(Request::new(handshake))
        .await
        .unwrap();
}

/// Has `peer` push `checkpoint` to the node `node_id` over their connection.
async fn push_over_network(
    peer: &anemo::Network,
    node_id: PeerId,
    checkpoint: CertifiedCheckpointSummary,
) {
    StateSyncClient::new(peer.peer(node_id).unwrap())
        .push_checkpoint_summary(Request::new(checkpoint))
        .await
        .unwrap();
}

/// Returns the next peer event, panicking if none comes in time.
async fn next_peer_event(
    peer_events: &mut tokio::sync::broadcast::Receiver<anemo::types::PeerEvent>,
) -> Result<anemo::types::PeerEvent, tokio::sync::broadcast::error::RecvError> {
    timeout(Duration::from_secs(10), peer_events.recv())
        .await
        .expect("a peer event should come")
}

/// Returns a store that holds `checkpoints`, which start at genesis, and has
/// all of them verified and synced. Only genesis has its contents stored, as
/// `genesis_contents`.
fn store_with_checkpoints_synced(
    checkpoints: &[VerifiedCheckpoint],
    genesis_contents: VerifiedCheckpointContents,
    committee: Committee,
) -> SharedInMemoryStore {
    let store = store_with_genesis_state(checkpoints[0].clone(), genesis_contents, committee);
    {
        let mut store = store.inner_mut();
        for checkpoint in &checkpoints[1..] {
            store.insert_checkpoint(checkpoint);
            store.update_highest_synced_checkpoint(checkpoint);
        }
    }
    store
}

/// Returns a copy of `checkpoint` with `sequence_number` and `timestamp_ms`.
/// The copy keeps the signature of `checkpoint`, which does not match it, as
/// state sync stores summaries from peers before it verifies them.
fn unverified_copy_of_checkpoint(
    checkpoint: &VerifiedCheckpoint,
    sequence_number: CheckpointSequenceNumber,
    timestamp_ms: u64,
) -> CertifiedCheckpointSummary {
    let (mut data, signature) = checkpoint.clone().into_inner().into_data_and_sig();
    data.sequence_number = sequence_number;
    data.timestamp_ms = timestamp_ms;
    CertifiedCheckpointSummary::new_from_data_and_sig(data, signature)
}
