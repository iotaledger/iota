// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File},
    future::Future,
    io::Read,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use byteorder::{BigEndian, ByteOrder, ReadBytesExt};
use bytes::{Buf, Bytes};
use fastcrypto::hash::{HashFunction, MultisetHash, Sha3_256};
use futures::{
    StreamExt,
    future::{AbortRegistration, Abortable},
    stream::FuturesUnordered,
};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use integer_encoding::VarIntReader;
use iota_common::stream_ext::TrySpawnStreamExt;
use iota_config::object_storage_config::ObjectStoreConfig;
use iota_core::authority::authority_store_tables::{
    AuthorityPerpetualTables, LiveObject, SnapshotLiveObject,
};
use iota_sdk_types::{ObjectDigest, ObjectId, ObjectReference, Version};
use iota_storage::{
    blob::{Blob, BlobEncoding},
    compute_sha3_checksum,
    object_store::{
        ObjectStoreGetExt, ObjectStorePutExt,
        http::HttpDownloaderBuilder,
        util::{MANIFEST_FILENAME, RootManifest, copy_file, get_path, path_to_filesystem},
    },
};
use iota_types::{digests::ChainIdentifier, global_state_hash::GlobalStateHash};
use object_store::path::Path;
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    task::{JoinError, JoinSet},
};
use tracing::info;

use crate::{
    EPOCH_INFO_FILE_MAGIC, EpochInfo, FileMetadata, FileType, MAGIC_BYTES, MANIFEST_FILE_MAGIC,
    Manifest, OBJECT_FILE_MAGIC, OBJECT_ID_BYTES, OBJECT_REF_BYTES, REFERENCE_FILE_MAGIC,
    SEQUENCE_NUM_BYTES, SHA3_BYTES,
    download_limiter::DownloadLimiter,
    progress::{
        DEFAULT_DOWNLOAD_RETRY_TIMEOUT, DownloadProgressBar, FailedDownloadsInARow, ProgressTicker,
        ProgressUnit, copy_files_with_progress, fetch_total_bytes, get_single_file_with_progress,
        get_with_progress, is_permanent_download_error, println_or_log,
    },
    restore::Restore,
};

/// A downloaded object file: its bytes and metadata, and the sha3 digest of
/// its partition.
type DownloadedObjectFile = (Bytes, FileMetadata, [u8; 32]);

/// One object file to download.
struct ObjectFileDownload {
    bucket: u32,
    part_num: u32,
    file_metadata: FileMetadata,
    /// The download already failed once.
    is_second_attempt: bool,
}

/// Downloads one object file. Returns it with the sha3 digest of its
/// partition from `sha3_digests`.
///
/// # Panics
///
/// Panics if `sha3_digests` holds no digest for the partition.
async fn download_object_file(
    remote_object_store: Arc<dyn ObjectStoreGetExt>,
    file_path: Path,
    obj_progress: Arc<DownloadProgressBar>,
    sha3_digests: Arc<Mutex<DigestByBucketAndPartition>>,
    download: &ObjectFileDownload,
    retry_timeout: Duration,
    limiter: Arc<DownloadLimiter>,
) -> Result<DownloadedObjectFile> {
    let bytes = get_with_progress(
        &remote_object_store,
        &file_path,
        &obj_progress,
        retry_timeout,
        &limiter,
    )
    .await
    .with_context(|| format!("Failed to download object file {file_path}"))?;

    // Gets the sha3 digest of the partition
    let sha3_digest = *sha3_digests
        .lock()
        .await
        .get(&download.bucket)
        .expect("Bucket not in digest map")
        .get(&download.part_num)
        .expect("sha3 digest not in bucket map");
    Ok((bytes, download.file_metadata.clone(), sha3_digest))
}

/// Computes the state hash of the objects that one reference file lists.
/// Returns it with the number of these objects.
///
/// # Panics
///
/// Panics if the reference file cannot be opened or has a wrong magic header,
/// or if the computation is cancelled.
async fn compute_state_hash_of_ref_file(
    file_metadata: FileMetadata,
    local_staging_dir_root: PathBuf,
    epoch_dir: Path,
) -> (GlobalStateHash, u64) {
    let hashed = tokio::task::spawn_blocking(move || {
        let obj_digests = ObjectRefIter::new(&file_metadata, local_staging_dir_root, epoch_dir)
            .expect("Failed to create object ref iter")
            .map(|obj_ref| obj_ref.digest);
        let mut num_objects = 0u64;
        let mut state_hash = GlobalStateHash::default();
        state_hash.insert_all(obj_digests.inspect(|_| num_objects += 1));
        (state_hash, num_objects)
    })
    .await;
    match hashed {
        Ok(hashed) => hashed,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        // No completion is sent after this panic, so the restore fails. A
        // release build aborts the process.
        Err(e) => panic!("hashing a .ref file was cancelled: {e}"),
    }
}

/// Returns what a download task produced: the download and its result.
///
/// # Errors
///
/// Returns an error if the download task was cancelled.
///
/// # Panics
///
/// Panics if the download task panicked.
fn object_file_from_download_task(
    task_result: Result<(ObjectFileDownload, Result<DownloadedObjectFile>), JoinError>,
) -> Result<(ObjectFileDownload, Result<DownloadedObjectFile>)> {
    match task_result {
        Ok(download_and_result) => Ok(download_and_result),
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        // A cancelled download is an error: its partition would be missing.
        Err(e) => Err(anyhow::Error::new(e).context("download cancelled")),
    }
}

