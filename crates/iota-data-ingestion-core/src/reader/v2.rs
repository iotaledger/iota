// Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    iter::Peekable,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use backoff::backoff::Backoff;
use futures::{StreamExt, TryStreamExt};
use iota_config::object_storage_config::{ObjectStoreConfig, ObjectStoreType};
use iota_grpc_client::GrpcClient;
use iota_metrics::spawn_monitored_task;
use iota_types::{
    full_checkpoint_content::CheckpointData, messages_checkpoint::CheckpointSequenceNumber,
};
use object_store::ObjectStore;
use serde::{Deserialize, Serialize};
use tap::Pipe;
use tokio::{
    sync::{Mutex, mpsc, watch},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

#[cfg(not(target_os = "macos"))]
use crate::reader::fetch::init_watcher;
use crate::{
    IngestionError, IngestionResult, MAX_CHECKPOINTS_IN_PROGRESS,
    config::CheckpointReaderConfigExt,
    create_remote_store_client,
    history::{
        manifest::FileMetadata,
        reader::{HistoricalReader, HistoricalReaderConfig},
    },
    reader::{
        ReaderOptions,
        common::DataLimiter,
        fetch::{
            GRPC_MAX_DECODING_MESSAGE_SIZE_BYTES, LocalCheckpoints, LocalRead, ReadSource,
            fetch_from_object_store,
        },
        filters::fullnode::TransactionFilter,
    },
};

/// Available sources for checkpoint streams supported by the ingestion
/// framework.
///
/// This enum represents the different types of remote sources from which
/// checkpoint data can be fetched. Each variant corresponds to a supported
/// backend or combination of backends for checkpoint retrieval.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RemoteUrl {
    /// The URL to the Fullnode server that exposes
    /// checkpoint data streaming through gRPC.
    ///
    /// # Example
    /// ```text
    /// "http://127.0.0.1:50051"
    /// ```
    Fullnode(String),
    /// A hybrid source combining historical object store and optional live
    /// object store.
    HybridHistoricalStore {
        /// The URL path to the historical object store that contains `*.chk`,
        /// `*.sum` & `MANIFEST` files.
        ///
        /// # Example
        /// ```text
        /// "https://checkpoints.mainnet.iota.cafe/ingestion/historical"
        /// ```
        historical_url: String,
        /// The URL path to the live object store that contains `*.chk`
        /// checkpoint files.
        ///
        /// # Example
        /// ```text
        /// "https://checkpoints.mainnet.iota.cafe/ingestion/live"
        /// ```
        live_url: Option<String>,
    },
}

/// Represents a remote backend for checkpoint data retrieval.
///
/// This enum encapsulates the supported remote storage mechanisms that can be
/// used by the ingestion framework to fetch checkpoint data. Each variant
/// corresponds to a different type of remote source.
enum RemoteStore {
    Fullnode(GrpcClient),
    HybridHistoricalStore {
        historical: HistoricalReader,
        live: Option<Box<dyn ObjectStore>>,
    },
}

impl RemoteStore {
    async fn new(
        remote_url: RemoteUrl,
        batch_size: usize,
        timeout_secs: u64,
    ) -> IngestionResult<Self> {
        let store = match remote_url {
            RemoteUrl::Fullnode(ref url) => {
                let grpc_client = GrpcClient::new(url).map(|client| {
                    client.with_max_decoding_message_size(GRPC_MAX_DECODING_MESSAGE_SIZE_BYTES)
                })?;
                RemoteStore::Fullnode(grpc_client)
            }
            RemoteUrl::HybridHistoricalStore {
                historical_url,
                live_url,
            } => {
                let remote_store_config = if let Some(dir) = historical_url.strip_prefix("file://")
                {
                    ObjectStoreConfig {
                        object_store: Some(ObjectStoreType::File),
                        directory: Some(PathBuf::from(dir)),
                        ..Default::default()
                    }
                } else {
                    ObjectStoreConfig {
                        object_store: Some(ObjectStoreType::S3),
                        object_store_connection_limit: 20,
                        aws_endpoint: Some(historical_url),
                        aws_virtual_hosted_style_request: true,
                        no_sign_request: true,
                        ..Default::default()
                    }
                };
                let config = HistoricalReaderConfig {
                    download_concurrency: NonZeroUsize::new(batch_size)
                        .expect("batch size must be greater than zero"),
                    remote_store_config,
                };
                let historical = HistoricalReader::new(config)
                    .inspect_err(|e| error!("unable to instantiate historical reader: {e}"))?;

                let live = live_url
                    .map(|url| create_remote_store_client(url, Default::default(), timeout_secs))
                    .transpose()?;

                RemoteStore::HybridHistoricalStore { historical, live }
            }
        };
        Ok(store)
    }
}

