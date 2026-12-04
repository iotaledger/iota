// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use backoff::ExponentialBackoff;
use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{
    Address, CheckpointContents, CheckpointSummary, GasCostSummary, ObjectDigest, ObjectId,
    ObjectReference, RandomnessStateUpdate, Transaction, TransactionEffects, TransactionKind,
    Version,
};
use iota_storage::{
    FileCompression, StorageFormat,
    blob::{Blob, BlobEncoding},
};
use iota_types::{
    committee::EpochId,
    crypto::KeypairTraits,
    effects::TransactionEffectsExtForTesting,
    full_checkpoint_content::{CheckpointData, CheckpointTransaction},
    messages_checkpoint::{
        CertifiedCheckpointSummary, CheckpointContentsExt, CheckpointSequenceNumber,
        CheckpointSummaryExt, SignedCheckpointSummary,
    },
    transaction::{TransactionAPI, TransactionEnvelope},
    utils::make_committee_key,
};
use prometheus_filtered::Registry;
use rand::{SeedableRng, prelude::StdRng};
use tempfile::NamedTempFile;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::{
    DataIngestionMetrics, FileProgressStore, IndexerExecutor, IngestionError, IngestionLimit,
    IngestionResult, ProgressStore, ReaderOptions, Reducer, ShutdownAction, Worker, WorkerPool,
    history::{
        CHECKPOINT_FILE_MAGIC, MANIFEST_FILENAME,
        manifest::{FileMetadata, Manifest, create_file_metadata_from_bytes, finalize_manifest},
    },
    progress_store::ExecutorProgress,
    reader::v2::{CheckpointReader, CheckpointReaderConfig, RemoteUrl},
};

async fn add_worker_pool<W: Worker + 'static>(
    indexer: &mut IndexerExecutor<FileProgressStore>,
    worker: W,
    concurrency: usize,
) -> IngestionResult<()> {
    let worker_pool = WorkerPool::new(worker, "test".to_string(), concurrency, Default::default());
    indexer.register(worker_pool).await?;
    Ok(())
}

async fn run(
    indexer: IndexerExecutor<FileProgressStore>,
    path: impl Into<Option<PathBuf>>,
    duration: impl Into<Option<Duration>>,
    token: CancellationToken,
) -> IngestionResult<ExecutorProgress> {
    let reader_options = ReaderOptions {
        tick_interval_ms: 10,
        batch_size: 1,
        ..Default::default()
    };

    let indexer_executor_fut = indexer.run_with_config(CheckpointReaderConfig {
        reader_options,
        ingestion_path: path.into(),
        remote_store_url: None,
    });

    if let Some(duration) = duration.into() {
        tokio::task::spawn({
            let token = token.clone();
            async move {
                tokio::time::sleep(duration).await;
                token.cancel();
            }
        });
    };

    indexer_executor_fut.await
}

struct ExecutorBundle {
    executor: IndexerExecutor<FileProgressStore>,
    _progress_file: NamedTempFile,
    token: CancellationToken,
}

#[derive(Clone)]
struct TestWorker;

#[async_trait]
impl Worker for TestWorker {
    type Message = ();
    type Error = IngestionError;

    async fn process_checkpoint(
        &self,
        _checkpoint: Arc<CheckpointData>,
    ) -> Result<Self::Message, Self::Error> {
        Ok(())
    }
}

/// This worker implementation always returns an error when processing a
/// checkpoint.
///
/// Useful for testing graceful shutdown logic.
#[derive(Clone)]
struct FaultyWorker;

#[async_trait]
impl Worker for FaultyWorker {
    type Message = ();
    type Error = IngestionError;

    async fn process_checkpoint(
        &self,
        _checkpoint: Arc<CheckpointData>,
    ) -> Result<Self::Message, Self::Error> {
        Err(IngestionError::CheckpointProcessing(
            "unable to process checkpoint".into(),
        ))
    }
}

/// A Reducer implementation that commits messages in fixed-size batches.
///
/// This reducer maintains a count of committed batches and enforces a fixed
/// batch size before triggering commits. It's primarily used for testing the
/// worker pool and reducer functionality.
struct FixedBatchSizeReducer {
    commit_count: Arc<AtomicU64>,
    batch_size: usize,
}

impl FixedBatchSizeReducer {
    fn new(batch_size: usize) -> Self {
        Self {
            commit_count: Arc::new(AtomicU64::new(0)),
            batch_size,
        }
    }
}

#[async_trait]
impl Reducer<TestWorker> for FixedBatchSizeReducer {
    async fn commit(&self, _batch: &[()]) -> Result<(), IngestionError> {
        self.commit_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn should_close_batch(&self, batch: &[()], _next_item: Option<&()>) -> bool {
        batch.len() >= self.batch_size
    }
}

/// This reducer implementation always returns an error when committing a batch.
///
/// Useful for testing graceful shutdown logic.
struct FaultyReducer {
    batch_size: usize,
}

impl FaultyReducer {
    fn new(batch_size: usize) -> Self {
        Self { batch_size }
    }
}

#[async_trait]
impl Reducer<TestWorker> for FaultyReducer {
    async fn commit(&self, _batch: &[()]) -> Result<(), IngestionError> {
        Err(IngestionError::Reducer("unable to commit data".into()))
    }

    fn should_close_batch(&self, batch: &[()], _next_item: Option<&()>) -> bool {
        batch.len() >= self.batch_size
    }
}

#[tokio::test]
async fn empty_pools() {
    let bundle = create_executor_bundle().await;
    let result = run(bundle.executor, None, None, bundle.token).await;
    assert!(matches!(result, Err(IngestionError::EmptyWorkerPool)));
}

#[tokio::test]
async fn basic_flow() {
    let mut bundle = create_executor_bundle().await;
    add_worker_pool(&mut bundle.executor, TestWorker, 5)
        .await
        .unwrap();
    let tmp_dir = iota_common::tempdir();
    for checkpoint_number in 0..20 {
        let bytes = mock_checkpoint_data_bytes(checkpoint_number);
        std::fs::write(
            tmp_dir.path().join(format!("{checkpoint_number}.chk")),
            bytes,
        )
        .unwrap();
    }
    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        Duration::from_secs(3),
        bundle.token,
    )
    .await;
    assert!(result.is_ok());
    assert_eq!(result.unwrap().get("test"), Some(&20));
}

// Tests the graceful shutdown behavior when a checkpoint upper limit is
// provided.
//
// This test verifies that:
// 1. The framework process checkpoints not exceeding the upper limit.
// 2. The Executor handles the upper limit correctly by not sending any more checkpoints to workers.
// 3. The graceful shutdown is triggered by the Executor when the Worker reports the processed
//    checkpoint matching the upper limit one, making sure to not trigger the shutdown prematurely.
#[tokio::test]
async fn basic_flow_with_checkpoint_upper_limit() {
    let mut bundle = create_executor_bundle().await;
    add_worker_pool(&mut bundle.executor, TestWorker, 5)
        .await
        .unwrap();
    let tmp_dir = iota_common::tempdir();
    // range not inclusive actual chk files generated 0.chk .. 24.chk
    for checkpoint_number in 0..25 {
        let bytes = mock_checkpoint_data_bytes(checkpoint_number);
        std::fs::write(
            tmp_dir.path().join(format!("{checkpoint_number}.chk")),
            bytes,
        )
        .unwrap();
    }
    // process until we reach the checkpoint sequence number 19. Subsequent
    // checkpoints should be skipped.
    bundle
        .executor
        .with_ingestion_limit(IngestionLimit::MaxCheckpoint(19));

    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        None,
        bundle.token,
    )
    .await;
    assert!(result.is_ok());
    // expect watermark == processed_last_checkpoint + 1 == 20.
    assert_eq!(result.unwrap().get("test"), Some(&20));
}