/// Inserts one partition.
///
/// An insert that has not started when `stop` is set does not start; it
/// returns `Ok(())` without inserting.
async fn insert_partition_unless_stopped(
    database: &impl Restore,
    file_metadata: FileMetadata,
    bytes: Bytes,
    sha3_digest: [u8; 32],
    stop: &AtomicBool,
) -> Result<()> {
    // The check is here, not where the reader takes the insert: the insert
    // starts at its first poll, and a failure can come before that poll.
    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    let (bucket, part) = (file_metadata.bucket_num, file_metadata.part_num);
    database
        .insert_partition(file_metadata, bytes, &sha3_digest)
        .await
        .with_context(|| format!("failed to insert object file {bucket}_{part}"))
}

/// Stops `downloads` and the inserts of `inserts` that have not started.
/// Returns when no insert runs any more.
///
/// The inserts must check `stop_inserts` before they start.
async fn stop_downloads_and_inserts<T>(
    downloads: JoinSet<T>,
    mut inserts: FuturesUnordered<impl Future<Output = Result<()>>>,
    stop_inserts: &AtomicBool,
) {
    stop_inserts.store(true, Ordering::SeqCst);
    drop(downloads);
    // The errors of these inserts are not reported: the caller already has
    // the first error, which is almost always enough.
    while inserts.next().await.is_some() {}
}

pub type SnapshotChecksums = (DigestByBucketAndPartition, GlobalStateHash);
pub type DigestByBucketAndPartition = BTreeMap<u32, BTreeMap<u32, [u8; 32]>>;

/// Channels through which the reader reports state accumulation: each
/// partition's partial hash goes out on `partials`, and `completion` fires
/// once every partition has been sent — so the receiving side can tell a
/// finished accumulation apart from one whose sender was dropped by a failed
/// restore.
///
/// The receiving side must drain `partials` until the channel closes before
/// awaiting `completion`: the accumulation tasks block on the bounded
/// `partials` channel, and `completion` is only sent after the last of them,
/// so awaiting it first deadlocks the restore.
pub struct StateAccumulatorSender {
    pub partials: mpsc::Sender<(GlobalStateHash, u64)>,
    pub completion: oneshot::Sender<()>,
}

#[derive(Clone)]
pub struct StateSnapshotReaderV1 {
    epoch: u64,
    local_staging_dir_root: PathBuf,
    remote_object_store: Arc<dyn ObjectStoreGetExt>,
    local_object_store: Arc<dyn ObjectStorePutExt>,
    ref_files: BTreeMap<u32, BTreeMap<u32, FileMetadata>>,
    object_files: BTreeMap<u32, BTreeMap<u32, FileMetadata>>,
    epoch_info_metadata: FileMetadata,
    /// Chain identifier recorded in the snapshot's `ManifestV2`.
    chain_id: ChainIdentifier,
    multi_progress_bar: MultiProgress,
    concurrency: NonZeroUsize,
    /// When set, the staging directory is left as it is, reference files in
    /// it that match the manifest are not downloaded again, and partitions
    /// that the database already holds are skipped.
    skip_reset_local_store: bool,
    /// The sha3 digest at the end of the MANIFEST file.
    manifest_digest: [u8; 32],
    download_limiter: Arc<DownloadLimiter>,
    download_retry_timeout: Duration,
}

impl StateSnapshotReaderV1 {
    /// Reads the snapshot's MANIFEST — the metadata of its reference, object
    /// and `EPOCH_INFO` files — and prepares the local staging directory.
    ///
    /// Only the MANIFEST is downloaded here. The reference and object files
    /// both come down in [`Self::read`], so a caller can read and check
    /// [`Self::read_epoch_info`] first and reject the snapshot before any of
    /// it is transferred.
    ///
    /// With `skip_reset_local_store`, a read continues an earlier read into
    /// the same database, see [`Self::read_to_db`].
    pub async fn new(
        epoch: u64,
        remote_store_config: &ObjectStoreConfig,
        local_store_config: &ObjectStoreConfig,
        download_concurrency: NonZeroUsize,
        multi_progress_bar: MultiProgress,
        skip_reset_local_store: bool,
    ) -> Result<Self> {
        let remote_object_store = make_remote_store(remote_store_config)?;
        Self::new_from_store(
            epoch,
            remote_object_store,
            local_store_config,
            download_concurrency,
            multi_progress_bar,
            skip_reset_local_store,
        )
        .await
    }