/// Configuration options to control the behavior of a checkpoint
/// reader.
#[derive(Default, Clone)]
pub struct CheckpointReaderConfig {
    /// Config the checkpoint reader behavior for downloading new checkpoints.
    pub reader_options: ReaderOptions,
    /// Local path for checkpoint ingestion. If not provided, checkpoints will
    /// be ingested from a temporary directory.
    pub ingestion_path: Option<PathBuf>,
    /// Remote source for checkpoint data stream.
    pub remote_store_url: Option<RemoteUrl>,
}

/// Internal actor responsible for reading and streaming checkpoints.
///
/// `CheckpointReaderActor` is the core background task that manages the logic
/// for fetching, batching, and streaming checkpoint data from local or remote
/// sources. It handles checkpoint discovery, garbage collection signals, and
/// coordinates with remote fetchers as needed.
///
/// This struct is intended to be run as an asynchronous task and is not
/// typically interacted with directly. Instead, users should use
/// [`CheckpointReader`], which provides a safe and ergonomic API for
/// interacting with the running actor, such as receiving checkpoints, sending
/// GC signals, or triggering shutdown.
///
/// # Responsibilities
/// - Periodically scans for new checkpoints from configured sources.
/// - Streams checkpoints to consumers via channels.
/// - Handles garbage collection signals to prune processed checkpoints.
/// - Coordinates with remote fetchers for batch downloads and retries.
///
/// # Usage
/// Users should not construct or manage `CheckpointReader` directly. Instead,
/// use [`CheckpointReader::new`] to spawn the actor and obtain a handle
/// for interaction.
struct CheckpointReaderActor {
    /// Filesystem path to the local checkpoint directory.
    path: PathBuf,
    /// Start fetch from the current checkpoint sequence.
    current_checkpoint_number: CheckpointSequenceNumber,
    /// Keeps tracks the last processed checkpoint sequence number, used to
    /// delete checkpoint files from ingestion path.
    last_pruned_watermark: CheckpointSequenceNumber,
    /// Channel for sending checkpoints to WorkerPools.
    checkpoint_tx: mpsc::Sender<Arc<CheckpointData>>,
    /// Receives the latest garbage collection (GC) signal to prune checkpoint files below
    /// the specified watermark.
    gc_signal_rx: watch::Receiver<CheckpointSequenceNumber>,
    /// Remote checkpoint reader for fetching checkpoints from the network.
    remote_store: Option<Arc<RemoteStore>>,
    /// Shutdown signal for the actor.
    token: CancellationToken,
    /// Configures the behavior of the checkpoint reader.
    reader_options: ReaderOptions,
    /// Limit the amount of downloaded checkpoints held in memory to avoid OOM.
    data_limiter: DataLimiter,
    /// Filter applied to transactions within a checkpoint.
    fullnode_transaction_filter: Option<TransactionFilter>,
    /// Downloaded historical file that has not been relayed completely.
    in_flight_historical: Option<Mutex<HistoricalFile>>,
}

