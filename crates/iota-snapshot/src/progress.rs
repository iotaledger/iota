// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Progress reporting for snapshot downloads.
//!
//! When the total byte size of a download is known — from a size sweep over
//! the remote files with [`fetch_total_bytes`] — the bar is byte-denominated
//! and indicatif renders the size totals, download speed, and ETA natively,
//! while the file counts move to the bar message. When the sweep fails, the
//! bar falls back to file counts.
//!
//! Bars can only be drawn on a terminal. Whenever they can't be — output is
//! piped or redirected, or `--disable-progress-bar` was passed — every bar's
//! [`ProgressTicker`] logs the same information as a status line once per
//! second instead.

use std::{
    borrow::Cow,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use backoff::future::retry;
use bytes::Bytes;
use fastcrypto::hash::{HashFunction, Sha3_256};
use futures::{FutureExt, StreamExt};
use indicatif::{
    FormattedDuration, HumanBytes, HumanCount, HumanDuration, MultiProgress, ProgressBar,
    ProgressDrawTarget, ProgressStyle,
};
use iota_storage::object_store::{ObjectStoreGetExt, ObjectStorePutExt};
use object_store::path::Path;
use tokio::{task::JoinHandle, time::Instant};
use tracing::{info, warn};

use crate::download_queue::{
    DownloadFailure, DownloadQueue, DownloadRetries, FailedAttempt, ParallelDownloads,
    classify_download_failure,
};

/// How long a file is retried, counting its attempts and the pauses between
/// them, before it gives up, unless the caller sets another timeout. A failed
/// download is tried at least twice, unless the file is missing or access is
/// denied.
pub const DEFAULT_DOWNLOAD_RETRY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// The `tracing` target every status line is logged under, so that a caller
/// which otherwise silences its logs can keep them.
pub const LOG_TARGET_PROGRESS: &str = module_path!();

/// Report `msg` on the progress display, or log it when the display is hidden
/// — [`MultiProgress::println`] writes nothing at all there, so the phase
/// announcements around the bars would otherwise be lost in exactly the runs
/// that depend on the status lines.
pub fn println_or_log(m: &MultiProgress, msg: impl AsRef<str>) -> std::io::Result<()> {
    if m.is_hidden() {
        info!(target: LOG_TARGET_PROGRESS, "{}", msg.as_ref());
        Ok(())
    } else {
        m.println(msg)
    }
}

/// The progress display for a restore: one that draws its bars on the
/// terminal, or a hidden one — whose bars report through periodic status logs
/// instead — when `disable_progress_bar` is set.
///
/// A display bound to a non-terminal output stream is hidden either way, so
/// callers get the status logs there without passing the flag.
pub fn make_multi_progress(disable_progress_bar: bool) -> MultiProgress {
    if disable_progress_bar {
        MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
    } else {
        MultiProgress::new()
    }
}

/// What a progress bar's position counts, used to render its status lines.
#[derive(Clone, Copy)]
pub enum ProgressUnit {
    /// The position is a number of bytes.
    Bytes,
    /// The position counts items named by the given plural noun, e.g. "files".
    Count(&'static str),
}

/// Reports a progress bar's state once per second for as long as it runs:
/// mirrors `counter` into the bar's position if one was given, and logs a
/// status line carrying the same totals, rate and ETA the bar shows whenever
/// the bar itself can't be drawn.
///
/// Finish the bar through [`Self::finish_with_message`] or
/// [`Self::finish_and_clear`] rather than on the bar itself, so the final
/// status line is logged even when the bar finishes before the first second is
/// up. Dropping the ticker stops the reporting.
pub struct ProgressTicker {
    bar: ProgressBar,
    phase: &'static str,
    unit: ProgressUnit,
    task: Option<JoinHandle<()>>,
}

impl ProgressTicker {
    /// Starts reporting `bar`, whose position counts `unit` and whose progress
    /// is logged under `phase`, e.g. "Downloading files".
    ///
    /// When a `counter` is given, the bar's position is taken from it once per
    /// second rather than being advanced by the caller.
    pub fn spawn(
        bar: ProgressBar,
        phase: &'static str,
        unit: ProgressUnit,
        counter: Option<Arc<AtomicU64>>,
    ) -> Self {
        // A drawn bar renders its own totals, so there is only something to do
        // once per second if the bar is hidden or its position has to be
        // mirrored from a counter.
        let log_status = bar.is_hidden();
        let task = (log_status || counter.is_some()).then(|| {
            let bar = bar.clone();
            tokio::spawn(async move {
                while !bar.is_finished() {
                    if let Some(counter) = &counter {
                        bar.set_position(counter.load(Ordering::Relaxed));
                    }
                    if log_status {
                        info!(
                            target: LOG_TARGET_PROGRESS,
                            "{}",
                            status_line(&bar, phase, &unit, None)
                        );
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            })
        });
        Self {
            bar,
            phase,
            unit,
            task,
        }
    }

    /// Finishes the bar with `msg`, leaving it on screen.
    pub fn finish_with_message(&self, msg: &'static str) {
        self.finish(msg, false);
    }

    /// Finishes the bar with `msg` and removes it from the display, for a
    /// phase whose completed bar isn't worth keeping.
    pub fn finish_and_clear(&self, msg: &'static str) {
        self.finish(msg, true);
    }

    /// The underlying bar, to advance it or set its message.
    pub fn bar(&self) -> &ProgressBar {
        &self.bar
    }

    fn finish(&self, msg: &'static str, clear: bool) {
        // Stop the ticker first so it can't log a periodic line after the
        // final one.
        self.stop();
        if clear {
            self.bar.finish_and_clear();
        } else {
            self.bar.finish_with_message(msg);
        }
        if self.bar.is_hidden() {
            info!(
                target: LOG_TARGET_PROGRESS,
                "{}",
                status_line(&self.bar, self.phase, &self.unit, Some(msg))
            );
        }
    }

    fn stop(&self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl Drop for ProgressTicker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Renders `bar`'s state as one log line: elapsed time, phase, how far it has
/// got, its rate and ETA, and finally either `done_msg` or the bar's own
/// message.
///
/// The rate and ETA are left out until the bar has moved far enough to
/// estimate them, and the ETA also once the bar has finished.
fn status_line(
    bar: &ProgressBar,
    phase: &str,
    unit: &ProgressUnit,
    done_msg: Option<&str>,
) -> String {
    let pos = bar.position();
    // Every snapshot bar is created with a length; falling back to the
    // position keeps a lengthless one from reporting a total of zero.
    let len = bar.length().unwrap_or(pos);
    let progress = match unit {
        ProgressUnit::Bytes => format!("{}/{}", HumanBytes(pos), HumanBytes(len)),
        ProgressUnit::Count(unit) => format!("{}/{} {unit}", HumanCount(pos), HumanCount(len)),
    };
    let mut line = format!("[{}] {phase}: {progress}", FormattedDuration(bar.elapsed()));
    let rate = bar.per_sec();
    if rate > 0.0 {
        let rate = match unit {
            ProgressUnit::Bytes => format!("{}/s", HumanBytes(rate as u64)),
            ProgressUnit::Count(unit) => format!("{rate:.1} {unit}/s"),
        };
        if bar.is_finished() {
            line.push_str(&format!(" ({rate})"));
        } else {
            line.push_str(&format!(" ({rate}, ETA {})", HumanDuration(bar.eta())));
        }
    }
    let msg: Cow<'_, str> = done_msg.map_or_else(|| bar.message().into(), Into::into);
    if !msg.is_empty() {
        line.push_str(&format!(" — {msg}"));
    }
    line
}

/// Fetch the combined size in bytes of every path in `paths` from the remote
/// store with bounded concurrency, rendering a progress bar on `m` while the
/// lookups run. Returns `None` after logging a warning if any lookup fails —
/// a partial sum would misstate the total: progress reporting is best-effort
/// and must never fail a download.
pub async fn fetch_total_bytes(
    remote_object_store: &Arc<dyn ObjectStoreGetExt>,
    paths: Vec<Path>,
    concurrency: usize,
    m: &MultiProgress,
) -> Option<u64> {
    let bar = m.add(
        ProgressBar::new(paths.len() as u64).with_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] {wide_bar} Fetching file sizes: {pos}/{len} (ETA {eta})",
            )
            .unwrap(),
        ),
    );
    steady_tick_when_drawn(&bar);
    let ticker = ProgressTicker::spawn(
        bar.clone(),
        "Fetching file sizes",
        ProgressUnit::Count("files"),
        None,
    );
    let mut stream = futures::stream::iter(paths)
        .map(|path| {
            let store = remote_object_store.clone();
            let bar = bar.clone();
            async move {
                // Sizes are best-effort: retry briefly so a single transient
                // error out of thousands of lookups doesn't hide the totals,
                // but give up quickly rather than stall the restore.
                let size = retry(size_lookup_backoff(), || async {
                    store.object_size(&path).await.map_err(|e| {
                        if is_permanent_download_error(&e) {
                            backoff::Error::permanent(e)
                        } else {
                            backoff::Error::transient(e)
                        }
                    })
                })
                .await;
                bar.inc(1);
                (path, size)
            }
        })
        .buffer_unordered(concurrency);
    let mut total_bytes = 0u64;
    while let Some((path, size)) = stream.next().await {
        match size {
            Ok(size) => total_bytes += size,
            Err(err) => {
                warn!("size lookup for {path} failed, download totals will not be shown: {err:?}");
                // Dropping the stream cancels the remaining lookups rather
                // than waiting for every one to finish first.
                ticker.finish_and_clear("Size lookup failed");
                return None;
            }
        }
    }
    ticker.finish_and_clear("File sizes fetched");
    Some(total_bytes)
}

/// Repaints `bar` on a timer so it stays current while its work is in flight,
/// rather than only when the caller advances it. A hidden bar is never
/// repainted; its [`ProgressTicker`] reports it instead.
fn steady_tick_when_drawn(bar: &ProgressBar) {
    if !bar.is_hidden() {
        bar.enable_steady_tick(Duration::from_millis(100));
    }
}

/// Whether `err` is a download failure that retrying cannot fix: a missing
/// file or denied access.
pub(crate) fn is_permanent_download_error(err: &anyhow::Error) -> bool {
    classify_download_failure(err) == DownloadFailure::Permanent
}

fn size_lookup_backoff() -> backoff::ExponentialBackoff {
    backoff::ExponentialBackoff {
        max_elapsed_time: Some(Duration::from_secs(3)),
        ..Default::default()
    }
}

/// A download progress bar added to `m`: byte-denominated when `total_bytes`
/// is known (indicatif renders the size totals, download speed, and ETA; the
/// file counts go to the message), file-count based otherwise.
///
/// `phase` is rendered verbatim at the start of the bar line, e.g.
/// "Downloading files".
pub struct DownloadProgressBar {
    bar: ProgressBar,
    multi_progress: MultiProgress,
    num_files: u64,
    files_done: AtomicU64,
    byte_denominated: bool,
    ticker: ProgressTicker,
    // Every byte received, failed attempts included.
    bytes_received: Arc<AtomicU64>,
}

impl DownloadProgressBar {
    pub fn new(
        m: &MultiProgress,
        phase: &'static str,
        num_files: u64,
        total_bytes: Option<u64>,
    ) -> Self {
        // A single-file download has no file counts to carry alongside its
        // bytes, so it leaves the bar's message out entirely.
        let msg = if num_files > 1 { " — {msg}" } else { "" };
        let bar = match total_bytes {
            Some(total_bytes) => ProgressBar::new(total_bytes).with_style(
                ProgressStyle::with_template(&format!(
                    "[{{elapsed_precise}}] {{wide_bar}} {phase}: \
                     {{binary_bytes}}/{{binary_total_bytes}} ({{binary_bytes_per_sec}}, \
                     ETA {{eta}}){msg}"
                ))
                .unwrap(),
            ),
            None => ProgressBar::new(num_files).with_style(
                ProgressStyle::with_template(&format!(
                    "[{{elapsed_precise}}] {{wide_bar}} {phase}: {{pos}}/{{len}} files \
                     (ETA {{eta}}){msg}"
                ))
                .unwrap(),
            ),
        };
        let bar = m.add(bar);
        steady_tick_when_drawn(&bar);
        let unit = match total_bytes {
            Some(_) => ProgressUnit::Bytes,
            None => ProgressUnit::Count("files"),
        };
        Self {
            bar: bar.clone(),
            multi_progress: m.clone(),
            num_files,
            files_done: AtomicU64::new(0),
            byte_denominated: total_bytes.is_some(),
            ticker: ProgressTicker::spawn(bar, phase, unit, None),
            bytes_received: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Record `n` freshly received bytes of an in-flight download.
    pub fn add_bytes(&self, n: u64) {
        self.bytes_received.fetch_add(n, Ordering::Relaxed);
        if self.byte_denominated {
            self.bar.inc(n);
        }
    }

    /// Counts every byte [`Self::add_bytes`] recorded, including those that
    /// [`Self::remove_bytes`] rolled back.
    pub(crate) fn bytes_received(&self) -> Arc<AtomicU64> {
        self.bytes_received.clone()
    }

    /// Roll back bytes recorded by a failed download attempt, so the retry
    /// doesn't count them twice.
    pub fn remove_bytes(&self, n: u64) {
        if self.byte_denominated {
            // `dec` is atomic, so it does not race with the `add_bytes` and
            // `remove_bytes` calls of other downloads, but it wraps below zero.
            // The bound and `dec` are not one atomic step.
            self.bar.dec(n.min(self.bar.position()));
        }
    }

    /// Record one fully downloaded file, whose bytes were already recorded
    /// with [`Self::add_bytes`] as they arrived.
    pub fn file_done(&self) {
        let files_done = self.files_done.fetch_add(1, Ordering::Relaxed) + 1;
        if self.byte_denominated {
            self.bar
                .set_message(format!("{files_done}/{} files", self.num_files));
        } else {
            self.bar.inc(1);
        }
    }

    /// Records that both download phases are done, under the message `msg`.
    pub fn finish_with_message(&self, msg: &'static str) {
        self.ticker.finish_with_message(msg);
    }

    /// The underlying bar, e.g. to read its position in tests.
    pub fn bar(&self) -> &ProgressBar {
        &self.bar
    }

    /// The display the bar was added to.
    pub(crate) fn multi_progress(&self) -> &MultiProgress {
        &self.multi_progress
    }
}

/// Makes one attempt to download `src` from `store`, recording received chunks
/// on `progress` as they arrive. A failed attempt's bytes are rolled back so
/// that a retry doesn't count them twice. An empty response counts as a failed
/// attempt: no snapshot file is legitimately empty, and a store may serve one
/// transiently.
pub(crate) async fn download_attempt<S: ObjectStoreGetExt>(
    store: &S,
    src: &Path,
    progress: &DownloadProgressBar,
) -> Result<Bytes, FailedAttempt> {
    let start = Instant::now();
    let attempt_bytes = AtomicU64::new(0);
    store
        .get_bytes_with_progress(src, &|n| {
            attempt_bytes.fetch_add(n, Ordering::Relaxed);
            progress.add_bytes(n);
        })
        .await
        .and_then(|bytes| {
            ensure!(!bytes.is_empty(), "downloaded empty file {src}");
            Ok(bytes)
        })
        .map_err(|error| {
            progress.remove_bytes(attempt_bytes.load(Ordering::Relaxed));
            FailedAttempt::Download {
                error,
                took: start.elapsed(),
            }
        })
}

/// Download `src` from `store` with retries, recording received chunks on
/// `progress` as they arrive. A failed attempt's bytes are rolled back so the
/// retry doesn't count them twice. An empty response counts as a failed
/// attempt.
///
/// The attempts follow `retries`. A missing file or denied access is not
/// retried.
pub(crate) async fn get_with_progress<S: ObjectStoreGetExt>(
    store: &S,
    src: &Path,
    progress: &DownloadProgressBar,
    retries: &DownloadRetries,
) -> Result<Bytes> {
    let mut parallel_downloads = ParallelDownloads::new(NonZeroUsize::MIN);
    let mut queue = DownloadQueue::new(
        [(src.clone(), ())],
        |_path: &Path, _file: &()| download_attempt(store, src, progress).boxed(),
        &mut parallel_downloads,
        retries.clone(),
        progress.multi_progress().clone(),
        progress.bytes_received(),
    );
    let ((), bytes) = queue
        .next()
        .await
        .context("the download queue of one file returned no file")??;
    Ok(bytes)
}

/// Download the single file `src` from `store` with retries, reporting the
/// bytes as they arrive on a bar of its own under `phase` — for a file big
/// enough that a restore shouldn't sit silent while it downloads. The retries
/// follow [`get_with_progress`].
pub(crate) async fn get_single_file_with_progress<S: ObjectStoreGetExt>(
    store: &S,
    src: &Path,
    phase: &'static str,
    m: &MultiProgress,
    retries: &DownloadRetries,
) -> Result<Bytes> {
    // The size only feeds the bar's totals, so a failed lookup costs the size
    // and ETA rather than the download.
    let total_bytes = store.object_size(src).await.ok();
    let progress = DownloadProgressBar::new(m, phase, 1, total_bytes);
    let bytes = get_with_progress(store, src, &progress, retries).await?;
    progress.finish_with_message("Download complete");
    Ok(bytes)
}

/// Copy every `(path, sha3_digest)` in `files` from `src_store` to
/// `dest_store`, recording downloaded chunks and each completed file on
/// `progress`. A download whose bytes don't hash to its manifest digest — a
/// truncated file, say — is tried a few times and never written to
/// `dest_store`.
///
/// No more downloads run at once than the limit of `parallel_downloads`,
/// which goes down when the server throttles them or they keep failing, and
/// up again after a run of successful downloads; it keeps its changes for
/// later downloads. A failed download is retried after a pause, while other
/// files download, as `retries` says.
///
/// # Errors
///
/// Fails on the first write that fails, on the first download that fails with
/// a missing file or denied access, on the first file that still fails after
/// its retries used up the retry timeout, on the first failed retry when no
/// download made progress for the retry timeout, and on the first file whose
/// bytes did not match the manifest checksum in a few attempts.
pub(crate) async fn copy_files_with_progress<S: ObjectStoreGetExt, D: ObjectStorePutExt>(
    files: &[(Path, [u8; 32])],
    src_store: &S,
    dest_store: &D,
    parallel_downloads: &mut ParallelDownloads,
    progress: &DownloadProgressBar,
    retries: &DownloadRetries,
) -> Result<()> {
    let mut queue = DownloadQueue::new(
        files
            .iter()
            .map(|(path, sha3_digest)| (path.clone(), *sha3_digest)),
        |path: &Path, sha3_digest: &[u8; 32]| {
            copy_attempt(path.clone(), *sha3_digest, src_store, dest_store, progress).boxed()
        },
        parallel_downloads,
        retries.clone(),
        progress.multi_progress().clone(),
        progress.bytes_received(),
    );
    while let Some(copied) = queue.next().await {
        copied?;
        progress.file_done();
    }
    Ok(())
}

/// Makes one attempt to copy `path` for [`copy_files_with_progress`].
async fn copy_attempt<S: ObjectStoreGetExt, D: ObjectStorePutExt>(
    path: Path,
    sha3_digest: [u8; 32],
    src_store: &S,
    dest_store: &D,
    progress: &DownloadProgressBar,
) -> Result<(), FailedAttempt> {
    let start = Instant::now();
    let bytes = download_attempt(src_store, &path, progress).await?;
    let num_bytes = bytes.len() as u64;
    let computed = Sha3_256::digest(&bytes).digest;
    if computed != sha3_digest {
        // A retry counts the bytes again.
        progress.remove_bytes(num_bytes);
        return Err(FailedAttempt::WrongChecksum {
            error: anyhow::anyhow!(
                "downloaded {path} does not match the manifest checksum: computed {computed:?}, \
                 expected {sha3_digest:?}"
            ),
            took: start.elapsed(),
        });
    }
    dest_store.put_bytes(&path, bytes).await.map_err(|e| {
        progress.remove_bytes(num_bytes);
        FailedAttempt::Other(e.context(format!("failed to write {path}")))
    })
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        num::NonZeroUsize,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use anyhow::Result;
    use async_trait::async_trait;
    use bytes::Bytes;
    use fastcrypto::hash::{HashFunction, Sha3_256};
    use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, TermLike};
    use iota_config::object_storage_config::{ObjectStoreConfig, ObjectStoreType};
    use iota_storage::object_store::{ObjectStoreGetExt, ObjectStorePutExt};
    use object_store::{ObjectStore, memory::InMemory, path::Path};
    use tracing_subscriber::fmt::MakeWriter;

    use super::{
        DEFAULT_DOWNLOAD_RETRY_TIMEOUT, DownloadProgressBar, ProgressTicker, ProgressUnit,
        copy_files_with_progress, fetch_total_bytes, get_with_progress, println_or_log,
        status_line,
    };
    use crate::{
        download_queue::{DownloadFailure, DownloadRetries, ParallelDownloads, constant_pauses},
        tests::{capture_default_tool_logs, operator_lines},
    };

    fn hidden_multi_progress() -> MultiProgress {
        MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
    }

    fn parallel_downloads(max: usize) -> ParallelDownloads {
        ParallelDownloads::new(NonZeroUsize::new(max).unwrap())
    }

    /// Copies `files` with at most `max_parallel_downloads` at once and the
    /// default pauses between the attempts of a file.
    async fn copy_files<S: ObjectStoreGetExt, D: ObjectStorePutExt>(
        files: &[(Path, [u8; 32])],
        src_store: &S,
        dest_store: &D,
        max_parallel_downloads: usize,
        progress: &DownloadProgressBar,
        retry_timeout: Duration,
    ) -> Result<()> {
        copy_files_with_progress(
            files,
            src_store,
            dest_store,
            &mut parallel_downloads(max_parallel_downloads),
            progress,
            &DownloadRetries::new(retry_timeout),
        )
        .await
    }

    /// The manifest digest of a file with contents `bytes`.
    fn sha3(bytes: &[u8]) -> [u8; 32] {
        Sha3_256::digest(bytes).digest
    }

    /// A terminal that accepts every write, so that bars added to the
    /// resulting display count as drawn rather than hidden.
    #[derive(Debug)]
    struct DrawnTerm;

    impl TermLike for DrawnTerm {
        fn width(&self) -> u16 {
            80
        }

        fn move_cursor_up(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_down(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_right(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_left(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn write_line(&self, _s: &str) -> io::Result<()> {
            Ok(())
        }

        fn write_str(&self, _s: &str) -> io::Result<()> {
            Ok(())
        }

        fn clear_line(&self) -> io::Result<()> {
            Ok(())
        }

        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    fn drawn_multi_progress() -> MultiProgress {
        MultiProgress::with_draw_target(ProgressDrawTarget::term_like(Box::new(DrawnTerm)))
    }

    /// Everything logged by `f` on the calling thread.
    fn captured_logs(f: impl FnOnce()) -> String {
        #[derive(Clone)]
        struct Sink(Arc<Mutex<Vec<u8>>>);

        impl io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl MakeWriter<'_> for Sink {
            type Writer = Self;

            fn make_writer(&self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Sink(buf.clone()))
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let logs = buf.lock().unwrap().clone();
        String::from_utf8(logs).expect("log output is not valid UTF-8")
    }

    /// A status line carries the same totals, rate and ETA as the bar, and
    /// leaves the rate and ETA out until there is progress to estimate from.
    #[tokio::test]
    async fn test_status_line_reports_totals_rate_and_eta() {
        let bar = hidden_multi_progress().add(ProgressBar::new(100));

        let line = status_line(&bar, "Downloading files", &ProgressUnit::Bytes, None);
        assert!(line.ends_with("Downloading files: 0 B/100 B"), "{line}");

        bar.inc(50);
        bar.set_message("1/2 files");
        let line = status_line(&bar, "Downloading files", &ProgressUnit::Bytes, None);
        assert!(line.contains("Downloading files: 50 B/100 B ("), "{line}");
        assert!(line.contains("B/s, ETA "), "{line}");
        assert!(line.ends_with(" — 1/2 files"), "{line}");

        // A counting bar names what it counts instead.
        let line = status_line(
            &bar,
            "Checksumming ref files",
            &ProgressUnit::Count("ref files"),
            None,
        );
        assert!(
            line.contains("Checksumming ref files: 50/100 ref files ("),
            "{line}"
        );
        assert!(line.contains(" ref files/s, ETA "), "{line}");
    }

    /// The final line is logged whenever the phase ends, even if the bar
    /// finished before the first second was up, and it reports the finishing
    /// message rather than an ETA.
    #[tokio::test]
    async fn test_finish_logs_a_final_status_line_immediately() {
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading files", 2, Some(8));

        let logs = captured_logs(|| progress.finish_with_message("Download complete"));
        assert!(logs.contains("Downloading files: 8 B/8 B"), "{logs}");
        assert!(logs.ends_with("— Download complete\n"), "{logs}");
        assert!(!logs.contains("ETA"), "{logs}");
    }

    /// A hidden display drops everything handed to `MultiProgress::println`,
    /// so the phase announcements around the bars are logged there instead.
    #[tokio::test]
    async fn test_phase_announcements_are_logged_when_the_display_is_hidden() {
        let hidden = hidden_multi_progress();
        let logs = captured_logs(|| {
            println_or_log(&hidden, "Loading genesis from genesis.blob").expect("hidden println");
        });
        assert!(logs.contains("Loading genesis from genesis.blob"), "{logs}");

        // A drawn display prints them itself, with no log line.
        let drawn = drawn_multi_progress();
        let logs = captured_logs(|| {
            println_or_log(&drawn, "Loading genesis from genesis.blob").expect("drawn println");
        });
        assert!(logs.is_empty(), "{logs}");
    }

    /// A bar the terminal can draw reports through the display, so it logs no
    /// status lines at all.
    #[tokio::test]
    async fn test_a_drawn_bar_logs_no_status_lines() {
        let bar = drawn_multi_progress().add(ProgressBar::new(1));
        assert!(!bar.is_hidden());
        let ticker = ProgressTicker::spawn(bar, "Downloading files", ProgressUnit::Bytes, None);

        let logs = captured_logs(|| ticker.finish_with_message("Download complete"));
        assert!(logs.is_empty(), "{logs}");
    }

    /// A bar handed a counter has its position taken from it, rather than
    /// being advanced by the caller.
    #[tokio::test(start_paused = true)]
    async fn test_ticker_mirrors_the_counter_into_the_bar() {
        let counter = Arc::new(AtomicU64::new(0));
        let ticker = ProgressTicker::spawn(
            hidden_multi_progress().add(ProgressBar::new(100)),
            "Accumulating ref files",
            ProgressUnit::Count("ref files"),
            Some(counter.clone()),
        );

        counter.store(7, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(ticker.bar().position(), 7);
    }

    #[tokio::test]
    async fn test_copy_files_with_progress_advances_by_bytes() -> anyhow::Result<()> {
        let src_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        src_store
            .put_bytes(&Path::from("a"), Bytes::from_static(b"12345"))
            .await?;
        src_store
            .put_bytes(&Path::from("b"), Bytes::from_static(b"123"))
            .await?;
        let files = [
            (Path::from("a"), sha3(b"12345")),
            (Path::from("b"), sha3(b"123")),
        ];

        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 2, Some(8));
        copy_files(
            &files,
            &src_store,
            &dest_store,
            2,
            &progress,
            DEFAULT_DOWNLOAD_RETRY_TIMEOUT,
        )
        .await?;
        assert_eq!(progress.bar().length(), Some(8));
        assert_eq!(progress.bar().position(), 8);
        assert_eq!(progress.bar().message(), "2/2 files");
        assert_eq!(
            dest_store.get_bytes(&Path::from("a")).await?.to_vec(),
            b"12345"
        );
        Ok(())
    }

    /// Removing more bytes than the bar holds leaves the position at zero
    /// instead of wrapping around.
    #[tokio::test]
    async fn test_remove_bytes_stops_at_zero() {
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(10));
        progress.add_bytes(3);
        progress.remove_bytes(5);
        assert_eq!(progress.bar().position(), 0);
        progress.add_bytes(4);
        progress.remove_bytes(1);
        assert_eq!(progress.bar().position(), 3);
    }

    /// Downloads on several threads add and remove bytes at the same time. No
    /// update is lost, so the position ends where it started. It starts above
    /// zero: at zero a lost update would be masked when the position is
    /// clamped, and only the last updates would count.
    #[tokio::test]
    async fn test_remove_bytes_does_not_lose_concurrent_updates() {
        const NUM_THREADS: u64 = 8;
        const NUM_ROUNDS: usize = 50_000;
        const START_POSITION: u64 = 1 << 30;
        let progress = Arc::new(DownloadProgressBar::new(
            &hidden_multi_progress(),
            "Downloading",
            1,
            Some(1 << 40),
        ));
        progress.add_bytes(START_POSITION);
        let start = Arc::new(std::sync::Barrier::new(NUM_THREADS as usize));
        let threads: Vec<_> = (1..=NUM_THREADS)
            .map(|num_bytes| {
                let progress = progress.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    for _ in 0..NUM_ROUNDS {
                        progress.add_bytes(num_bytes);
                        progress.remove_bytes(num_bytes);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(progress.bar().position(), START_POSITION);
    }

    /// An empty response is retried like a failed attempt instead of failing
    /// the whole copy, since a store may serve one transiently.
    #[tokio::test(start_paused = true)]
    async fn test_copy_files_with_progress_retries_empty_download() -> anyhow::Result<()> {
        let src_store = FlakyStore::new(FailedAttempt::Respond(Bytes::new()), 1, b"12345");
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let files = [(Path::from("a.ref"), sha3(b"12345"))];

        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(5));
        copy_files(
            &files,
            &src_store,
            &dest_store,
            1,
            &progress,
            DEFAULT_DOWNLOAD_RETRY_TIMEOUT,
        )
        .await?;
        assert_eq!(
            dest_store.get_bytes(&Path::from("a.ref")).await?.to_vec(),
            b"12345"
        );
        assert_eq!(progress.bar().position(), 5);
        Ok(())
    }

    /// A download whose bytes don't hash to the manifest digest — a truncated
    /// file, say — is tried three times and never written to the destination,
    /// and its bytes no longer count as downloaded.
    #[tokio::test(start_paused = true)]
    async fn a_download_whose_checksum_does_not_match_is_tried_three_times_and_not_written() {
        let src_store = FlakyStore::new(
            FailedAttempt::Respond(Bytes::from_static(b"123")),
            usize::MAX,
            b"12345",
        );
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let files = [(Path::from("a.ref"), sha3(b"12345"))];

        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(5));
        let error = copy_files(
            &files,
            &src_store,
            &dest_store,
            1,
            &progress,
            DEFAULT_DOWNLOAD_RETRY_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("does not match the manifest checksum"),
            "{error:#}"
        );
        assert_eq!(src_store.num_attempts(), 3);
        assert!(dest_store.get_bytes(&Path::from("a.ref")).await.is_err());
        assert_eq!(progress.bar().position(), 0);
    }

    #[tokio::test]
    async fn test_copy_files_with_progress_falls_back_to_file_counts() -> anyhow::Result<()> {
        let src_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        src_store
            .put_bytes(&Path::from("a"), Bytes::from_static(b"12345"))
            .await?;
        src_store
            .put_bytes(&Path::from("b"), Bytes::from_static(b"123"))
            .await?;
        let files = [
            (Path::from("a"), sha3(b"12345")),
            (Path::from("b"), sha3(b"123")),
        ];

        // An unknown total byte size means the bar counts files instead.
        let progress = DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 2, None);
        copy_files(
            &files,
            &src_store,
            &dest_store,
            2,
            &progress,
            DEFAULT_DOWNLOAD_RETRY_TIMEOUT,
        )
        .await?;
        assert_eq!(progress.bar().length(), Some(2));
        assert_eq!(progress.bar().position(), 2);
        Ok(())
    }

    /// How a failed attempt of [`FlakyStore`] goes wrong.
    #[derive(Clone)]
    enum FailedAttempt {
        /// Returns these bytes as if they were the file.
        Respond(Bytes),
        /// Emits a partial chunk, then fails.
        FailAfterPartialChunk,
        /// Fails with this HTTP status.
        FailWithStatus(http::StatusCode),
    }

    /// Store whose first `num_failed_attempts` download attempts go wrong as
    /// `failed_attempt` says, and so do the attempts that
    /// [`Self::with_failed_attempts_at`] names. Every other attempt returns
    /// `payload`.
    struct FlakyStore {
        failed_attempt: FailedAttempt,
        num_failed_attempts: usize,
        // Numbers of further attempts that go wrong, from 0.
        failed_attempt_numbers: Vec<usize>,
        payload: Bytes,
        attempt_duration: Duration,
        num_attempts: AtomicUsize,
        // The path of every attempt, in order.
        attempted_paths: Mutex<Vec<String>>,
    }

    impl FlakyStore {
        fn new(
            failed_attempt: FailedAttempt,
            num_failed_attempts: usize,
            payload: &'static [u8],
        ) -> Self {
            Self {
                failed_attempt,
                num_failed_attempts,
                failed_attempt_numbers: Vec::new(),
                payload: Bytes::from_static(payload),
                attempt_duration: Duration::ZERO,
                num_attempts: AtomicUsize::new(0),
                attempted_paths: Mutex::new(Vec::new()),
            }
        }

        /// The attempts with these numbers, from 0, go wrong too.
        fn with_failed_attempts_at(mut self, attempt_numbers: &[usize]) -> Self {
            self.failed_attempt_numbers = attempt_numbers.to_vec();
            self
        }

        /// Every attempt waits `duration` before it receives bytes or fails.
        fn with_attempt_duration(mut self, duration: Duration) -> Self {
            self.attempt_duration = duration;
            self
        }

        fn num_attempts(&self) -> usize {
            self.num_attempts.load(Ordering::SeqCst)
        }

        /// The path of every attempt, in order.
        fn attempted_paths(&self) -> Vec<String> {
            self.attempted_paths.lock().unwrap().clone()
        }
    }

    impl std::fmt::Display for FlakyStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "flaky")
        }
    }

    #[async_trait]
    impl ObjectStoreGetExt for FlakyStore {
        async fn get_bytes(&self, src: &Path) -> Result<Bytes> {
            self.get_bytes_with_progress(src, &|_| {}).await
        }

        async fn get_bytes_with_progress(
            &self,
            src: &Path,
            on_bytes: &(dyn Fn(u64) + Send + Sync),
        ) -> Result<Bytes> {
            self.attempted_paths.lock().unwrap().push(src.to_string());
            let attempt_number = self.num_attempts.fetch_add(1, Ordering::SeqCst);
            if !self.attempt_duration.is_zero() {
                tokio::time::sleep(self.attempt_duration).await;
            }
            if attempt_number < self.num_failed_attempts
                || self.failed_attempt_numbers.contains(&attempt_number)
            {
                match &self.failed_attempt {
                    FailedAttempt::Respond(response) => {
                        on_bytes(response.len() as u64);
                        return Ok(response.clone());
                    }
                    FailedAttempt::FailAfterPartialChunk => {
                        on_bytes(3);
                        anyhow::bail!("transient failure after a partial chunk");
                    }
                    FailedAttempt::FailWithStatus(status) => {
                        let response = reqwest::Response::from(
                            http::Response::builder().status(*status).body("").unwrap(),
                        );
                        return Err(response.error_for_status().unwrap_err().into());
                    }
                }
            }
            on_bytes(self.payload.len() as u64);
            Ok(self.payload.clone())
        }

        async fn exists(&self, _src: &Path) -> Result<bool> {
            Ok(true)
        }

        async fn object_size(&self, _src: &Path) -> Result<u64> {
            Ok(self.payload.len() as u64)
        }
    }

    /// A failed attempt's partially counted bytes are rolled back, so the
    /// retry's bytes aren't counted on top of them.
    #[tokio::test(start_paused = true)]
    async fn test_get_with_progress_rolls_back_failed_attempt() -> Result<()> {
        let store = FlakyStore::new(FailedAttempt::FailAfterPartialChunk, 1, b"12345");
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(5));

        let bytes = get_with_progress(
            &store,
            &Path::from("a"),
            &progress,
            &DownloadRetries::new(DEFAULT_DOWNLOAD_RETRY_TIMEOUT),
        )
        .await?;
        assert_eq!(bytes.to_vec(), b"12345");
        assert_eq!(progress.bar().position(), 5);
        Ok(())
    }

    /// A download the server throttles is retried, and the number of parallel
    /// downloads goes down.
    #[tokio::test(start_paused = true)]
    async fn a_throttled_attempt_is_retried_and_reduces_the_limit() {
        let src_store = FlakyStore::new(
            FailedAttempt::FailWithStatus(http::StatusCode::TOO_MANY_REQUESTS),
            1,
            b"12345",
        );
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let files = [(Path::from("a.ref"), sha3(b"12345"))];
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(5));
        let mut parallel_downloads = parallel_downloads(8);

        copy_files_with_progress(
            &files,
            &src_store,
            &dest_store,
            &mut parallel_downloads,
            &progress,
            &DownloadRetries::new(DEFAULT_DOWNLOAD_RETRY_TIMEOUT),
        )
        .await
        .unwrap();
        assert_eq!(src_store.num_attempts(), 2);
        assert_eq!(parallel_downloads.limit(), 4);
    }

    /// A missing file is not retried.
    #[tokio::test]
    async fn a_missing_file_is_not_retried() {
        let store = FlakyStore::new(
            FailedAttempt::FailWithStatus(http::StatusCode::NOT_FOUND),
            1,
            b"12345",
        );
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(5));

        get_with_progress(
            &store,
            &Path::from("a"),
            &progress,
            &DownloadRetries::new(DEFAULT_DOWNLOAD_RETRY_TIMEOUT),
        )
        .await
        .unwrap_err();
        assert_eq!(store.num_attempts(), 1);
    }

    /// A file that pauses between two attempts does not count as a running
    /// download: with a limit of one, another file downloads while the first
    /// one pauses.
    #[tokio::test(start_paused = true)]
    async fn another_file_downloads_during_the_pause_between_two_attempts_of_a_file() {
        let src_store = FlakyStore::new(FailedAttempt::FailAfterPartialChunk, 1, b"12345");
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let files = ["a.ref", "b.ref"].map(|name| (Path::from(name), sha3(b"12345")));
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 2, Some(10));
        let mut parallel_downloads = parallel_downloads(2);
        parallel_downloads.record_failure(
            &Path::from("x"),
            DownloadFailure::Throttled,
            0,
            tokio::time::Instant::now(),
        );
        assert_eq!(parallel_downloads.limit(), 1);

        copy_files_with_progress(
            &files,
            &src_store,
            &dest_store,
            &mut parallel_downloads,
            &progress,
            &DownloadRetries::new(DEFAULT_DOWNLOAD_RETRY_TIMEOUT),
        )
        .await
        .unwrap();
        assert_eq!(src_store.attempted_paths(), ["a.ref", "b.ref", "a.ref"]);
        assert_eq!(progress.bar().position(), 10);
    }

    /// The attempts of a file and the pauses between them end once they have
    /// used up the retry timeout. Every attempt fails at once, and the clock
    /// is paused, so the pauses take no real time.
    #[tokio::test(start_paused = true)]
    async fn the_retries_of_a_file_end_when_they_used_up_the_retry_timeout() {
        const RETRY_TIMEOUT: Duration = Duration::from_secs(10);
        let store = FlakyStore::new(FailedAttempt::FailAfterPartialChunk, usize::MAX, b"12345");
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(5));
        let start = tokio::time::Instant::now();

        // The pauses take at most the retry timeout. Twice that only keeps
        // retries that do not end from hanging the test.
        let error = tokio::time::timeout(
            RETRY_TIMEOUT * 2,
            get_with_progress(
                &store,
                &Path::from("a.ref"),
                &progress,
                &DownloadRetries::new(RETRY_TIMEOUT),
            ),
        )
        .await
        .expect("the retries must end")
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("transient failure after a partial chunk"),
            "{error:#}"
        );
        assert!(start.elapsed() <= RETRY_TIMEOUT, "{:?}", start.elapsed());
        // Pause k (from 0) is drawn from 0.5 s * 1.5^k, plus or minus 50 %:
        // between 0.25 s * 1.5^k and 0.75 s * 1.5^k. The 60 s cap is not
        // reached here. Eight pauses take at least 0.5 s * (1.5^8 - 1) =
        // 12.3 s, more than the timeout, so there are at most seven pauses and
        // eight attempts. Four pauses take at most 1.5 s * (1.5^4 - 1) =
        // 6.1 s, so they always fit, with 3.9 s left for the attempts: at least
        // five attempts.
        let num_attempts = store.num_attempts();
        assert!(
            (5..=8).contains(&num_attempts),
            "{num_attempts} attempts in {RETRY_TIMEOUT:?}"
        );
    }

    /// A file whose attempts keep failing fails the whole copy once its retry
    /// time is used up, and nothing is written.
    #[tokio::test(start_paused = true)]
    async fn a_file_that_keeps_failing_fails_the_copy_when_its_retry_time_is_used_up() {
        const RETRY_TIMEOUT: Duration = Duration::from_secs(10);
        let src_store = FlakyStore::new(FailedAttempt::FailAfterPartialChunk, usize::MAX, b"12345");
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let files = [(Path::from("a.ref"), sha3(b"12345"))];
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(5));

        let error = copy_files(&files, &src_store, &dest_store, 1, &progress, RETRY_TIMEOUT)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("transient failure after a partial chunk"),
            "{error:#}"
        );
        assert!(
            src_store.num_attempts() >= 2,
            "{}",
            src_store.num_attempts()
        );
        assert!(dest_store.get_bytes(&Path::from("a.ref")).await.is_err());
        assert_eq!(progress.bar().position(), 0);
    }

    /// A failed size lookup for any path in the batch means the download
    /// totals will not be shown, rather than reporting a partial sum.
    #[tokio::test]
    async fn test_fetch_total_bytes_is_all_or_nothing() -> anyhow::Result<()> {
        let tmp_dir = tempfile::tempdir()?;
        std::fs::write(tmp_dir.path().join("present"), b"hello")?;
        std::fs::write(tmp_dir.path().join("other"), b"abc")?;
        let store_config = ObjectStoreConfig {
            object_store: Some(ObjectStoreType::File),
            directory: Some(tmp_dir.path().to_path_buf()),
            ..Default::default()
        };
        let store: Arc<dyn ObjectStoreGetExt> = Arc::new(store_config.make()?);

        let total = fetch_total_bytes(
            &store,
            vec![Path::from("present"), Path::from("other")],
            2,
            &hidden_multi_progress(),
        )
        .await;
        assert_eq!(total, Some(8));

        // Any failed lookup disables the displayed download totals entirely.
        let total = fetch_total_bytes(
            &store,
            vec![Path::from("present"), Path::from("missing")],
            2,
            &hidden_multi_progress(),
        )
        .await;
        assert!(total.is_none());
        Ok(())
    }

    /// When every download fails, the copy ends once the first file used up
    /// its retry time, and no more files are tried than downloads run at once.
    /// The attempts fail at once, and the clock is paused, so the pauses take
    /// no real time.
    #[tokio::test(start_paused = true)]
    async fn downloads_that_keep_failing_end_the_copy() {
        const RETRY_TIMEOUT: Duration = Duration::from_secs(10);
        let src_store = FlakyStore::new(FailedAttempt::FailAfterPartialChunk, usize::MAX, b"1");
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let files: Vec<_> = (0..5)
            .map(|i| (Path::from(format!("{i}.ref")), sha3(b"1")))
            .collect();
        let progress = DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 5, None);
        let start = tokio::time::Instant::now();

        // Twice the retry timeout only keeps retries that do not end from
        // hanging the test.
        let error = tokio::time::timeout(
            RETRY_TIMEOUT * 2,
            copy_files(&files, &src_store, &dest_store, 2, &progress, RETRY_TIMEOUT),
        )
        .await
        .expect("the copy must end")
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("transient failure after a partial chunk"),
            "{error:#}"
        );
        assert!(start.elapsed() <= RETRY_TIMEOUT, "{:?}", start.elapsed());
        let attempted_files: std::collections::BTreeSet<_> =
            src_store.attempted_paths().into_iter().collect();
        assert!(attempted_files.len() <= 2, "{attempted_files:?}");
    }

    /// A failed file is retried after a pause, and the copy goes on. With one
    /// download at a time, nothing else starts while a file waits for its
    /// next attempt. Here the first attempts of the first and the second file
    /// fail.
    #[tokio::test(start_paused = true)]
    async fn downloads_that_fail_with_successes_between_them_do_not_end_the_copy() {
        let src_store = FlakyStore::new(FailedAttempt::FailAfterPartialChunk, 0, b"12345")
            .with_failed_attempts_at(&[0, 2]);
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let files = ["a.ref", "b.ref", "c.ref"].map(|name| (Path::from(name), sha3(b"12345")));
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 3, Some(15));

        copy_files(
            &files,
            &src_store,
            &dest_store,
            1,
            &progress,
            DEFAULT_DOWNLOAD_RETRY_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(
            src_store.attempted_paths(),
            ["a.ref", "a.ref", "b.ref", "b.ref", "c.ref"]
        );
        for (path, _) in &files {
            assert_eq!(
                dest_store.get_bytes(path).await.unwrap().to_vec(),
                b"12345",
                "{path}"
            );
        }
        assert_eq!(progress.bar().position(), 15);
        assert_eq!(progress.bar().message(), "3/3 files");
    }

    /// A store whose every write fails.
    struct FailingWriteStore;

    #[async_trait]
    impl ObjectStorePutExt for FailingWriteStore {
        async fn put_bytes(&self, _src: &Path, _bytes: Bytes) -> Result<()> {
            anyhow::bail!("no space left on the test device")
        }
    }

    /// A failed write ends the copy at once, without a second attempt, and
    /// its bytes no longer count as downloaded.
    #[tokio::test]
    async fn a_failed_write_fails_the_copy_at_once() {
        let src_store = FlakyStore::new(FailedAttempt::FailAfterPartialChunk, 0, b"12345");
        let files = [(Path::from("a.ref"), sha3(b"12345"))];
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(5));

        let error = copy_files(
            &files,
            &src_store,
            &FailingWriteStore,
            1,
            &progress,
            DEFAULT_DOWNLOAD_RETRY_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("no space left on the test device"),
            "{error:#}"
        );
        assert_eq!(src_store.num_attempts(), 1);
        assert_eq!(progress.bar().position(), 0);
    }

    /// A store whose every attempt takes 100 s and then fails after a partial
    /// chunk.
    fn store_that_fails_slowly_after_a_partial_chunk() -> FlakyStore {
        FlakyStore::new(FailedAttempt::FailAfterPartialChunk, usize::MAX, b"12345")
            .with_attempt_duration(Duration::from_secs(100))
    }

    /// Retries for `timeout`, with pauses of 1 ms.
    fn retries_with_pauses_of_1_ms(timeout: Duration) -> DownloadRetries {
        DownloadRetries {
            timeout,
            pauses: constant_pauses(Duration::from_millis(1)),
        }
    }

    /// The lines about downloads in `log_path`, which
    /// [`capture_default_tool_logs`] wrote.
    fn download_lines(log_path: &std::path::Path) -> Vec<String> {
        operator_lines(&std::fs::read_to_string(log_path).unwrap())
            .into_iter()
            .filter(|line| line.starts_with("Download of "))
            .collect()
    }

    /// Bytes that failed attempts receive count as progress, so the copy goes
    /// on until a file used up its own retry time of 300 s. With a limit of
    /// one, a.ref and b.ref take turns, and no download succeeds: a.ref's
    /// third attempt fails at 500 s and ends the copy.
    #[tokio::test(start_paused = true)]
    async fn bytes_of_failed_attempts_keep_the_copy_going_until_a_files_retry_time_is_used_up() {
        let log_dir = iota_common::tempdir();
        let log_path = log_dir.path().join("log");
        let _log_guard = capture_default_tool_logs(&log_path).unwrap();
        let src_store = store_that_fails_slowly_after_a_partial_chunk();
        let dest_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let files = ["a.ref", "b.ref"].map(|name| (Path::from(name), sha3(b"12345")));
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 2, Some(10));
        let mut parallel_downloads = parallel_downloads(2);
        parallel_downloads.record_failure(
            &Path::from("x"),
            DownloadFailure::Throttled,
            0,
            tokio::time::Instant::now(),
        );
        let start = tokio::time::Instant::now();

        let error = copy_files_with_progress(
            &files,
            &src_store,
            &dest_store,
            &mut parallel_downloads,
            &progress,
            &retries_with_pauses_of_1_ms(Duration::from_secs(300)),
        )
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(500));
        assert_eq!(
            format!("{error:#}"),
            "failed to download a.ref: transient failure after a partial chunk"
        );
        assert_eq!(
            src_store.attempted_paths(),
            ["a.ref", "b.ref", "a.ref", "b.ref", "a.ref"]
        );
        assert_eq!(progress.bar().position(), 0);
        let cause = "transient failure after a partial chunk";
        assert_eq!(
            download_lines(&log_path),
            [
                format!(
                    "Download of a.ref failed, next attempt in 1ms (retried for 1m 40s of 5m 0s): \
                     {cause}"
                ),
                format!(
                    "Download of b.ref failed, next attempt in 1ms (retried for 1m 40s of 5m 0s): \
                     {cause}"
                ),
                format!(
                    "Download of a.ref failed, next attempt in 1ms (retried for 3m 20s of 5m 0s): \
                     {cause}"
                ),
                format!(
                    "Download of b.ref failed, next attempt in 1ms (retried for 3m 20s of 5m 0s): \
                     {cause}"
                ),
                format!("Download of a.ref failed, its retries ran out after 5m 0s: {cause}"),
            ]
        );
    }

    /// The bytes of a single file's failed attempts count as progress too: its
    /// download ends because its retry time of 300 s is used up, which the
    /// operator is told, and not because no download made progress for it.
    #[tokio::test(start_paused = true)]
    async fn bytes_of_failed_attempts_of_a_single_file_count_as_progress() {
        let log_dir = iota_common::tempdir();
        let log_path = log_dir.path().join("log");
        let _log_guard = capture_default_tool_logs(&log_path).unwrap();
        let store = store_that_fails_slowly_after_a_partial_chunk();
        let progress =
            DownloadProgressBar::new(&hidden_multi_progress(), "Downloading", 1, Some(5));
        let start = tokio::time::Instant::now();

        let error = get_with_progress(
            &store,
            &Path::from("a.ref"),
            &progress,
            &retries_with_pauses_of_1_ms(Duration::from_secs(300)),
        )
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_millis(300_002));
        assert_eq!(
            format!("{error:#}"),
            "failed to download a.ref: transient failure after a partial chunk"
        );
        assert_eq!(store.num_attempts(), 3);
        assert_eq!(progress.bar().position(), 0);
        let cause = "transient failure after a partial chunk";
        assert_eq!(
            download_lines(&log_path),
            [
                format!(
                    "Download of a.ref failed, next attempt in 1ms (retried for 1m 40s of 5m 0s): \
                     {cause}"
                ),
                format!(
                    "Download of a.ref failed, next attempt in 1ms (retried for 3m 20s of 5m 0s): \
                     {cause}"
                ),
                format!("Download of a.ref failed, its retries ran out after 5m 0s: {cause}"),
            ]
        );
    }
}