// Tests the graceful shutdown behavior when a checkpoint upper limit is
// provided through a custom callback.
//
// This test verifies that:
// 1. The framework process checkpoints not exceeding the upper limit.
// 2. The Executor handles the upper limit correctly by not sending any more checkpoints to workers.
// 3. The graceful shutdown is triggered by the Executor when the Worker reports the processed
//    checkpoint matching the upper limit one, making sure to not trigger the shutdown prematurely.
#[tokio::test]
async fn basic_flow_with_custom_callback_checkpoint_limit() {
    let mut bundle = create_executor_bundle().await;
    add_worker_pool(&mut bundle.executor, TestWorker, 5)
        .await
        .unwrap();
    let tmp_dir = iota_common::tempdir();
    // range not inclusive actual chk files generated 0.chk .. 24.chk
    for checkpoint_number in 0..25 {
        let bytes = mock_checkpoint_data_bytes(checkpoint_number);
        std::fs::write(
            tmp_dir.path().join(format!("{checkpoint_number}.chk")),
            bytes,
        )
        .unwrap();
    }

    // process until we reach the checkpoint sequence number 19 (inclusive).
    // Subsequent checkpoints should be skipped.
    bundle.executor.shutdown_when(|chk| {
        if chk.checkpoint_summary.sequence_number == 19 {
            return ShutdownAction::IncludeAndShutdown;
        }
        ShutdownAction::Continue
    });

    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        None,
        bundle.token,
    )
    .await;
    assert!(result.is_ok());
    // expect watermark == processed_last_checkpoint + 1 == 20.
    assert_eq!(result.unwrap().get("test"), Some(&20));
}

// Tests the graceful shutdown behavior when an epoch upper limit is
// provided.
//
// This test verifies that:
// 1. The framework process checkpoints not exceeding the epoch upper limit.
// 2. The Executor handles the upper limit correctly by not sending any more checkpoints to workers.
// 3. The graceful shutdown is triggered by the Executor when the Worker reports the processed
//    checkpoint matching the upper limit one, making sure to not trigger the shutdown prematurely.
#[tokio::test]
async fn basic_flow_with_epoch_upper_limit() {
    let mut bundle = create_executor_bundle().await;
    add_worker_pool(&mut bundle.executor, TestWorker, 5)
        .await
        .unwrap();
    let tmp_dir = iota_common::tempdir();
    // range not inclusive actual chk files generated 0.chk .. 14.chk
    for checkpoint_number in 0..15 {
        let bytes = mock_checkpoint_data_bytes(checkpoint_number);
        std::fs::write(
            tmp_dir.path().join(format!("{checkpoint_number}.chk")),
            bytes,
        )
        .unwrap();
    }
    // create a single checkpoint with a new epoch to simulate epoch change
    // this checkpoint should not be processed
    let bytes = mock_checkpoint_data_bytes_with_opt(15, 1, vec![]);
    std::fs::write(tmp_dir.path().join("15.chk"), bytes).unwrap();

    // process until we reach the epoch upper limit 0, so it should process up to
    // checkpoint file 14.chk (inclusive). Subsequent checkpoints (15.chk) should be
    // skipped.
    bundle
        .executor
        .with_ingestion_limit(IngestionLimit::EndOfEpoch(0));

    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        None,
        bundle.token,
    )
    .await;
    assert!(result.is_ok());
    // expect watermark == processed_last_checkpoint + 1 == 15.
    assert_eq!(result.unwrap().get("test"), Some(&15));
}

// Tests the graceful shutdown behavior when an epoch upper limit is
// provided through a custom callback.
//
// This test verifies that:
// 1. The framework process checkpoints not exceeding the epoch upper limit.
// 2. The Executor handles the upper limit correctly by not sending any more checkpoints to workers.
// 3. The graceful shutdown is triggered by the Executor when the Worker reports the processed
//    checkpoint matching the upper limit one, making sure to not trigger the shutdown prematurely.
#[tokio::test]
async fn basic_flow_with_custom_callback_epoch_limit() {
    let mut bundle = create_executor_bundle().await;
    add_worker_pool(&mut bundle.executor, TestWorker, 5)
        .await
        .unwrap();
    let tmp_dir = iota_common::tempdir();
    // range not inclusive actual chk files generated 0.chk .. 14.chk
    for checkpoint_number in 0..15 {
        let bytes = mock_checkpoint_data_bytes(checkpoint_number);
        std::fs::write(
            tmp_dir.path().join(format!("{checkpoint_number}.chk")),
            bytes,
        )
        .unwrap();
    }
    // create a single checkpoint with a new epoch to simulate epoch change
    // this checkpoint should not be processed
    let bytes = mock_checkpoint_data_bytes_with_opt(15, 1, vec![]);
    std::fs::write(tmp_dir.path().join("15.chk"), bytes).unwrap();

    // process until we reach the epoch upper limit 0, so it should process up to
    // checkpoint file 14.chk (inclusive). Subsequent checkpoints (15.chk) should be
    // skipped.
    bundle.executor.shutdown_when(|chk| {
        if chk.checkpoint_summary.epoch > 0 {
            return ShutdownAction::ExcludeAndShutdown;
        }
        ShutdownAction::Continue
    });

    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        None,
        bundle.token,
    )
    .await;
    assert!(result.is_ok());
    // expect watermark == processed_last_checkpoint + 1 == 15.
    assert_eq!(result.unwrap().get("test"), Some(&15));
}

// Test: graceful shutdown via a custom callback.
//
// Scenario:
// A transaction with a known digest is embedded only in checkpoint 10. The
// callback `shutdown_when` inspects each processed checkpoint and returns
// `ShutdownAction::IncludeAndShutdown` enum variant if it contains the target
// transaction digest. Once the condition is met, the Executor will stop sending
// new checkpoints and will wait for all previously sent checkpoints to be
// processed by workers before initiating graceful shutdown process. 11.chk is
// skipped and becomes the upper limit.
//
// This test verifies that:
// 1. The framework only processes checkpoints with sequence numbers strictly less than the one
//    containing the matching transaction digest (0.chk => 10.chk).
// 2. Upon hitting the shutdown condition, the Executor stops dispatching further checkpoints
//    (11.chk and later are not sent to workers).
// 3. Graceful shutdown is triggered exactly when the matching digest would be encountered, never
//    prematurely.
#[tokio::test]
async fn basic_flow_with_custom_callback() {
    let mut bundle = create_executor_bundle().await;
    add_worker_pool(&mut bundle.executor, TestWorker, 5)
        .await
        .unwrap();
    let tmp_dir = iota_common::tempdir();

    let tx = Transaction::new(
        TransactionKind::RandomnessStateUpdate(RandomnessStateUpdate {
            epoch: 0,
            randomness_round: 0.into(),
            random_bytes: vec![],
            randomness_obj_initial_shared_version: Version::default(),
        }),
        Address::random(),
        ObjectReference::new(ObjectId::ZERO, Version::default(), ObjectDigest::MIN),
        0,
        0,
    );

    let transaction = TransactionEnvelope::from_data(tx, vec![]);
    let effects = TransactionEffects::new_empty_v1_for_testing(*transaction.digest());
    let ch_tx = CheckpointTransaction {
        transaction,
        effects,
        events: None,
        input_objects: vec![],
        output_objects: vec![],
    };

    let tx_digest = *ch_tx.transaction.digest();

    // range not inclusive actual chk files generated 0.chk .. 14.chk
    for checkpoint_number in 0..15 {
        if checkpoint_number == 10 {
            let bytes =
                mock_checkpoint_data_bytes_with_opt(checkpoint_number, 0, vec![ch_tx.clone()]);
            std::fs::write(
                tmp_dir.path().join(format!("{checkpoint_number}.chk")),
                bytes,
            )
            .unwrap();
        } else {
            let bytes = mock_checkpoint_data_bytes(checkpoint_number);
            std::fs::write(
                tmp_dir.path().join(format!("{checkpoint_number}.chk")),
                bytes,
            )
            .unwrap();
        }
    }

    // process until we reach the checkpoint number 10 the one that holds the
    // transaction digest.
    bundle.executor.shutdown_when(move |chk| {
        if chk
            .transactions
            .iter()
            .any(|tx| *tx.transaction.digest() == tx_digest)
        {
            return ShutdownAction::IncludeAndShutdown;
        }
        ShutdownAction::Continue
    });

    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        None,
        bundle.token,
    )
    .await;
    assert!(result.is_ok());
    // expect watermark == processed_last_checkpoint + 1 == 11.
    assert_eq!(result.unwrap().get("test"), Some(&11));
}