/// A downloaded historical checkpoint file, with the checkpoints that the reader did not send yet.
struct HistoricalFile {
    /// Checkpoints of the file that the reader did not send yet.
    checkpoints: Peekable<Box<dyn Iterator<Item = CheckpointData> + Send>>,
    /// Metadata of the file from the manifest.
    metadata: FileMetadata,
}

impl LocalRead for CheckpointReaderActor {
    fn exceeds_capacity(&self, checkpoint_number: CheckpointSequenceNumber) -> bool {
        ((MAX_CHECKPOINTS_IN_PROGRESS as u64 + self.last_pruned_watermark) <= checkpoint_number)
            || self.data_limiter.exceeds()
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn current_checkpoint_number(&self) -> CheckpointSequenceNumber {
        self.current_checkpoint_number
    }

    fn update_last_pruned_watermark(&mut self, watermark: CheckpointSequenceNumber) {
        self.last_pruned_watermark = watermark;
    }
}

impl CheckpointReaderActor {
    fn should_fetch_from_remote(&self, checkpoints: &LocalCheckpoints) -> bool {
        self.remote_store.is_some() && checkpoints.is_empty()
    }

    /// Verifies that the current checkpoint number in the reader
    /// matches the next checkpoint number from the source.
    ///
    /// # Errors
    ///
    /// Fails if the two values don't match.
    fn verify_current_checkpoint_number(&self, next_from_source: u64) -> IngestionResult<()> {
        if next_from_source != self.current_checkpoint_number {
            return Err(IngestionError::Verification(format!(
                "expected checkpoint {}, the remote source sent {next_from_source}",
                self.current_checkpoint_number
            )));
        }
        Ok(())
    }

    /// Sends the checkpoints of a historical file to the channel, from the current checkpoint
    /// number to the end of the file.
    ///
    /// # Errors
    ///
    /// Fails if the file does not give the checkpoint that the reader expects next, or if the
    /// capacity is full. Also fails if a checkpoint cannot go to the channel, or if the file ends
    /// at a checkpoint that doesn't match the last expected checkpoint as recorded in its metadata.
    ///
    /// After a failure, `file` keeps the checkpoints that the reader did not send. The exception
    /// is a checkpoint that cannot go to the channel.
    async fn relay_historical_file(&mut self, file: &mut HistoricalFile) -> IngestionResult<()> {
        let HistoricalFile {
            checkpoints,
            metadata,
        } = file;
        while checkpoints
            .next_if(|checkpoint| {
                checkpoint.checkpoint_summary.sequence_number < self.current_checkpoint_number
            })
            .is_some()
        {}

        while let Some(checkpoint) = checkpoints.peek() {
            self.verify_current_checkpoint_number(checkpoint.checkpoint_summary.sequence_number)?;
            let Some(checkpoint) =
                checkpoints.next_if(|_| !self.exceeds_capacity(self.current_checkpoint_number))
            else {
                return Err(IngestionError::MaxCheckpointsCapacityReached);
            };
            let size = bcs::serialized_size(&checkpoint)?;
            self.data_limiter.add(&checkpoint, size);
            self.send_checkpoint_to_channel(Arc::new(checkpoint))
                .await?;
        }

        if self.current_checkpoint_number != metadata.checkpoint_seq_range.end {
            return Err(IngestionError::HistoryRead(format!(
                "checkpoint file {} does not end at the last expected checkpoint {}",
                metadata.file_path(),
                metadata.checkpoint_seq_range.end.saturating_sub(1),
            )));
        }
        Ok(())
    }