    /// [`Self::new`] with the remote store already built.
    pub(crate) async fn new_from_store(
        epoch: u64,
        remote_object_store: Arc<dyn ObjectStoreGetExt>,
        local_store_config: &ObjectStoreConfig,
        download_concurrency: NonZeroUsize,
        multi_progress_bar: MultiProgress,
        skip_reset_local_store: bool,
    ) -> Result<Self> {
        let epoch_dir = format!("epoch_{epoch}");
        let local_object_store: Arc<dyn ObjectStorePutExt> =
            local_store_config.make().map(Arc::new)?;
        let local_staging_dir_root = local_store_config
            .directory
            .as_ref()
            .context("No directory specified")?
            .clone();
        let local_epoch_dir_path = local_staging_dir_root.join(&epoch_dir);
        if !skip_reset_local_store && local_epoch_dir_path.exists() {
            // A previous run's staging files can be a whole snapshot's
            // worth, so removing them is not always quick.
            println_or_log(
                &multi_progress_bar,
                format!(
                    "Removing the files a previous run staged in {}",
                    local_epoch_dir_path.display()
                ),
            )?;
            fs::remove_dir_all(&local_epoch_dir_path)?;
        }
        fs::create_dir_all(&local_epoch_dir_path)?;
        let epoch_dir_path = Path::from(epoch_dir);
        // Downloads MANIFEST from remote store
        println_or_log(&multi_progress_bar, "Reading the snapshot MANIFEST")?;
        let manifest_file_path = epoch_dir_path.join("MANIFEST");
        let local_manifest_path =
            path_to_filesystem(local_staging_dir_root.clone(), &manifest_file_path)?;
        // An empty download is not written, so a MANIFEST that an earlier run
        // left would be read in its place.
        match fs::remove_file(&local_manifest_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "failed to remove {}",
                    local_manifest_path.display()
                )));
            }
        }
        copy_file(
            &manifest_file_path,
            &manifest_file_path,
            &remote_object_store,
            &local_object_store,
        )
        .await?;
        let (manifest, manifest_digest) = Self::read_manifest(local_manifest_path)?;
        let chain_id = Self::validate_v2_manifest(&manifest, epoch)?;
        if manifest.address_length() as usize > ObjectId::LENGTH {
            bail!("Max possible address length is: {}", ObjectId::LENGTH);
        }
        // Stores the objects and references FileMetadata in MANIFEST to the local
        // directory, collecting the EPOCH_INFO entry in the same pass.
        let mut object_files = BTreeMap::new();
        let mut ref_files = BTreeMap::new();
        let mut epoch_info_files = Vec::new();
        for file_metadata in manifest.file_metadata() {
            match file_metadata.file_type {
                FileType::Object => {
                    // Gets the object FileMetadata bucket with the bucket number, or inserts a new
                    // one if it doesn't exist.
                    let entry = object_files
                        .entry(file_metadata.bucket_num)
                        .or_insert_with(BTreeMap::new);
                    // Inserts the object FileMetadata with the partition number to the bucket.
                    entry.insert(file_metadata.part_num, file_metadata.clone());
                }
                FileType::Reference => {
                    // Gets the reference FileMetadata bucket with the bucket number, or inserts a
                    // new one if it doesn't exist.
                    let entry = ref_files
                        .entry(file_metadata.bucket_num)
                        .or_insert_with(BTreeMap::new);
                    // Inserts the reference FileMetadata with the partition number to the bucket.
                    entry.insert(file_metadata.part_num, file_metadata.clone());
                }
                FileType::EpochInfo => epoch_info_files.push(file_metadata.clone()),
            }
        }
        let epoch_info_metadata = Self::single_epoch_info_metadata(epoch_info_files)?;
        Ok(StateSnapshotReaderV1 {
            epoch,
            local_staging_dir_root,
            remote_object_store,
            local_object_store,
            ref_files,
            object_files,
            epoch_info_metadata,
            chain_id,
            download_limiter: Arc::new(DownloadLimiter::new(
                download_concurrency,
                multi_progress_bar.clone(),
            )),
            multi_progress_bar,
            concurrency: download_concurrency,
            skip_reset_local_store,
            manifest_digest,
            download_retry_timeout: DEFAULT_DOWNLOAD_RETRY_TIMEOUT,
        })
    }

    /// Sets how long a file's download is retried before it counts as failed.
    /// A failed object or reference file is tried once more, with a new
    /// timeout, after the other files, unless too many files failed in a row,
    /// see [`Self::read_to_db`].
    pub fn with_download_retry_timeout(mut self, timeout: Duration) -> Self {
        self.download_retry_timeout = timeout;
        self
    }

    /// The sha3 digest at the end of the snapshot's MANIFEST file, which
    /// identifies the snapshot.
    pub fn manifest_digest(&self) -> [u8; 32] {
        self.manifest_digest
    }

    /// The local reference files that match the manifest, by bucket and
    /// partition. Hashes every listed reference file in the staging
    /// directory; a missing or unreadable file does not match.
    ///
    /// # Panics
    ///
    /// Re-raises a panic of the hashing on the blocking pool.
    async fn matching_local_ref_files(&self) -> Result<BTreeSet<(u32, u32)>> {
        let epoch_dir = self.epoch_dir();
        let ref_files: Vec<FileMetadata> = self
            .ref_files
            .values()
            .flat_map(|parts| parts.values().cloned())
            .collect();
        let mut matching = BTreeSet::new();
        let mut checks = futures::stream::iter(ref_files)
            .map(|file_metadata| {
                let root = self.local_staging_dir_root.clone();
                let epoch_dir = epoch_dir.clone();
                async move {
                    let matches = tokio::task::spawn_blocking(move || {
                        file_metadata
                            .local_file_path(&root, &epoch_dir)
                            .and_then(|path| compute_sha3_checksum(&path))
                            .is_ok_and(|digest| digest == file_metadata.sha3_digest)
                            .then_some((file_metadata.bucket_num, file_metadata.part_num))
                    })
                    .await;
                    match matches {
                        Ok(matches) => Ok(matches),
                        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                        Err(e) => {
                            Err(anyhow::Error::new(e).context("hashing a .ref file was cancelled"))
                        }
                    }
                }
            })
            .buffer_unordered(self.concurrency.get());
        while let Some(result) = checks.next().await {
            matching.extend(result?);
        }
        Ok(matching)
    }

    /// The partitions among `ref_files` that `database` already holds, by
    /// bucket and partition.
    ///
    /// # Panics
    ///
    /// Re-raises a panic of reading a reference file on the blocking pool.
    async fn inserted_partitions(
        &self,
        database: &impl Restore,
        ref_files: &BTreeSet<(u32, u32)>,
    ) -> Result<BTreeSet<(u32, u32)>> {
        let epoch_dir = self.epoch_dir();
        let ref_file_metadata: Vec<FileMetadata> = self
            .ref_files
            .values()
            .flat_map(|parts| parts.values().cloned())
            .filter(|file_metadata| {
                ref_files.contains(&(file_metadata.bucket_num, file_metadata.part_num))
            })
            .collect();
        let mut inserted = BTreeSet::new();
        let mut lookups = futures::stream::iter(ref_file_metadata)
            .map(|file_metadata| {
                let root = self.local_staging_dir_root.clone();
                let epoch_dir = epoch_dir.clone();
                async move {
                    let partition = (file_metadata.bucket_num, file_metadata.part_num);
                    let last_object = match tokio::task::spawn_blocking(move || {
                        ObjectRefIter::new(&file_metadata, root, epoch_dir)
                            .map(|object_refs| object_refs.last())
                    })
                    .await
                    {
                        Ok(last_object) => last_object?,
                        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                        Err(e) => {
                            return Err(
                                anyhow::Error::new(e).context("reading a .ref file was cancelled")
                            );
                        }
                    };
                    let is_inserted = match last_object {
                        Some(last_object) => database.partition_is_inserted(&last_object).await?,
                        None => false,
                    };
                    Ok(is_inserted.then_some(partition))
                }
            })
            .buffer_unordered(self.concurrency.get());
        while let Some(result) = lookups.next().await {
            inserted.extend(result?);
        }
        Ok(inserted)
    }

    /// Downloads every reference file not in `local_ref_files` into the local
    /// staging directory, where [`Self::ref_iter`] reads them from, and
    /// returns the bar it advanced — whose totals also cover the object files
    /// not in `inserted_partitions`, which [`Self::sync_live_objects`]
    /// downloads onto the same bar.
    async fn download_reference_files(
        &self,
        local_ref_files: &BTreeSet<(u32, u32)>,
        inserted_partitions: &BTreeSet<(u32, u32)>,
    ) -> Result<Arc<DownloadProgressBar>> {
        let epoch_dir_path = self.epoch_dir();
        // Each reference file is paired with its manifest digest, which the
        // download checks the received bytes against.
        let files_to_download: Vec<(Path, [u8; 32])> = self
            .ref_files
            .values()
            .flat_map(|entry| entry.values())
            .filter(|file_metadata| {
                !local_ref_files.contains(&(file_metadata.bucket_num, file_metadata.part_num))
            })
            .map(|file_metadata| {
                (
                    file_metadata.file_path(&epoch_dir_path),
                    file_metadata.sha3_digest,
                )
            })
            .collect();

        let object_file_paths: Vec<Path> = self
            .object_files
            .values()
            .flat_map(|entry| entry.values())
            .filter(|file_metadata| {
                !inserted_partitions.contains(&(file_metadata.bucket_num, file_metadata.part_num))
            })
            .map(|file_metadata| file_metadata.file_path(&epoch_dir_path))
            .collect();
        let num_files = (files_to_download.len() + object_file_paths.len()) as u64;
        let total_bytes = fetch_total_bytes(
            &self.remote_object_store,
            files_to_download
                .iter()
                .map(|(path, _)| path.clone())
                .chain(object_file_paths)
                .collect(),
            self.concurrency.get(),
            &self.multi_progress_bar,
        )
        .await;

        let download_progress = Arc::new(DownloadProgressBar::new(
            &self.multi_progress_bar,
            "Downloading files",
            num_files,
            total_bytes,
        ));

        // Downloads all reference files from remote store to local store in parallel
        // and updates the progress bar accordingly
        copy_files_with_progress(
            &files_to_download,
            &self.remote_object_store,
            &self.local_object_store,
            self.concurrency.get(),
            &download_progress,
            self.download_retry_timeout,
            &self.download_limiter,
        )
        .await?;
        Ok(download_progress)
    }

    pub async fn read(
        &mut self,
        perpetual_db: &AuthorityPerpetualTables,
        abort_registration: AbortRegistration,
        accumulator: Option<StateAccumulatorSender>,
    ) -> Result<()> {
        self.read_to_db(perpetual_db, abort_registration, accumulator)
            .await
    }

    /// Chain identifier recorded in this snapshot's manifest.
    pub fn chain_id(&self) -> ChainIdentifier {
        self.chain_id
    }

    /// Checks the manifest is a V2 snapshot for `epoch` and returns its chain
    /// id.
    fn validate_v2_manifest(manifest: &Manifest, epoch: u64) -> anyhow::Result<ChainIdentifier> {
        let snapshot_version = manifest.snapshot_version();
        if snapshot_version != 2u8 {
            bail!(
                "Unsupported snapshot version: {snapshot_version}. Only snapshot V2 is supported."
            );
        }
        if manifest.epoch() != epoch {
            bail!("Snapshot MANIFEST is not for epoch {epoch}");
        }
        manifest.chain_id().context("V2 manifest missing chain_id")
    }

    /// Validates that a V2 manifest carried exactly one `EPOCH_INFO` entry and
    /// returns it; errors if it was absent or duplicated. Callers collect the
    /// entries in their own single pass over the manifest.
    fn single_epoch_info_metadata(mut found: Vec<FileMetadata>) -> anyhow::Result<FileMetadata> {
        match found.len() {
            0 => bail!("V2 manifest missing required EPOCH_INFO entry"),
            1 => Ok(found.pop().expect("length checked to be 1")),
            _ => bail!("Manifest contains more than one EPOCH_INFO entry"),
        }
    }

    /// Reads, verifies and decodes the snapshot's `EPOCH_INFO` file from the
    /// remote store — one file, independent of the live-object restore in
    /// [`Self::read`] and cheap enough to check before starting it.
    pub async fn read_epoch_info(&self) -> anyhow::Result<EpochInfo> {
        let epoch_info_path = self.epoch_info_metadata.file_path(&self.epoch_dir());
        let bytes = get_single_file_with_progress(
            &self.remote_object_store,
            &epoch_info_path,
            "Downloading EPOCH_INFO",
            &self.multi_progress_bar,
            self.download_retry_timeout,
            &self.download_limiter,
        )
        .await?;
        println_or_log(&self.multi_progress_bar, "Checking and decoding EPOCH_INFO")?;
        Self::decode_epoch_info(bytes, &self.epoch_info_metadata)
    }

    /// Verifies the sha3 digest against the manifest, strips the 4-byte magic
    /// header, and BCS-decodes the `EPOCH_INFO` body.
    fn decode_epoch_info(bytes: Bytes, metadata: &FileMetadata) -> anyhow::Result<EpochInfo> {
        let mut hasher = Sha3_256::default();
        hasher.update(&bytes);
        let computed = hasher.finalize().digest;
        if computed != metadata.sha3_digest {
            bail!(
                "EPOCH_INFO checksum mismatch: computed {computed:?}, expected {:?}",
                metadata.sha3_digest
            );
        }
        let mut decompressed = metadata.file_compression.bytes_decompress(bytes)?;
        let mut buf = Vec::new();
        decompressed.read_to_end(&mut buf)?;
        if buf.len() < MAGIC_BYTES {
            bail!("EPOCH_INFO file is shorter than the magic header");
        }
        let magic = BigEndian::read_u32(&buf[..MAGIC_BYTES]);
        if magic != EPOCH_INFO_FILE_MAGIC {
            bail!("EPOCH_INFO magic mismatch: got {magic:#x}, expected {EPOCH_INFO_FILE_MAGIC:#x}");
        }
        let epoch_info: EpochInfo = bcs::from_bytes(&buf[MAGIC_BYTES..])?;
        Ok(epoch_info)
    }

    /// The main entrypoint of the [StateSnapshotReaderV1].
    ///
    /// This method encapsulates the logic for several operations:
    ///
    /// 1. Downloading the snapshot's `*.ref` files into the local staging directory.
    /// 2. Computing the partition checksums of the respective `*.ref` files.
    /// 3. Computing the partition elliptic-curve multiset hash (ECMH) in the background, and
    ///    sending the result through the given `accumulator` to the caller. This allows to compute
    ///    and verify the root hash of the live objects encoded in the snapshot. See
    ///    [`GlobalStateHash`].
    /// 4. Reading, inserting, and verifying all encoded live objects to the given `database`.
    ///
    /// A reader made with `skip_reset_local_store` reuses the reference files in the staging
    /// directory that match the manifest, and skips the partitions that
    /// [`Restore::partition_is_inserted`] reports. The checksums and state hashes still cover
    /// every partition.
    ///
    /// # Errors
    ///
    /// When an insert of an object file fails, or a download fails with a missing file or denied
    /// access, or fails a second time, or as many files as the parallel downloads (at least two)
    /// fail to download in a row, the read returns the first such error, after the inserts that
    /// still run have ended. Otherwise a download that fails for another reason is tried once more
    /// after the other files. A dropped or aborted read does not wait for the running inserts.
    pub async fn read_to_db(
        &mut self,
        database: &impl Restore,
        abort_registration: AbortRegistration,
        accumulator: Option<StateAccumulatorSender>,
    ) -> Result<()> {
        let (local_ref_files, inserted_partitions) = if self.skip_reset_local_store {
            println_or_log(
                &self.multi_progress_bar,
                "Checking which files an earlier run already restored",
            )?;
            let local_ref_files = self.matching_local_ref_files().await?;
            let inserted_partitions = self.inserted_partitions(database, &local_ref_files).await?;
            (local_ref_files, inserted_partitions)
        } else {
            (BTreeSet::new(), BTreeSet::new())
        };
        if !inserted_partitions.is_empty() {
            let num_object_files = self.object_files.values().map(BTreeMap::len).sum::<usize>();
            println_or_log(
                &self.multi_progress_bar,
                format!(
                    "Skipping {} of {num_object_files} object files that an earlier run inserted",
                    inserted_partitions.len()
                ),
            )?;
        }

        // The reference files have to be local before their checksums can be
        // computed. Their download shares a bar with the object files, which
        // `sync_live_objects` downloads onto it below.
        let download_progress = self
            .download_reference_files(&local_ref_files, &inserted_partitions)
            .await?;

        // This computes and stores the sha3 digest of object references in REFERENCE
        // file for each bucket partition. When downloading objects, we will
        // compare sha3 digest of object references per *.obj file against this.
        // This allows us to pre-fetch object references during restoration,
        // start building the state accumulator, and fail early if the state root hash
        // doesn't match. However, we still need to ensure that objects match references
        // exactly.
        let sha3_digests: Arc<Mutex<DigestByBucketAndPartition>> =
            Arc::new(Mutex::new(BTreeMap::new()));

        // Counts the total number of partitions
        let num_part_files = self
            .ref_files
            .values()
            .map(|part_files| part_files.len())
            .sum::<usize>();

        info!("Computing checksums");
        // Creates a progress bar for checksumming
        let checksum_ticker = ProgressTicker::spawn(
            self.multi_progress_bar.add(
                ProgressBar::new(num_part_files as u64).with_style(
                    ProgressStyle::with_template(
                        "[{elapsed_precise}] {wide_bar} Checksumming ref files: {pos}/{len} \
                         ({per_sec}, ETA {eta}) — {msg}",
                    )
                    .unwrap(),
                ),
            ),
            "Checksumming ref files",
            ProgressUnit::Count("ref files"),
            None,
        );
        let checksum_progress_bar = checksum_ticker.bar().clone();

        // Iterates over all FileMetadata in the ref files by partition and build up the
        // sha3 digests mapping: (bucket, (partition, sha3_digest))
        let ref_files_iter = self.ref_files.clone().into_iter();
        futures::stream::iter(ref_files_iter)
            .flat_map(|(bucket, part_files)| {
                futures::stream::iter(
                    part_files
                        .into_iter()
                        .map(move |(part, part_file)| (bucket, part, part_file)),
                )
            })
            .try_for_each_spawned(self.concurrency.get(), |(bucket, part, _part_file)| {
                let sha3_digests = sha3_digests.clone();
                let object_files = self.object_files.clone();
                let bar = checksum_progress_bar.clone();
                let this = self.clone();

                async move {
                    let ref_iter = this.ref_iter(bucket, part)?;
                    let mut hasher = Sha3_256::default();
                    let mut empty = true;

                    object_files
                        .get(&bucket)
                        .context(format!("No bucket exists for: {bucket}"))?
                        .get(&part)
                        .context(format!("No part exists for bucket: {bucket}, part: {part}"))?;

                    for object_ref in ref_iter {
                        hasher.update(object_ref.digest.bytes());
                        empty = false;
                    }

                    if !empty {
                        let mut digests = sha3_digests.lock().await;
                        digests
                            .entry(bucket)
                            .or_insert(BTreeMap::new())
                            .entry(part)
                            .or_insert(hasher.finalize().digest);
                    }

                    bar.inc(1);
                    bar.set_message(format!("Bucket: {bucket}, Part: {part}"));
                    Ok::<(), anyhow::Error>(())
                }
            })
            .await?;

        checksum_ticker.finish_with_message("Checksumming complete");

        let accum_handle = accumulator.map(|accumulator| {
            let this = self.clone();
            tokio::spawn(async move {
                this.compute_and_send_state_hashes(accumulator, num_part_files)
                    .await
            })
        });

        // Downloads all object files from remote in parallel and inserts the objects
        // into the database of choice
        let sync_result = self
            .sync_live_objects(
                database,
                abort_registration,
                sha3_digests,
                download_progress,
                &inserted_partitions,
            )
            .await;

        if let Some(handle) = accum_handle {
            if sync_result.is_err() {
                // Nobody is left to consume the partial hashes once the
                // restore has failed; stop the accumulation rather than leave
                // it running detached after this returns.
                handle.abort();
            } else {
                handle.await?;
            }
        }
        sync_result
    }

    /// Computes the state hash of each reference file and sends each one
    /// through `accumulator`, then the completion.
    async fn compute_and_send_state_hashes(
        &self,
        accumulator: StateAccumulatorSender,
        num_part_files: usize,
    ) {
        let StateAccumulatorSender {
            partials: sender,
            completion,
        } = accumulator;
        // Spawns accumulation progress bar, whose position the ticker takes
        // from the counter the loop below advances
        let concurrency = self.concurrency;
        let accum_counter = Arc::new(AtomicU64::new(0));
        let accum_ticker = ProgressTicker::spawn(
            self.multi_progress_bar.add(
                ProgressBar::new(num_part_files as u64).with_style(
                    ProgressStyle::with_template(
                        "[{elapsed_precise}] {wide_bar} Accumulating ref files: {pos}/{len} \
                         ({per_sec}, ETA {eta})",
                    )
                    .unwrap(),
                ),
            ),
            "Accumulating ref files",
            ProgressUnit::Count("ref files"),
            Some(accum_counter.clone()),
        );

        let epoch_dir = self.epoch_dir();
        for part_files in self.ref_files.values() {
            futures::stream::iter(part_files.values())
                .map(|file_metadata| {
                    compute_state_hash_of_ref_file(
                        file_metadata.clone(),
                        self.local_staging_dir_root.clone(),
                        epoch_dir.clone(),
                    )
                })
                .boxed()
                .buffer_unordered(concurrency.into())
                .for_each(|state_hash_and_num_objects| async {
                    // The receiver is only dropped once the caller
                    // has given up on the restore, so a failed send
                    // has nothing left to report to.
                    let _ = sender.send(state_hash_and_num_objects).await;
                    // Update the progress bar
                    accum_counter.fetch_add(1, Ordering::Relaxed);
                })
                .await;
        }
        accum_ticker.finish_with_message("Accumulation complete");
        let _ = completion.send(());
    }

    /// Downloads all object files not in `inserted_partitions` from remote in
    /// parallel and inserts the objects into the given database.
    async fn sync_live_objects(
        &self,
        database: &impl Restore,
        abort_registration: AbortRegistration,
        sha3_digests: Arc<Mutex<DigestByBucketAndPartition>>,
        download_progress: Arc<DownloadProgressBar>,
        inserted_partitions: &BTreeSet<(u32, u32)>,
    ) -> Result<(), anyhow::Error> {
        let epoch_dir = self.epoch_dir();
        let concurrency = self.concurrency;
        let remote_object_store = self.remote_object_store.clone();
        let retry_timeout = self.download_retry_timeout;
        let limiter = self.download_limiter.clone();
        let mut files_to_download: VecDeque<ObjectFileDownload> = self
            .object_files
            .iter()
            .flat_map(|(&bucket, parts)| {
                parts
                    .iter()
                    .map(move |(&part_num, file_metadata)| ObjectFileDownload {
                        bucket,
                        part_num,
                        file_metadata: file_metadata.clone(),
                        is_second_attempt: false,
                    })
            })
            .filter(|download| !inserted_partitions.contains(&(download.bucket, download.part_num)))
            .collect();
        // Continues the bar the reference files were downloaded on, whose
        // totals already include these object files.
        let obj_progress = download_progress;
        let obj_progress_insert = obj_progress.clone();
        let obj_progress_download = obj_progress.clone();

        let ret = Abortable::new(
            async move {
                let download_input_file = |download: ObjectFileDownload| {
                    let remote_object_store = remote_object_store.clone();
                    let file_path = download.file_metadata.file_path(&epoch_dir);
                    let obj_progress = obj_progress_download.clone();
                    let sha3_digests = sha3_digests.clone();
                    let limiter = limiter.clone();
                    async move {
                        let result = download_object_file(
                            remote_object_store,
                            file_path,
                            obj_progress,
                            sha3_digests,
                            &download,
                            retry_timeout,
                            limiter,
                        )
                        .await;
                        (download, result)
                    }
                };
                // Each download is its own task, so that it keeps running while a
                // partition is inserted. The next download starts before the insert.
                // Dropping the set aborts the downloads.
                let mut downloads = JoinSet::new();
                while downloads.len() < concurrency.get() {
                    let Some(download) = files_to_download.pop_front() else {
                        break;
                    };
                    downloads.spawn(download_input_file(download));
                }
                // A finished download stays in the set until an insert slot is free,
                // so it still counts against `concurrency`.
                let max_inserts = database.max_concurrent_inserts().get();
                let stop_inserts = AtomicBool::new(false);
                let mut inserts = FuturesUnordered::new();
                let mut failed_in_a_row = FailedDownloadsInARow::new(concurrency.get());
                // This loop runs in one task, and nothing else touches `downloads` and `inserts`.
                let download_and_insert_all = async {
                    loop {
                        let insert_slot_is_free = inserts.len() < max_inserts;
                        tokio::select! {
                            // A download is ready and an insert slot is free: start the next
                            // download, then the insert.
                            Some(task_result) = downloads.join_next(), if insert_slot_is_free => {
                                let (download, result) = object_file_from_download_task(task_result)?;
                                let (bytes, file_metadata, sha3_digest) = match result {
                                    Ok(downloaded) => {
                                        failed_in_a_row.succeeded();
                                        downloaded
                                    }
                                    Err(e) if download.is_second_attempt
                                        || is_permanent_download_error(&e) => return Err(e),
                                    Err(e) => {
                                        let e = failed_in_a_row.failed(e)?;
                                        println_or_log(
                                            &self.multi_progress_bar,
                                            format!(
                                                "Download of {} failed, it is tried again after \
                                                 the other files: {e:#}",
                                                download.file_metadata.file_path(&epoch_dir)
                                            ),
                                        )
                                        .ok();
                                        files_to_download.push_back(ObjectFileDownload {
                                            is_second_attempt: true,
                                            ..download
                                        });
                                        if let Some(next) = files_to_download.pop_front() {
                                            downloads.spawn(download_input_file(next));
                                        }
                                        continue;
                                    }
                                };
                                if let Some(next) = files_to_download.pop_front() {
                                    downloads.spawn(download_input_file(next));
                                }
                                inserts.push(insert_partition_unless_stopped(
                                    database,
                                    file_metadata,
                                    bytes,
                                    sha3_digest,
                                    &stop_inserts,
                                ));
                            }
                            // An insert ended.
                            Some(insert_result) = inserts.next() => {
                                insert_result?;
                                obj_progress_insert.file_done();
                            }
                            // No download and no insert is left.
                            else => return Ok(()),
                        }
                    }
                };
                let result = download_and_insert_all.await;
                if let Err(error) = result {
                    if !inserts.is_empty() {
                        // A panic of a running insert would end the restore before this
                        // error is returned.
                        println_or_log(
                            &self.multi_progress_bar,
                            format!("Restore failed, waiting for the running inserts: {error:#}"),
                        )
                        .ok();
                    }
                    // An abort, a drop of the read future or a panic does not wait for the running
                    // inserts.
                    stop_downloads_and_inserts(downloads, inserts, &stop_inserts).await;
                    return Err(error);
                }
                Ok(())
            },
            abort_registration,
        )
        .await?;
        obj_progress.finish_with_message("Download complete");
        ret
    }

    /// Returns an iterator over all references in a .ref file.
    pub fn ref_iter(&self, bucket_num: u32, part_num: u32) -> Result<ObjectRefIter> {
        // Gets the reference file metadata for the {bucket_num}_{part_num}
        let file_metadata = self
            .ref_files
            .get(&bucket_num)
            .context(format!("No ref files found for bucket: {bucket_num}"))?
            .get(&part_num)
            .context(format!(
                "No ref files found for bucket: {bucket_num}, part: {part_num}"
            ))?;
        ObjectRefIter::new(
            file_metadata,
            self.local_staging_dir_root.clone(),
            self.epoch_dir(),
        )
    }

    /// Returns a list of all buckets.
    fn buckets(&self) -> Result<Vec<u32>> {
        Ok(self.ref_files.keys().copied().collect())
    }

    fn epoch_dir(&self) -> Path {
        Path::from(format!("epoch_{}", self.epoch))
    }

    /// Reads the MANIFEST file, verifies it with the checksum, and returns the
    /// Manifest with the checksum.
    fn read_manifest(path: PathBuf) -> anyhow::Result<(Manifest, [u8; 32])> {
        let mut buf = Vec::new();
        File::open(path)?.read_to_end(&mut buf)?;
        Self::read_manifest_from_bytes(&buf)
    }

    /// Parses a snapshot MANIFEST from its raw on-disk bytes: validates the
    /// magic header, verifies the trailing sha3 digest, and BCS-decodes it.
    /// Returns the manifest with that digest.
    fn read_manifest_from_bytes(buf: &[u8]) -> anyhow::Result<(Manifest, [u8; 32])> {
        if buf.len() < MAGIC_BYTES + SHA3_BYTES {
            bail!("MANIFEST is shorter than the magic header plus checksum");
        }
        let magic = BigEndian::read_u32(&buf[..MAGIC_BYTES]);
        if magic != MANIFEST_FILE_MAGIC {
            bail!("Unexpected magic byte: {magic}");
        }
        // The sha3 digest of the body is the trailing `SHA3_BYTES`.
        let (content, sha3_digest) = buf.split_at(buf.len() - SHA3_BYTES);
        let mut hasher = Sha3_256::default();
        hasher.update(content);
        let computed_digest = hasher.finalize().digest;
        if computed_digest != sha3_digest {
            bail!("Checksum: {computed_digest:?} don't match: {sha3_digest:?}");
        }
        let manifest = bcs::from_bytes(&content[MAGIC_BYTES..])?;
        Ok((manifest, computed_digest))
    }
}