// Tests the graceful shutdown behavior when workers encounter persistent
// failures.
//
// This test verifies that:
// 1. When Worker::process_checkpoint implementation continuously fails.
// 2. The exponential backoff retry mechanism would normally create an loop until the successful
//    value is returned.
// 3. The graceful shutdown logic successfully breaks these retry loops upon cancellation.
// 4. All workers exit cleanly without processing any checkpoints.
//
// The test uses `FaultyWorker` which always fails, simulating a worst-case
// scenario where all workers are unable to process checkpoints.
#[tokio::test]
async fn graceful_shutdown_faulty_worker() {
    let mut bundle = create_executor_bundle().await;
    // all worker pool's workers will not be able to process any checkpoint
    add_worker_pool(&mut bundle.executor, FaultyWorker, 5)
        .await
        .unwrap();
    let tmp_dir = iota_common::tempdir();
    for checkpoint_number in 0..20 {
        let bytes = mock_checkpoint_data_bytes(checkpoint_number);
        std::fs::write(
            tmp_dir.path().join(format!("{checkpoint_number}.chk")),
            bytes,
        )
        .unwrap();
    }
    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        Duration::from_secs(1),
        bundle.token,
    )
    .await;
    assert!(result.is_ok());
    assert_eq!(result.unwrap().get("test"), Some(&0));
}

/// Tests the integration of WorkerPool with a FixedBatchSizeReducer.
///
/// This test verifies reducer processing logic:
/// - Creates 20 mock checkpoints.
/// - Configures reducer with fixed batch size of 5.
/// - Expects minimum 4 batch commits (20/5 = 4).
/// - ExecutorProgress should show 20 processed checkpoints.
#[tokio::test]
async fn worker_pool_with_reducer() {
    // create a reducer with max batch of 5
    let reducer = FixedBatchSizeReducer::new(5);
    let commit_count = reducer.commit_count.clone();
    let mut bundle = create_executor_bundle().await;
    // Create worker pool with reducer
    let pool = WorkerPool::new_with_reducer(
        TestWorker,
        "test".to_string(),
        5,
        Default::default(),
        reducer,
    );
    bundle.executor.register(pool).await.unwrap();

    let tmp_dir = iota_common::tempdir();
    for checkpoint_number in 0..20 {
        let bytes = mock_checkpoint_data_bytes(checkpoint_number);
        std::fs::write(
            tmp_dir.path().join(format!("{checkpoint_number}.chk")),
            bytes,
        )
        .unwrap();
    }
    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        Duration::from_secs(3),
        bundle.token,
    )
    .await;
    // 4 commits (batches of 5 checkpoints)
    assert_eq!(commit_count.load(Ordering::SeqCst), 4);
    assert!(result.is_ok());
    assert_eq!(result.unwrap().get("test"), Some(&20));
}

// Tests the graceful shutdown behavior when reducer encounter persistent
// failures.
//
// This test verifies that:
// 1. When Reducer::commit implementation continuously fails.
// 2. The exponential backoff retry mechanism would normally create a loop until the successful
//    value is returned.
// 3. The graceful shutdown logic successfully breaks these retry loops upon cancellation.
// 4. The Reducer exit cleanly without committing any batch.
//
// The test uses `FaultyReducer` which always fails, simulating a worst-case
// scenario where all WorkerPools are unable to send progress data to
// IndexerExecutor.
#[tokio::test]
async fn graceful_shutdown_faulty_reducer() {
    // create a reducer with max batch of 5
    let reducer = FaultyReducer::new(5);
    let mut bundle = create_executor_bundle().await;
    // Create worker pool with reducer
    let pool = WorkerPool::new_with_reducer(
        TestWorker,
        "test".to_string(),
        5,
        Default::default(),
        reducer,
    );
    bundle.executor.register(pool).await.unwrap();

    let tmp_dir = iota_common::tempdir();
    for checkpoint_number in 0..20 {
        let bytes = mock_checkpoint_data_bytes(checkpoint_number);
        std::fs::write(
            tmp_dir.path().join(format!("{checkpoint_number}.chk")),
            bytes,
        )
        .unwrap();
    }
    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        Duration::from_secs(1),
        bundle.token,
    )
    .await;
    assert!(result.is_ok());
    assert_eq!(result.unwrap().get("test"), Some(&0));
}

/// A backoff whose retry budget runs out after a few quick attempts.
fn short_backoff() -> ExponentialBackoff {
    ExponentialBackoff {
        initial_interval: Duration::from_millis(10),
        max_elapsed_time: Some(Duration::from_millis(100)),
        ..Default::default()
    }
}

/// Writes `count` mock checkpoints into a fresh directory for the reader.
fn write_mock_checkpoints(count: u64) -> tempfile::TempDir {
    let tmp_dir = iota_common::tempdir();
    for checkpoint_number in 0..count {
        let bytes = mock_checkpoint_data_bytes(checkpoint_number);
        std::fs::write(
            tmp_dir.path().join(format!("{checkpoint_number}.chk")),
            bytes,
        )
        .unwrap();
    }
    tmp_dir
}

/// A worker that keeps failing on a checkpoint shuts the run down once its
/// retry budget runs out, without any cancellation from the outside and
/// without panicking.
#[tokio::test]
async fn faulty_worker_shuts_down_once_retries_are_exhausted() {
    let mut bundle = create_executor_bundle().await;
    let pool = WorkerPool::new(FaultyWorker, "test".to_string(), 5, short_backoff());
    bundle.executor.register(pool).await.unwrap();
    let tmp_dir = write_mock_checkpoints(20);

    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        None,
        bundle.token,
    )
    .await;
    assert_eq!(result.unwrap().get("test"), Some(&0));
}