    /// Fetches checkpoints from the historical object store and streams them to
    /// a channel.
    ///
    /// If a previous call stopped on full capacity while reading a file, this call
    /// first sends the rest of that file, and does not download it again.
    async fn relay_from_historical(
        &mut self,
        historical_reader: &HistoricalReader,
    ) -> IngestionResult<()> {
        if let Some(mut in_flight) = self.in_flight_historical.take() {
            let file = in_flight.get_mut();
            // Reading local checkpoint files can move the current checkpoint number
            // past the end of the file.
            if self.current_checkpoint_number < file.metadata.checkpoint_seq_range.end {
                self.relay_historical_file(file).await.inspect_err(|e| {
                    if matches!(e, IngestionError::MaxCheckpointsCapacityReached) {
                        self.in_flight_historical = Some(in_flight);
                    }
                })?;
            }
        }
        // Only sync the manifest when needed to avoid unnecessary network calls.
        // If the requested checkpoint is beyond what's currently available in our
        // cached manifest, we need to refresh it to check for newer checkpoints.
        if self.current_checkpoint_number > historical_reader.latest_available_checkpoint().await? {
            timeout(
                Duration::from_secs(self.reader_options.timeout_secs),
                historical_reader.sync_manifest_once(),
            )
            .await
            .map_err(|_| {
                IngestionError::HistoryRead("reading manifest exceeded the timeout".into())
            })??;

            // Verify the requested checkpoint is now available after the manifest refresh.
            // If it's still not available, the checkpoint hasn't been published yet.
            if self.current_checkpoint_number
                > historical_reader.latest_available_checkpoint().await?
            {
                return Err(IngestionError::CheckpointNotAvailableYet);
            }
        }

        let manifest = historical_reader.get_manifest().await;

        let files = historical_reader.verify_and_get_manifest_files(manifest)?;

        let start_index = match files.binary_search_by_key(&self.current_checkpoint_number, |s| {
            s.checkpoint_seq_range.start
        }) {
            Ok(index) => index,
            Err(index) => index - 1,
        };

        for metadata in files
            .into_iter()
            .enumerate()
            .filter_map(|(index, metadata)| (index >= start_index).then_some(metadata))
        {
            // We check capacity before downloading the file, to avoid the operation
            // on full capacity.
            if self.exceeds_capacity(self.current_checkpoint_number) {
                return Err(IngestionError::MaxCheckpointsCapacityReached);
            }

            let checkpoints = timeout(
                Duration::from_secs(self.reader_options.timeout_secs),
                historical_reader.iter_for_file(metadata.file_path()),
            )
            .await
            .map_err(|_| {
                IngestionError::HistoryRead(format!(
                    "reading checkpoint {} exceeded the timeout",
                    metadata.file_path()
                ))
            })??;
            let checkpoints: Box<dyn Iterator<Item = CheckpointData> + Send> =
                Box::new(checkpoints);
            let mut in_flight = HistoricalFile {
                checkpoints: checkpoints.peekable(),
                metadata,
            };

            self.relay_historical_file(&mut in_flight)
                .await
                .inspect_err(|e| {
                    if matches!(e, IngestionError::MaxCheckpointsCapacityReached) {
                        self.in_flight_historical = Some(Mutex::new(in_flight));
                    }
                })?;
        }

        Ok(())
    }

    /// Fetches checkpoints from the live object store and streams them to a
    /// channel.
    async fn relay_from_live(
        &mut self,
        batch_size: usize,
        live: &dyn ObjectStore,
    ) -> IngestionResult<()> {
        let mut checkpoint_stream = (self.current_checkpoint_number..u64::MAX)
            .map(|checkpoint_number| fetch_from_object_store(live, checkpoint_number))
            .pipe(futures::stream::iter)
            .buffered(batch_size);
        while let Some((checkpoint, size)) = self
            .token
            .run_until_cancelled(checkpoint_stream.try_next())
            .await
            .transpose()?
            .flatten()
        {
            self.send_remote_checkpoint_with_capacity_check(checkpoint, size)
                .await?;
        }
        Ok(())
    }