/// Builds the remote object store handle, using the unsigned HTTP path when
/// `no_sign_request` is set.
fn make_remote_store(config: &ObjectStoreConfig) -> anyhow::Result<Arc<dyn ObjectStoreGetExt>> {
    if config.no_sign_request {
        config.make_http()
    } else {
        Ok(Arc::new(config.make()?))
    }
}

/// The latest formal-snapshot epoch published to `remote_store_config`, read
/// from the bucket's root MANIFEST. The MANIFEST lists only completed
/// snapshots, so the returned epoch is always safe to read.
pub async fn latest_available_epoch(
    remote_store_config: &ObjectStoreConfig,
) -> anyhow::Result<u64> {
    let remote_object_store = make_remote_store(remote_store_config)?;
    let bytes = remote_object_store
        .get_bytes(&get_path(MANIFEST_FILENAME))
        .await?;
    let manifest = RootManifest::from_bytes(&bytes)?;
    manifest
        .available_epochs
        .iter()
        .map(|(epoch, _)| *epoch)
        .max()
        .ok_or_else(|| anyhow::anyhow!("no snapshot found in root MANIFEST"))
}

/// An iterator over all object refs in a .ref file.
pub struct ObjectRefIter {
    reader: Box<dyn Read>,
}

impl ObjectRefIter {
    pub fn new(file_metadata: &FileMetadata, root_path: PathBuf, dir_path: Path) -> Result<Self> {
        let file_path = file_metadata.local_file_path(&root_path, &dir_path)?;
        let mut reader = file_metadata.file_compression.decompress(&file_path)?;
        let magic = reader.read_u32::<BigEndian>()?;
        if magic != REFERENCE_FILE_MAGIC {
            bail!("Unexpected magic string in REFERENCE file: {magic:?}")
        } else {
            Ok(ObjectRefIter { reader })
        }
    }