/// A reducer that keeps failing to commit shuts the run down once its retry
/// budget runs out, without any cancellation from the outside and without
/// panicking.
#[tokio::test]
async fn faulty_reducer_shuts_down_once_retries_are_exhausted() {
    let mut bundle = create_executor_bundle().await;
    let pool = WorkerPool::new_with_reducer(
        TestWorker,
        "test".to_string(),
        5,
        short_backoff(),
        FaultyReducer::new(5),
    );
    bundle.executor.register(pool).await.unwrap();
    let tmp_dir = write_mock_checkpoints(20);

    let result = run(
        bundle.executor,
        tmp_dir.path().to_path_buf(),
        None,
        bundle.token,
    )
    .await;
    assert_eq!(result.unwrap().get("test"), Some(&0));
}

/// Tests the atomicity of FileProgressStore's save operation by simulating a
/// crash/interruption.
///
/// This test attempts to save a new value with a very short timeout, simulating
/// a crash before the save completes. It verifies that if the save is
/// interrupted, the original value remains unchanged, demonstrating that
/// FileProgressStore does not leave the file in a partial or corrupted state
/// even if the save is not completed.
#[tokio::test]
async fn file_progress_store_save_timeout_simulates_crash() {
    // Setup: create a FileProgressStore with initial data
    let progress_file = NamedTempFile::new().unwrap();
    let path = progress_file.path().to_path_buf();
    let mut store = FileProgressStore::new(path.clone()).await.unwrap();

    // Save an initial value
    store.save("task1".to_string(), 42).await.unwrap();

    // Confirm the value is present
    let value = store.load("task1".to_string()).await.unwrap();
    assert_eq!(value, 42);

    // Attempt to save a new value, but with a very short timeout to simulate a
    // crash/interruption
    let result = timeout(
        Duration::from_nanos(5),
        store.save("task1".to_string(), 100),
    )
    .await;

    // The operation should time out (simulate crash)
    assert!(result.is_err(), "save did not time out as expected");

    // The value should still be the old value, as the save was interrupted
    let value = store.load("task1".to_string()).await.unwrap();
    assert_eq!(
        value, 42,
        "value should remain unchanged after interrupted save"
    );
}

/// Tests the basic save and load functionality of FileProgressStore.
///
/// This test saves an initial value, verifies it, then saves a new value and
/// verifies the update. It demonstrates that FileProgressStore correctly
/// persists and retrieves checkpoint data.
#[tokio::test]
async fn file_progress_store() {
    // Setup: create a FileProgressStore with initial data
    let progress_file = NamedTempFile::new().unwrap();
    let path = progress_file.path().to_path_buf();
    let mut store = FileProgressStore::new(path.clone()).await.unwrap();

    // Save an initial value
    store.save("task1".to_string(), 42).await.unwrap();

    // Confirm the value is present
    let value = store.load("task1".to_string()).await.unwrap();
    assert_eq!(value, 42);

    // Save a new value
    store.save("task1".to_string(), 100).await.unwrap();

    // Confirm the value is updated
    let value = store.load("task1".to_string()).await.unwrap();
    assert_eq!(value, 100);
}

async fn create_executor_bundle() -> ExecutorBundle {
    let progress_file = NamedTempFile::new().unwrap();
    let path = progress_file.path().to_path_buf();
    std::fs::write(path.clone(), "{}").unwrap();
    let progress_store = FileProgressStore::new(path).await.unwrap();
    let token = CancellationToken::new();
    let child_token = token.child_token();
    let executor = IndexerExecutor::new(
        progress_store,
        1,
        DataIngestionMetrics::new(&Registry::new()),
        child_token,
    );
    ExecutorBundle {
        executor,
        _progress_file: progress_file,
        token,
    }
}

const RNG_SEED: [u8; 32] = [
    21, 23, 199, 200, 234, 250, 252, 178, 94, 15, 202, 178, 62, 186, 88, 137, 233, 192, 130, 157,
    179, 179, 65, 9, 31, 249, 221, 123, 225, 112, 199, 247,
];

fn mock_checkpoint_data_bytes(seq_number: CheckpointSequenceNumber) -> Vec<u8> {
    mock_checkpoint_data_bytes_with_opt(seq_number, 0, vec![])
}

fn mock_checkpoint_data_bytes_with_opt(
    seq_number: CheckpointSequenceNumber,
    epoch: EpochId,
    transactions: Vec<CheckpointTransaction>,
) -> Vec<u8> {
    Blob::encode(
        &mock_checkpoint_data_with_opt(seq_number, epoch, transactions),
        BlobEncoding::Bcs,
    )
    .unwrap()
    .to_bytes()
}

fn mock_checkpoint_data_with_opt(
    seq_number: CheckpointSequenceNumber,
    epoch: EpochId,
    transactions: Vec<CheckpointTransaction>,
) -> CheckpointData {
    let mut rng = StdRng::from_seed(RNG_SEED);
    let (keys, committee) = make_committee_key(&mut rng);
    let contents = CheckpointContents::new_with_digests_only_for_tests(vec![]);
    let summary = CheckpointSummary::new_with_protocol_config(
        &ProtocolConfig::get_for_max_version_UNSAFE(),
        epoch,
        seq_number,
        0,
        &contents,
        None,
        GasCostSummary::default(),
        None,
        0,
        Vec::new(),
        Vec::new(),
        Default::default(),
    );

    let sign_infos: Vec<_> = keys
        .iter()
        .map(|k| {
            let name = k.public().into();
            SignedCheckpointSummary::sign(committee.epoch, &summary, k, name)
        })
        .collect();

    CheckpointData {
        checkpoint_summary: CertifiedCheckpointSummary::new(summary, sign_infos, &committee)
            .unwrap(),
        checkpoint_contents: contents,
        transactions,
    }
}

/// Writes a history archive holding `0.chk` (checkpoints 0 and 1), `2.chk`
/// (checkpoints 2 and 3) and the MANIFEST listing them. If `damaged`, the blob
/// in place of checkpoint 1 declares a length beyond the end of `0.chk`.
fn write_history_archive(damaged: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut manifest = Manifest::new(0);
    for range in [0..2, 2..4] {
        let mut file = CHECKPOINT_FILE_MAGIC.to_be_bytes().to_vec();
        file.push(StorageFormat::Blob.into());
        file.push(FileCompression::None.into());
        for seq in range.clone() {
            if damaged && seq == 1 {
                // The varint encoding of 4096, then the BCS encoding byte.
                file.extend_from_slice(&[0x80, 0x20, BlobEncoding::Bcs.into()]);
            } else {
                Blob::encode(
                    &mock_checkpoint_data_with_opt(seq, 0, vec![]),
                    BlobEncoding::Bcs,
                )
                .unwrap()
                .write(&mut file)
                .unwrap();
            }
        }
        let metadata = create_file_metadata_from_bytes(file.clone().into(), range.clone()).unwrap();
        std::fs::write(dir.path().join(metadata.file_path().as_ref()), file).unwrap();
        manifest.update(range.end, metadata);
    }
    std::fs::write(
        dir.path().join(MANIFEST_FILENAME),
        finalize_manifest(manifest).unwrap(),
    )
    .unwrap();
    dir
}

async fn history_archive_reader(
    archive: &std::path::Path,
    starting_checkpoint_number: CheckpointSequenceNumber,
    data_limit: Option<usize>,
) -> CheckpointReader {
    let config = CheckpointReaderConfig {
        reader_options: ReaderOptions {
            tick_interval_ms: 10,
            data_limit: data_limit.unwrap_or_default(),
            ..Default::default()
        },
        ingestion_path: None,
        remote_store_url: Some(RemoteUrl::HybridHistoricalStore {
            historical_url: format!("file://{}", archive.display()),
            live_url: None,
        }),
    };
    CheckpointReader::new(starting_checkpoint_number, config.into())
        .await
        .unwrap()
}