    /// Fetches checkpoints from the fullnode through a gRPC streaming
    /// connection and streams them to a channel.
    async fn relay_from_fullnode(&mut self, client: &mut GrpcClient) -> IngestionResult<()> {
        let mut query = client
            .checkpoints_stream()
            .start_sequence_number(self.current_checkpoint_number)
            .read_mask(iota_grpc_client::CHECKPOINT_RESPONSE_CHECKPOINT_DATA);
        if let Some(filter) = self.fullnode_transaction_filter.clone() {
            query = query.transactions_filter(filter.into());
        }
        let mut checkpoints_stream = query
            .await
            .map_err(|e| {
                IngestionError::Grpc(format!("failed to initialize the checkpoint stream: {e}"))
            })?
            .into_inner();

        while let Some(grpc_checkpoint) = self
            .token
            .run_until_cancelled(checkpoints_stream.try_next())
            .await
            .transpose()?
            .flatten()
        {
            let checkpoint = grpc_checkpoint.checkpoint_data()?.try_into()?;
            let size = bcs::serialized_size(&checkpoint)?;
            self.send_remote_checkpoint_with_capacity_check(Arc::new(checkpoint), size)
                .await?;
        }

        Ok(())
    }

    /// Fetches remote checkpoints from the remote store and streams them to the
    /// channel.
    ///
    /// For every successfully fetched checkpoint, this function updates the
    /// current checkpoint number and the data limiter. If an error occurs while
    /// fetching a checkpoint, the function returns immediately with that error.
    async fn fetch_and_send_to_channel(&mut self) -> IngestionResult<()> {
        let Some(remote_store) = self.remote_store.as_ref().map(Arc::clone) else {
            return Ok(());
        };
        let batch_size = self.reader_options.batch_size;
        match remote_store.as_ref() {
            RemoteStore::Fullnode(client) => {
                self.relay_from_fullnode(&mut client.clone()).await?;
            }
            RemoteStore::HybridHistoricalStore { historical, live } => {
                if let Some(Err(err)) = self
                    .token
                    .clone()
                    .run_until_cancelled(self.relay_from_historical(historical))
                    .await
                {
                    if matches!(err, IngestionError::CheckpointNotAvailableYet) {
                        let live = live.as_ref().ok_or(err)?;
                        return self.relay_from_live(batch_size, live).await;
                    }
                    return Err(err);
                }
            }
        };
        Ok(())
    }

    /// Fetches and sends checkpoints to the channel with retry logic.
    ///
    /// Uses an exponential backoff strategy to retry failed requests.
    async fn fetch_and_send_to_channel_with_retry(&mut self) {
        let mut backoff = backoff::ExponentialBackoff::default();
        backoff.max_elapsed_time = Some(Duration::from_secs(60));
        backoff.initial_interval = Duration::from_millis(100);
        backoff.current_interval = backoff.initial_interval;
        backoff.multiplier = 1.0;

        loop {
            match self.fetch_and_send_to_channel().await {
                Ok(_) => break,
                Err(IngestionError::MaxCheckpointsCapacityReached) => break,
                Err(IngestionError::CheckpointNotAvailableYet) => {
                    break debug!("historical reader does not have the requested checkpoint yet");
                }
                Err(err) => match backoff.next_backoff() {
                    Some(duration) => {
                        if !err.to_string().to_lowercase().contains("not found") {
                            debug!(
                                "remote reader retry in {} ms. Error is {err:?}",
                                duration.as_millis(),
                            );
                        }
                        if self
                            .token
                            .run_until_cancelled(tokio::time::sleep(duration))
                            .await
                            .is_none()
                        {
                            break;
                        }
                    }
                    None => {
                        break error!("remote reader transient error {err:?}");
                    }
                },
            }
        }
    }