    fn next_ref(&mut self) -> Result<ObjectReference> {
        let mut buf = [0u8; OBJECT_REF_BYTES];
        self.reader.read_exact(&mut buf)?;
        let object_id = &buf[0..OBJECT_ID_BYTES];
        let version = &buf[OBJECT_ID_BYTES..OBJECT_ID_BYTES + SEQUENCE_NUM_BYTES]
            .reader()
            .read_u64::<BigEndian>()?;
        let sha3_digest = &buf[OBJECT_ID_BYTES + SEQUENCE_NUM_BYTES..OBJECT_REF_BYTES];
        let object_ref = ObjectReference::new(
            ObjectId::from_bytes(object_id)?,
            Version::from_u64(*version),
            ObjectDigest::from_bytes(sha3_digest)?,
        );
        Ok(object_ref)
    }
}

impl Iterator for ObjectRefIter {
    type Item = ObjectReference;
    fn next(&mut self) -> Option<Self::Item> {
        self.next_ref().ok()
    }
}

/// An iterator over all objects in a *.obj file.
pub struct LiveObjectIter {
    reader: Box<dyn Read>,
}

impl LiveObjectIter {
    pub fn new(file_metadata: &FileMetadata, bytes: Bytes) -> Result<Self> {
        let mut reader = file_metadata.file_compression.bytes_decompress(bytes)?;
        let magic = reader.read_u32::<BigEndian>()?;
        if magic != OBJECT_FILE_MAGIC {
            bail!("Unexpected magic string in object file: {magic:?}")
        } else {
            Ok(LiveObjectIter { reader })
        }
    }

    fn next_object(&mut self) -> Result<LiveObject> {
        let len = self.reader.read_varint::<u64>()? as usize;
        if len == 0 {
            bail!("Invalid object length of 0 in file");
        }
        let encoding = self.reader.read_u8()?;
        let mut data = vec![0u8; len];
        self.reader.read_exact(&mut data)?;
        let blob = Blob {
            data,
            encoding: BlobEncoding::try_from(encoding)?,
        };
        let snap: SnapshotLiveObject = blob.decode()?;
        Ok(snap.into())
    }
}

impl Iterator for LiveObjectIter {
    type Item = LiveObject;
    fn next(&mut self) -> Option<Self::Item> {
        self.next_object().ok()
    }
}