#[tokio::test]
async fn historical_reader_reads_every_checkpoint_of_an_archive() {
    let archive = write_history_archive(false);
    // Starting at 1 begins in the middle of `0.chk`.
    for start in [0, 1] {
        let mut reader = history_archive_reader(archive.path(), start, None).await;
        for seq in start..4 {
            let checkpoint = timeout(Duration::from_secs(10), reader.checkpoint())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(checkpoint.checkpoint_summary.sequence_number, seq);
        }
        reader.shutdown().await.unwrap();
    }
}

/// The reader stops at the data limit, even in the middle of a checkpoint file.
#[tokio::test]
async fn historical_reader_stops_at_the_data_limit_in_the_middle_of_a_file() {
    let archive = write_history_archive(false);
    // Checkpoint 0 alone exceeds a data limit of 1 byte.
    let mut reader = history_archive_reader(archive.path(), 0, Some(1)).await;
    let checkpoint = timeout(Duration::from_secs(2), reader.checkpoint())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(checkpoint.checkpoint_summary.sequence_number, 0);
    // Checkpoint 1 is in the same file, `0.chk`.
    assert!(
        timeout(Duration::from_secs(2), reader.checkpoint())
            .await
            .is_err()
    );
    reader.shutdown().await.unwrap();
}

/// A checkpoint file that ends early because a blob declares a length beyond
/// the file is a read error for that file: the reader sends all the checkpoints
/// before the damaged one, retries, and keeps running.
#[tokio::test]
async fn historical_reader_rejects_a_checkpoint_with_a_blob_length_beyond_the_file() {
    let archive = write_history_archive(true); // checkpoint 0 is valid, checkpoint 1 is damaged
    let mut reader = history_archive_reader(archive.path(), 0, None).await;
    // The first checkpoint should be read without errors.
    let checkpoint = timeout(Duration::from_secs(2), reader.checkpoint())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(checkpoint.checkpoint_summary.sequence_number, 0);
    // The checkpoint has an invalid blob length and causes the HistoricalReader
    // to return an error on each retry.
    assert!(
        timeout(Duration::from_secs(2), reader.checkpoint())
            .await
            .is_err()
    );
    reader.shutdown().await.unwrap();
}

/// A MANIFEST whose files leave a gap or do not start at checkpoint 0 is a read
/// error: the reader sends nothing, retries, and keeps running.
#[tokio::test]
async fn historical_reader_rejects_a_manifest_whose_files_leave_a_gap() {
    for ranges in [[0..2, 3..5], [1..3, 3..5]] {
        let archive = write_history_archive(false);
        let mut manifest = Manifest::new(0);
        for range in ranges {
            let end = range.end;
            let metadata = FileMetadata {
                checkpoint_seq_range: range,
                sha3_digest: [0; 32],
            };
            manifest.update(end, metadata);
        }
        std::fs::write(
            archive.path().join(MANIFEST_FILENAME),
            finalize_manifest(manifest).unwrap(),
        )
        .unwrap();
        let mut reader = history_archive_reader(archive.path(), 0, None).await;
        // A panic in the reader task closes the channel and ends this wait
        // early.
        assert!(
            timeout(Duration::from_secs(2), reader.checkpoint())
                .await
                .is_err()
        );
        reader.shutdown().await.unwrap();
    }
}

/// Writes `0.chk` holding checkpoint 0 and `1.chk` also holding checkpoint 0.
fn write_local_file_with_wrong_content() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for file_number in [0, 1] {
        std::fs::write(
            dir.path().join(format!("{file_number}.chk")),
            mock_checkpoint_data_bytes(0),
        )
        .unwrap();
    }
    dir
}

/// The local reader stops when a file holds a checkpoint other than the one in its name.
#[tokio::test]
async fn local_reader_stops_on_a_file_with_the_wrong_checkpoint() {
    let dir = write_local_file_with_wrong_content();
    let config = CheckpointReaderConfig {
        reader_options: ReaderOptions {
            tick_interval_ms: 10,
            ..Default::default()
        },
        ingestion_path: Some(dir.path().to_path_buf()),
        remote_store_url: None,
    };
    let mut reader = CheckpointReader::new(0, config.into()).await.unwrap();
    let checkpoint = timeout(Duration::from_secs(10), reader.checkpoint())
        .await
        .unwrap();
    assert!(checkpoint.is_none());
    reader.shutdown().await.unwrap();
}

/// The executor shuts its worker pools down and fails when the reader stops.
#[tokio::test]
async fn executor_fails_when_the_reader_stops() {
    let mut bundle = create_executor_bundle().await;
    add_worker_pool(&mut bundle.executor, TestWorker, 5)
        .await
        .unwrap();
    let dir = write_local_file_with_wrong_content();
    let result = timeout(
        Duration::from_secs(10),
        run(
            bundle.executor,
            dir.path().to_path_buf(),
            None,
            bundle.token,
        ),
    )
    .await
    .unwrap();
    assert!(
        matches!(result,  Err(IngestionError::Channel(msg)) if msg == "checkpoint reader stopped")
    );
}

/// Tests of the backfill executor.
mod backfill {
    use std::{num::NonZeroUsize, ops::RangeInclusive, sync::Mutex};

    use futures::{StreamExt, stream::BoxStream};
    use rstest::rstest;
    use tokio::sync::Notify;

    use super::*;
    use crate::{
        BackfillExecutor, BackfillOptions, IngestionOrder, MAX_CHECKPOINTS_IN_PROGRESS,
        backfill::source::BackfillSource,
    };

    /// Serves any range.
    struct TestSource;