    /// Attempts to send a remote checkpoint to the channel and registers it with the data limiter.
    ///
    /// The sequence number of the received checkpoint must match the one the reader expects next.
    /// The reader advances its current checkpoint number by one for every checkpoint it sends, so
    /// this keeps the checkpoints it sends in order and without gaps.
    ///
    /// # Errors
    ///
    /// - [`IngestionError::Verification`] if the checkpoint's sequence number is not the one the
    ///   reader expects next.
    /// - [`IngestionError::MaxCheckpointsCapacityReached`] if the capacity limit is exceeded.
    /// - [`IngestionError::Channel`] if the receiver channel is closed.
    async fn send_remote_checkpoint_with_capacity_check(
        &mut self,
        checkpoint: Arc<CheckpointData>,
        size: usize,
    ) -> IngestionResult<()> {
        let sequence_number = checkpoint.checkpoint_summary.sequence_number;
        self.verify_current_checkpoint_number(sequence_number)?;
        if self.exceeds_capacity(sequence_number) {
            return Err(IngestionError::MaxCheckpointsCapacityReached);
        }
        self.data_limiter.add(&checkpoint, size);
        self.send_checkpoint_to_channel(checkpoint).await
    }

    /// Sends a batch of local checkpoints to the channel in order.
    ///
    /// # Errors
    ///
    /// Fails if sending to the channel fails.
    async fn send_local_checkpoints_to_channel(
        &mut self,
        checkpoints: LocalCheckpoints,
    ) -> IngestionResult<()> {
        for checkpoint in checkpoints.into_iter() {
            self.send_checkpoint_to_channel(checkpoint).await?;
        }
        Ok(())
    }

    /// Sends a single checkpoint to the channel and advances the current
    /// checkpoint number.
    async fn send_checkpoint_to_channel(
        &mut self,
        checkpoint: Arc<CheckpointData>,
    ) -> IngestionResult<()> {
        self.checkpoint_tx.send(checkpoint).await.map_err(|_| {
            IngestionError::Channel(
                "unable to send checkpoint to executor, receiver half closed".to_owned(),
            )
        })?;
        self.current_checkpoint_number += 1;
        Ok(())
    }

    /// Sync from either local or remote source new checkpoints to be processed
    /// by the executor.
    ///
    /// # Errors
    ///
    /// Fails if the local files can't be read or sending to the channel fails. Errors from a remote
    /// source are treated as transient, so they are retried and never returned.
    async fn sync(&mut self) -> IngestionResult<()> {
        let mut remote_source = ReadSource::Local;
        let checkpoints = self.read_local_files_with_retry().await?;
        let should_fetch_from_remote = self.should_fetch_from_remote(&checkpoints);

        if should_fetch_from_remote {
            remote_source = ReadSource::Remote;
            self.fetch_and_send_to_channel_with_retry().await;
        } else {
            self.send_local_checkpoints_to_channel(checkpoints).await?;
        }

        debug!(
            "Read from {remote_source}. Current checkpoint number: {}, pruning watermark: {}",
            self.current_checkpoint_number, self.last_pruned_watermark,
        );

        Ok(())
    }

    /// Run the main loop of the checkpoint reader actor.
    async fn run(mut self) {
        let (_inotify_tx, mut inotify_rx) = mpsc::channel::<()>(1);
        std::fs::create_dir_all(self.path()).expect("failed to create a directory");

        #[cfg(not(target_os = "macos"))]
        let _watcher = init_watcher(_inotify_tx, self.path());

        self.data_limiter.gc(self.last_pruned_watermark);
        self.gc_processed_files(self.last_pruned_watermark)
            .expect("failed to clean the directory");

        loop {
            tokio::select! {
                _ = self.token.cancelled() => break,
                Ok(()) = self.gc_signal_rx.changed() => {
                    let watermark = *self.gc_signal_rx.borrow_and_update();
                    self.data_limiter.gc(watermark);
                    self.gc_processed_files(watermark).expect("failed to clean the directory");
                }
                Ok(Some(_)) | Err(_) = timeout(Duration::from_millis(self.reader_options.tick_interval_ms), inotify_rx.recv())  => {
                    if let Err(err) = self.sync().await {
                        break error!("checkpoint reader stopped: {err}");
                    }
                }
            }
        }
    }
}

/// Public API for interacting with the checkpoint reader actor.
///
/// It provides methods to receive streamed checkpoints, send garbage collection
/// signals, and gracefully shut down the background checkpoint reading task.
/// Internally, it communicates with a [`CheckpointReaderActor`], which manages
/// the actual checkpoint fetching and streaming logic.
pub(crate) struct CheckpointReader {
    handle: JoinHandle<()>,
    gc_signal_tx: watch::Sender<CheckpointSequenceNumber>,
    checkpoint_rx: mpsc::Receiver<Arc<CheckpointData>>,
    token: CancellationToken,
}

impl CheckpointReader {
    pub(crate) async fn new(
        starting_checkpoint_number: CheckpointSequenceNumber,
        config: CheckpointReaderConfigExt,
    ) -> IngestionResult<Self> {
        if config.fullnode_transaction_filter.is_some()
            && !matches!(config.base.remote_store_url, Some(RemoteUrl::Fullnode(_)))
        {
            return Err(IngestionError::Unsupported(
                "filter is only supported on `RemoteUrl::Fullnode` connections".into(),
            ));
        }

        let (checkpoint_tx, checkpoint_rx) = mpsc::channel(MAX_CHECKPOINTS_IN_PROGRESS);
        let (gc_signal_tx, gc_signal_rx) = watch::channel(starting_checkpoint_number);

        let remote_store = if let Some(url) = config.base.remote_store_url {
            Some(Arc::new(
                RemoteStore::new(
                    url,
                    config.base.reader_options.batch_size,
                    config.base.reader_options.timeout_secs,
                )
                .await?,
            ))
        } else {
            None
        };

        let path = match config.base.ingestion_path {
            Some(p) => p,
            None => tempfile::tempdir()?.keep(),
        };
        let token = CancellationToken::new();
        let reader = CheckpointReaderActor {
            path,
            current_checkpoint_number: starting_checkpoint_number,
            last_pruned_watermark: starting_checkpoint_number,
            checkpoint_tx,
            gc_signal_rx,
            remote_store,
            token: token.clone(),
            data_limiter: DataLimiter::new(config.base.reader_options.data_limit),
            reader_options: config.base.reader_options,
            fullnode_transaction_filter: config.fullnode_transaction_filter,
            in_flight_historical: None,
        };

        let handle = spawn_monitored_task!(reader.run());

        Ok(Self {
            handle,
            gc_signal_tx,
            checkpoint_rx,
            token,
        })
    }

    /// Read downloaded checkpoints from the queue.
    pub(crate) async fn checkpoint(&mut self) -> Option<Arc<CheckpointData>> {
        self.checkpoint_rx.recv().await
    }

    /// Sends a garbage collection (GC) signal to the checkpoint reader.
    ///
    /// Transmits a watermark to the checkpoint reader, indicating that all
    /// checkpoints below this watermark can be safely pruned or cleaned up.
    /// The new watermark replaces the previous one.
    ///
    /// # Errors
    ///
    /// Returns [`IngestionError::Channel`] if the checkpoint reader task
    /// stopped.
    pub(crate) fn send_gc_signal(
        &self,
        watermark: CheckpointSequenceNumber,
    ) -> IngestionResult<()> {
        self.gc_signal_tx.send(watermark).map_err(|_| {
            IngestionError::Channel(
                "unable to send GC operation to checkpoint reader, receiver half closed".into(),
            )
        })
    }

    /// Gracefully shuts down the checkpoint reader task.
    ///
    /// It signals the background checkpoint reader actor to terminate, then
    /// awaits its completion. Any in-progress checkpoint reading or streaming
    /// operations will be stopped as part of the shutdown process.
    pub(crate) async fn shutdown(self) -> IngestionResult<()> {
        self.token.cancel();
        self.handle.await.map_err(|err| IngestionError::Shutdown {
            component: "checkpoint reader".into(),
            msg: err.to_string(),
        })
    }
}