    #[async_trait]
    impl BackfillSource for TestSource {
        async fn checkpoints(
            &self,
            range: RangeInclusive<CheckpointSequenceNumber>,
            order: IngestionOrder,
        ) -> IngestionResult<BoxStream<'_, IngestionResult<CheckpointData>>> {
            let mut sequence_numbers = range.collect::<Vec<_>>();
            if order.is_descending() {
                sequence_numbers.reverse();
            }
            Ok(futures::stream::iter(sequence_numbers)
                .map(|sequence_number| {
                    Ok(mock_checkpoint_data_with_opt(sequence_number, 0, vec![]))
                })
                .boxed())
        }
    }

    /// Returns the checkpoint number. Some checkpoints take longer, so the workers finish out of
    /// order.
    struct TestWorker;

    #[async_trait]
    impl Worker for TestWorker {
        type Message = CheckpointSequenceNumber;
        type Error = IngestionError;

        async fn process_checkpoint(
            &self,
            checkpoint: Arc<CheckpointData>,
        ) -> Result<Self::Message, Self::Error> {
            let sequence_number = checkpoint.checkpoint_summary.sequence_number;
            tokio::time::sleep(Duration::from_millis(sequence_number % 4)).await;
            Ok(sequence_number)
        }
    }

    /// Records the checkpoint numbers in the order they are committed.
    struct TestReducer(Arc<Mutex<Vec<CheckpointSequenceNumber>>>);

    #[async_trait]
    impl Reducer<TestWorker> for TestReducer {
        async fn commit(&self, batch: &[CheckpointSequenceNumber]) -> Result<(), IngestionError> {
            self.0.lock().unwrap().extend(batch);
            Ok(())
        }
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending)]
    #[case::descending(IngestionOrder::Descending)]
    #[tokio::test]
    async fn commits_every_checkpoint_in_the_requested_order(#[case] order: IngestionOrder) {
        let committed = Arc::new(Mutex::new(vec![]));
        let options = BackfillOptions {
            order,
            worker_concurrency: 4,
            ..Default::default()
        };
        let executor = BackfillExecutor::with_source_and_reducer(
            Box::new(TestSource),
            TestWorker,
            options,
            CancellationToken::new(),
            TestReducer(committed.clone()),
        );
        let last = timeout(Duration::from_secs(30), executor.run(0..=20))
            .await
            .expect("the backfill did not finish")
            .unwrap();

        let mut expected = (0..=20).collect::<Vec<_>>();
        if order.is_descending() {
            expected.reverse();
        }
        assert_eq!(last, expected.last().copied());
        assert_eq!(*committed.lock().unwrap(), expected);
    }

    /// Processes every checkpoint but the given one, which always fails.
    struct FailingWorker(CheckpointSequenceNumber);

    #[async_trait]
    impl Worker for FailingWorker {
        type Message = ();
        type Error = IngestionError;

        async fn process_checkpoint(
            &self,
            checkpoint: Arc<CheckpointData>,
        ) -> Result<Self::Message, Self::Error> {
            if checkpoint.checkpoint_summary.sequence_number == self.0 {
                return Err(IngestionError::CheckpointProcessing(
                    "the worker failed".into(),
                ));
            }
            Ok(())
        }
    }

    /// Runs a backfill of `0..=20` in `order` with one worker. The retries of the pool are
    /// exhausted after 50 milliseconds.
    async fn run_backfill<W: Worker + 'static>(
        order: IngestionOrder,
        source: impl BackfillSource + 'static,
        worker: W,
    ) -> IngestionResult<Option<CheckpointSequenceNumber>> {
        let options = BackfillOptions {
            order,
            backoff: ExponentialBackoff {
                initial_interval: Duration::from_millis(1),
                max_elapsed_time: Some(Duration::from_millis(50)),
                ..Default::default()
            },
            ..Default::default()
        };
        let executor = BackfillExecutor::with_source(
            Box::new(source),
            worker,
            options,
            CancellationToken::new(),
        );
        timeout(Duration::from_secs(30), executor.run(0..=20))
            .await
            .expect("the backfill did not finish")
    }

    #[rstest]
    #[case::in_the_middle_ascending(
        IngestionOrder::Ascending,
        10,
        "worker pool shutdown error: `stopped before checkpoint 10 of 0..=20 was processed`"
    )]
    #[case::in_the_middle_descending(
        IngestionOrder::Descending,
        10,
        "worker pool shutdown error: `stopped before checkpoint 10 of 0..=20 was processed`"
    )]
    #[case::on_the_first_checkpoint_ascending(
        IngestionOrder::Ascending,
        0,
        "worker pool shutdown error: `stopped before checkpoint 0 of 0..=20 was processed`"
    )]
    #[case::on_the_first_checkpoint_descending(
        IngestionOrder::Descending,
        20,
        "worker pool shutdown error: `stopped before checkpoint 20 of 0..=20 was processed`"
    )]
    #[tokio::test]
    async fn says_how_far_the_run_got_when_a_worker_exhausts_its_retries(
        #[case] order: IngestionOrder,
        #[case] failing_checkpoint: CheckpointSequenceNumber,
        #[case] expected_error: &str,
    ) {
        // One worker processes the checkpoints one after another, so the last processed one is
        // exact.
        let err = run_backfill(order, TestSource, FailingWorker(failing_checkpoint))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), expected_error);
    }

    /// Records every checkpoint it finishes and cancels the token while it processes the given
    /// one, as a caller does on Ctrl+C or SIGTERM. Some checkpoints take longer, so several
    /// workers finish out of order.
    struct CancellingWorker {
        cancel_at: CheckpointSequenceNumber,
        token: CancellationToken,
        processed: Arc<Mutex<Vec<CheckpointSequenceNumber>>>,
    }

    #[async_trait]
    impl Worker for CancellingWorker {
        type Message = ();
        type Error = IngestionError;

        async fn process_checkpoint(
            &self,
            checkpoint: Arc<CheckpointData>,
        ) -> Result<Self::Message, Self::Error> {
            let sequence_number = checkpoint.checkpoint_summary.sequence_number;
            tokio::time::sleep(Duration::from_millis(sequence_number % 4)).await;
            if sequence_number == self.cancel_at {
                self.token.cancel();
            }
            self.processed.lock().unwrap().push(sequence_number);
            Ok(())
        }
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending)]
    #[case::descending(IngestionOrder::Descending)]
    #[tokio::test]
    async fn shuts_down_gracefully_when_the_caller_cancels(#[case] order: IngestionOrder) {
        let token = CancellationToken::new();
        let processed = Arc::new(Mutex::new(vec![]));
        let worker = CancellingWorker {
            cancel_at: 10,
            token: token.clone(),
            processed: processed.clone(),
        };
        let options = BackfillOptions {
            order,
            ..Default::default()
        };
        let executor = BackfillExecutor::with_source(Box::new(TestSource), worker, options, token);
        let last_processed = timeout(Duration::from_secs(30), executor.run(0..=20))
            .await
            .expect("the backfill did not stop")
            .unwrap();

        // With one worker the checkpoint in progress is finished, and none after it is started.
        let expected: Vec<_> = if order.is_descending() {
            (10..=20).rev().collect()
        } else {
            (0..=10).collect()
        };
        assert_eq!(*processed.lock().unwrap(), expected);
        assert_eq!(last_processed, Some(10));
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending)]
    #[case::descending(IngestionOrder::Descending)]
    #[tokio::test]
    async fn reports_the_end_of_the_unbroken_run_when_several_workers_are_cancelled(
        #[case] order: IngestionOrder,
    ) {
        let token = CancellationToken::new();
        let processed = Arc::new(Mutex::new(vec![]));
        let worker = CancellingWorker {
            cancel_at: 100,
            token: token.clone(),
            processed: processed.clone(),
        };
        let options = BackfillOptions::default()
            .with_order(order)
            .with_worker_concurrency(NonZeroUsize::new(4).unwrap());
        let executor = BackfillExecutor::with_source(Box::new(TestSource), worker, options, token);
        let last_processed = timeout(Duration::from_secs(30), executor.run(0..=200))
            .await
            .expect("the backfill did not stop")
            .unwrap()
            .expect("some checkpoints are processed before the cancel");

        let processed = processed.lock().unwrap();
        let mut in_order = (0..=200).collect::<Vec<CheckpointSequenceNumber>>();
        if order.is_descending() {
            in_order.reverse();
        }
        let reported_at = in_order
            .iter()
            .position(|checkpoint| *checkpoint == last_processed)
            .unwrap();
        // Every checkpoint up to the reported one is processed, without a gap.
        for checkpoint in &in_order[..=reported_at] {
            assert!(
                processed.contains(checkpoint),
                "checkpoint {checkpoint} comes before the reported {last_processed} but was not processed"
            );
        }
        // The run of processed checkpoints ends at the reported one.
        if let Some(next) = in_order.get(reported_at + 1) {
            assert!(
                !processed.contains(next),
                "checkpoint {next} was processed but the report stopped at {last_processed}"
            );
        }
    }

    /// How a `FaultySource` fails.
    enum Fault {
        /// The stream cannot be opened.
        CannotOpen,
        /// The stream is never opened.
        NeverOpens,
        /// The stream leaves out checkpoint 18.
        Skips,
        /// The stream ends before checkpoint 18.
        EndsEarly,
        /// The stream returns an error in place of checkpoint 18.
        Fails,
        /// The stream never returns checkpoint 18.
        Hangs,
    }

    /// Serves any range and fails at checkpoint 18 in the given way. With `Fault::CannotOpen` and
    /// `Fault::NeverOpens` it serves nothing.
    struct FaultySource(Fault);

    #[async_trait]
    impl BackfillSource for FaultySource {
        async fn checkpoints(
            &self,
            range: RangeInclusive<CheckpointSequenceNumber>,
            order: IngestionOrder,
        ) -> IngestionResult<BoxStream<'_, IngestionResult<CheckpointData>>> {
            let mut sequence_numbers = range.collect::<Vec<_>>();
            if order.is_descending() {
                sequence_numbers.reverse();
            }
            let numbers = futures::stream::iter(sequence_numbers);
            let is_not_18 =
                |number: &CheckpointSequenceNumber| futures::future::ready(*number != 18);
            let checkpoint = |number| Ok(mock_checkpoint_data_with_opt(number, 0, vec![]));
            let failure = || IngestionError::HistoryRead("the store failed".into());
            Ok(match self.0 {
                Fault::CannotOpen => return Err(failure()),
                Fault::NeverOpens => return futures::future::pending().await,
                Fault::Skips => numbers.filter(is_not_18).map(checkpoint).boxed(),
                Fault::EndsEarly => numbers.take_while(is_not_18).map(checkpoint).boxed(),
                Fault::Fails => numbers
                    .take_while(is_not_18)
                    .map(checkpoint)
                    .chain(futures::stream::once(futures::future::ready(
                        Err(failure()),
                    )))
                    .boxed(),
                Fault::Hangs => numbers
                    .take_while(is_not_18)
                    .map(checkpoint)
                    .chain(futures::stream::pending())
                    .boxed(),
            })
        }
    }

    #[rstest]
    #[case::cannot_open_ascending(
        Fault::CannotOpen,
        IngestionOrder::Ascending,
        "reading historical data failed: `the store failed`"
    )]
    #[case::cannot_open_descending(
        Fault::CannotOpen,
        IngestionOrder::Descending,
        "reading historical data failed: `the store failed`"
    )]
    #[case::skips_ascending(
        Fault::Skips,
        IngestionOrder::Ascending,
        "checkpoint verification failed: `expected checkpoint 18, the store returned 19`"
    )]
    #[case::skips_descending(
        Fault::Skips,
        IngestionOrder::Descending,
        "checkpoint verification failed: `expected checkpoint 18, the store returned 17`"
    )]
    #[case::ends_early_ascending(
        Fault::EndsEarly,
        IngestionOrder::Ascending,
        "checkpoint verification failed: `the store did not return checkpoints 18..=20`"
    )]
    #[case::ends_early_descending(
        Fault::EndsEarly,
        IngestionOrder::Descending,
        "checkpoint verification failed: `the store did not return checkpoints 0..=18`"
    )]
    #[case::fails_ascending(
        Fault::Fails,
        IngestionOrder::Ascending,
        "reading historical data failed: `the store failed`"
    )]
    #[case::fails_descending(
        Fault::Fails,
        IngestionOrder::Descending,
        "reading historical data failed: `the store failed`"
    )]
    #[tokio::test]
    async fn returns_an_error_for_a_faulty_store(
        #[case] fault: Fault,
        #[case] order: IngestionOrder,
        #[case] expected_error: &str,
    ) {
        let err = run_backfill(order, FaultySource(fault), TestWorker)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), expected_error);
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending, 17)]
    #[case::descending(IngestionOrder::Descending, 19)]
    #[tokio::test]
    async fn waits_for_the_caller_when_the_store_stops_answering(
        #[case] order: IngestionOrder,
        #[case] last_before_the_hang: CheckpointSequenceNumber,
    ) {
        let token = CancellationToken::new();
        let processed = Arc::new(Mutex::new(vec![]));
        // The store never returns checkpoint 18, so the run has nothing left to do after this
        // checkpoint and only the cancel can end it.
        let worker = CancellingWorker {
            cancel_at: last_before_the_hang,
            token: token.clone(),
            processed: processed.clone(),
        };
        let options = BackfillOptions {
            order,
            ..Default::default()
        };
        let executor = BackfillExecutor::with_source(
            Box::new(FaultySource(Fault::Hangs)),
            worker,
            options,
            token,
        );
        let last_processed = timeout(Duration::from_secs(30), executor.run(0..=20))
            .await
            .expect("the backfill did not stop")
            .unwrap();

        assert_eq!(last_processed, Some(last_before_the_hang));
    }

    /// Fails every commit.
    struct FailingReducer;

    #[async_trait]
    impl Reducer<TestWorker> for FailingReducer {
        async fn commit(&self, _batch: &[CheckpointSequenceNumber]) -> Result<(), IngestionError> {
            Err(IngestionError::Reducer("the reducer failed".into()))
        }
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending, 0)]
    #[case::descending(IngestionOrder::Descending, 20)]
    #[tokio::test]
    async fn says_that_nothing_was_processed_when_the_reducer_exhausts_its_retries(
        #[case] order: IngestionOrder,
        #[case] first: CheckpointSequenceNumber,
    ) {
        // The pool reports a checkpoint only after its commit, so no checkpoint counts as
        // processed here.
        let options = BackfillOptions {
            order,
            backoff: ExponentialBackoff {
                initial_interval: Duration::from_millis(1),
                max_elapsed_time: Some(Duration::from_millis(50)),
                ..Default::default()
            },
            ..Default::default()
        };
        let executor = BackfillExecutor::with_source_and_reducer(
            Box::new(TestSource),
            TestWorker,
            options,
            CancellationToken::new(),
            FailingReducer,
        );
        let err = timeout(Duration::from_secs(30), executor.run(0..=20))
            .await
            .expect("the backfill did not finish")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "worker pool shutdown error: `stopped before checkpoint {first} of 0..=20 was processed`"
            )
        );
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending, 20)]
    #[case::descending(IngestionOrder::Descending, 0)]
    #[tokio::test]
    async fn returns_the_last_checkpoint_of_a_run_without_a_reducer(
        #[case] order: IngestionOrder,
        #[case] last: CheckpointSequenceNumber,
    ) {
        let last_processed = run_backfill(order, TestSource, TestWorker).await.unwrap();
        assert_eq!(last_processed, Some(last));
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending)]
    #[case::descending(IngestionOrder::Descending)]
    #[tokio::test]
    async fn returns_none_for_an_empty_range(#[case] order: IngestionOrder) {
        let executor = BackfillExecutor::with_source(
            Box::new(TestSource),
            TestWorker,
            BackfillOptions::default().with_order(order),
            CancellationToken::new(),
        );
        let last_processed = executor.run(RangeInclusive::new(1, 0)).await.unwrap();
        assert_eq!(last_processed, None);
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending)]
    #[case::descending(IngestionOrder::Descending)]
    #[tokio::test]
    async fn returns_none_when_the_caller_cancelled_before_the_run(#[case] order: IngestionOrder) {
        let token = CancellationToken::new();
        token.cancel();
        let executor = BackfillExecutor::with_source(
            Box::new(TestSource),
            TestWorker,
            BackfillOptions::default().with_order(order),
            token,
        );
        let last_processed = timeout(Duration::from_secs(30), executor.run(0..=20))
            .await
            .expect("the backfill did not stop")
            .unwrap();
        assert_eq!(last_processed, None);
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending)]
    #[case::descending(IngestionOrder::Descending)]
    #[tokio::test]
    async fn returns_none_when_the_caller_cancels_while_the_store_is_opened(
        #[case] order: IngestionOrder,
    ) {
        let token = CancellationToken::new();
        let executor = BackfillExecutor::with_source(
            Box::new(FaultySource(Fault::NeverOpens)),
            TestWorker,
            BackfillOptions::default().with_order(order),
            token.clone(),
        );
        // The run is polled first and waits for the store, then the token is cancelled.
        let (last_processed, ()) = tokio::join!(
            biased;
            timeout(Duration::from_secs(30), executor.run(0..=20)),
            async { token.cancel() },
        );
        assert_eq!(
            last_processed.expect("the backfill did not stop").unwrap(),
            None
        );
    }

    /// Serves any range. It fails when it is asked for a checkpoint while as many as may be in
    /// progress are returned and not processed yet.
    struct LimitCheckingSource {
        returned: AtomicU64,
        processed: Arc<AtomicU64>,
        limit_reached: Arc<Notify>,
    }

    #[async_trait]
    impl BackfillSource for LimitCheckingSource {
        async fn checkpoints(
            &self,
            range: RangeInclusive<CheckpointSequenceNumber>,
            order: IngestionOrder,
        ) -> IngestionResult<BoxStream<'_, IngestionResult<CheckpointData>>> {
            let mut sequence_numbers = range.collect::<Vec<_>>();
            if order.is_descending() {
                sequence_numbers.reverse();
            }
            // One mock is built and copied, since building thousands of them takes seconds.
            let mock = mock_checkpoint_data_with_opt(0, 0, vec![]);
            Ok(futures::stream::iter(sequence_numbers)
                .map(move |sequence_number| {
                    let limit = MAX_CHECKPOINTS_IN_PROGRESS as u64;
                    let returned = self.returned.load(Ordering::SeqCst);
                    let in_progress = returned - self.processed.load(Ordering::SeqCst);
                    if in_progress >= limit {
                        return Err(IngestionError::HistoryRead(format!(
                            "asked for a checkpoint while {in_progress} are in progress"
                        )));
                    }
                    self.returned.store(returned + 1, Ordering::SeqCst);
                    if returned + 1 == limit {
                        self.limit_reached.notify_one();
                    }
                    let mut checkpoint = mock.clone();
                    checkpoint
                        .checkpoint_summary
                        .data_mut_for_testing()
                        .sequence_number = sequence_number;
                    Ok(checkpoint)
                })
                .boxed())
        }
    }

    /// Counts the processed checkpoints. It holds the given checkpoint until the store has
    /// returned as many checkpoints as may be in progress.
    struct HoldingWorker {
        hold: CheckpointSequenceNumber,
        limit_reached: Arc<Notify>,
        processed: Arc<AtomicU64>,
    }

    #[async_trait]
    impl Worker for HoldingWorker {
        type Message = ();
        type Error = IngestionError;

        async fn process_checkpoint(
            &self,
            checkpoint: Arc<CheckpointData>,
        ) -> Result<Self::Message, Self::Error> {
            if checkpoint.checkpoint_summary.sequence_number == self.hold {
                self.limit_reached.notified().await;
            }
            self.processed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending)]
    #[case::descending(IngestionOrder::Descending)]
    #[tokio::test]
    async fn pulls_no_more_checkpoints_than_may_be_in_progress(#[case] order: IngestionOrder) {
        // 100 checkpoints more than may be in progress, so a broken limit has more to pull.
        let highest = MAX_CHECKPOINTS_IN_PROGRESS as u64 + 99;
        let (first, last) = if order.is_descending() {
            (highest, 0)
        } else {
            (0, highest)
        };
        let processed = Arc::new(AtomicU64::new(0));
        let limit_reached = Arc::new(Notify::new());
        let source = LimitCheckingSource {
            returned: AtomicU64::new(0),
            processed: processed.clone(),
            limit_reached: limit_reached.clone(),
        };
        let worker = HoldingWorker {
            hold: first,
            limit_reached,
            processed,
        };
        let executor = BackfillExecutor::with_source(
            Box::new(source),
            worker,
            BackfillOptions::default().with_order(order),
            CancellationToken::new(),
        );
        // A run that pulled fewer than the limit leaves the worker waiting until this timeout.
        let last_processed = timeout(Duration::from_secs(60), executor.run(0..=highest))
            .await
            .expect("the backfill did not finish")
            // The store returns an error when it is asked for more than may be in progress.
            .unwrap();

        // Once the first checkpoint was released the rest was ingested, so the limit only pauses
        // the pulling.
        assert_eq!(last_processed, Some(last));
    }

    #[rstest]
    #[case::inside_the_files_ascending(IngestionOrder::Ascending, 1..=2, vec![1, 2])]
    #[case::inside_the_files_descending(IngestionOrder::Descending, 1..=2, vec![2, 1])]
    #[case::whole_archive_ascending(IngestionOrder::Ascending, 0..=3, vec![0, 1, 2, 3])]
    #[case::whole_archive_descending(IngestionOrder::Descending, 0..=3, vec![3, 2, 1, 0])]
    #[tokio::test]
    async fn commits_a_range_of_a_history_archive_in_the_requested_order(
        #[case] order: IngestionOrder,
        #[case] range: RangeInclusive<CheckpointSequenceNumber>,
        #[case] expected: Vec<CheckpointSequenceNumber>,
    ) {
        let archive = write_history_archive(false);
        let committed = Arc::new(Mutex::new(vec![]));
        let executor = BackfillExecutor::new_with_reducer(
            RemoteUrl::HybridHistoricalStore {
                historical_url: format!("file://{}", archive.path().display()),
                live_url: None,
            },
            TestWorker,
            BackfillOptions::default().with_order(order),
            CancellationToken::new(),
            TestReducer(committed.clone()),
        )
        .unwrap();
        let last = timeout(Duration::from_secs(30), executor.run(range))
            .await
            .expect("the backfill did not finish")
            .unwrap();

        assert_eq!(last, expected.last().copied());
        assert_eq!(*committed.lock().unwrap(), expected);
    }

    #[rstest]
    #[case::ascending(IngestionOrder::Ascending)]
    #[case::descending(IngestionOrder::Descending)]
    #[tokio::test]
    async fn returns_an_error_for_a_range_past_the_end_of_a_history_archive(
        #[case] order: IngestionOrder,
    ) {
        let archive = write_history_archive(false);
        let executor = BackfillExecutor::new(
            RemoteUrl::HybridHistoricalStore {
                historical_url: format!("file://{}", archive.path().display()),
                live_url: None,
            },
            TestWorker,
            BackfillOptions::default().with_order(order),
            CancellationToken::new(),
        )
        .unwrap();
        let err = timeout(Duration::from_secs(30), executor.run(0..=4))
            .await
            .expect("the backfill did not finish")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "reading historical data failed: `checkpoints 0..=4 are not all stored, the historical store holds 0..4`"
        );
    }
}
